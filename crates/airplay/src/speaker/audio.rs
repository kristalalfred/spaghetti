use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;

use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag, aead::AeadInPlace};
use plist::{Dictionary, Value};

use super::flush::Flushes;
use super::timing::Anchor;
use super::{AudioFormat, Flush, FramePosition, Presentation, SpeakerEvent, integer};
use crate::airplay2::buffered::BUFFERED;
use crate::airplay2::{REALTIME, dictionary};
use crate::hap::{KEY_LEN, TAG_LEN};
use crate::packet::{BUFFERED_SEQUENCES, RTP_HEADER_LEN};
use crate::ptp::Peer;
use crate::sys::{self, Interest};

const BUFFER_SIZE: u64 = 8 * 1024 * 1024;

pub(super) fn listen(local: SocketAddr) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(local)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn udp(local: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(local)?;
    socket.set_nonblocking(true)?;
    sys::ignore_unreachable(&socket)?;
    Ok(socket)
}

enum Data {
    Listening(TcpListener),
    Buffered(TcpStream, Vec<u8>),
    Realtime(UdpSocket),
    Closed,
}

pub(super) struct Audio {
    data: Data,
    control: UdpSocket,
    sender: IpAddr,
    cipher: ChaCha20Poly1305,
    flushes: Flushes,
    format: AudioFormat,
    presentation: Presentation,
    buffered: bool,
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.presentation.set(None);
    }
}

impl Audio {
    pub fn setup(
        d: &Dictionary,
        local: SocketAddr,
        sender: IpAddr,
        peer: &Arc<Peer>,
    ) -> Result<(Self, Value), u16> {
        let kind = integer(d, "type").ok_or(400u16)?;
        if !matches!(kind, BUFFERED | REALTIME) {
            return Err(461);
        }
        let buffered = kind == BUFFERED;
        let format = AudioFormat::parse(d, buffered).ok_or(415u16)?;
        let key: &[u8; KEY_LEN] = d
            .get("shk")
            .and_then(Value::as_data)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(400u16)?;
        let (data, port) = if buffered {
            let socket = listen(local).map_err(|_| 500u16)?;
            let port = socket.local_addr().map_err(|_| 500u16)?.port();
            (Data::Listening(socket), port)
        } else {
            let socket = udp(local).map_err(|_| 500u16)?;
            let port = socket.local_addr().map_err(|_| 500u16)?.port();
            (Data::Realtime(socket), port)
        };
        let control = udp(local).map_err(|_| 500u16)?;
        let mut reply = Dictionary::new();
        reply.insert("type".into(), kind.into());
        reply.insert("dataPort".into(), port.into());
        reply.insert(
            "controlPort".into(),
            control.local_addr().map_err(|_| 500u16)?.port().into(),
        );
        if buffered {
            reply.insert("audioBufferSize".into(), BUFFER_SIZE.into());
        }
        let response = dictionary([("streams", Value::Array(vec![Value::Dictionary(reply)]))]);
        Ok((
            Self {
                data,
                control,
                sender,
                cipher: ChaCha20Poly1305::new(key.into()),
                flushes: Flushes::default(),
                format,
                presentation: Presentation::new(peer, format.sample_rate),
                buffered,
            },
            response,
        ))
    }

    pub fn interests(&self) -> [Interest; 2] {
        let data = match &self.data {
            Data::Listening(listener) => Interest::readable(listener),
            Data::Buffered(stream, _) => Interest::readable(stream),
            Data::Realtime(socket) => Interest::readable(socket),
            Data::Closed => Interest::NONE,
        };
        [Interest::readable(&self.control), data]
    }

    pub fn flush(&mut self, flush: Flush, emit: &mut dyn FnMut(SpeakerEvent)) -> Result<(), u16> {
        if !self.flushes.push(flush) {
            return Err(453);
        }
        if self.buffered && flush.from.is_none() {
            self.anchor(None, emit);
        }
        emit(SpeakerEvent::Flush(flush));
        Ok(())
    }

    pub fn anchor(&self, anchor: Option<Anchor>, emit: &mut dyn FnMut(SpeakerEvent)) {
        let changed = self.presentation.set(anchor);
        if changed || self.buffered {
            emit(SpeakerEvent::Rate(anchor.map_or(0.0, |a| a.rate)))
        }
    }

    pub fn receive(
        &mut self,
        ready: [bool; 2],
        emit: &mut dyn FnMut(SpeakerEvent),
    ) -> io::Result<()> {
        let mut bytes = [0; 65536];
        if ready[0] {
            let (n, from) = self.control.recv_from(&mut bytes)?;
            if !self.buffered && from.ip() == self.sender {
                let packet = &mut bytes[..n];
                if let Some(anchor) = Anchor::sync(packet) {
                    self.anchor(Some(anchor), emit);
                } else if packet.get(1) == Some(&0xd6) && n >= 4 {
                    self.packet(&mut packet[4..], emit);
                }
            }
        }
        if !ready[1] {
            return Ok(());
        }
        match &mut self.data {
            Data::Listening(listener) => {
                let (stream, from) = listener.accept()?;
                if from.ip() == self.sender {
                    stream.set_nonblocking(true)?;
                    self.data = Data::Buffered(stream, Vec::new());
                }
            }
            Data::Buffered(stream, held) => {
                let n = stream.read(&mut bytes)?;
                if n == 0 {
                    self.data = Data::Closed;
                    return Ok(());
                }
                held.extend_from_slice(&bytes[..n]);
                let mut packets = std::mem::take(held);
                let mut at = 0;
                while packets.len() - at >= 2 {
                    let len = usize::from(u16::from_be_bytes([packets[at], packets[at + 1]]));
                    if len < 2 + RTP_HEADER_LEN {
                        return Err(io::Error::other("short buffered audio packet"));
                    }
                    if at + len > packets.len() {
                        break;
                    }
                    self.packet(&mut packets[at + 2..at + len], emit);
                    at += len;
                }
                packets.drain(..at);
                if let Data::Buffered(_, held) = &mut self.data {
                    *held = packets
                }
            }
            Data::Realtime(socket) => {
                let (n, from) = socket.recv_from(&mut bytes)?;
                if from.ip() == self.sender {
                    self.packet(&mut bytes[..n], emit);
                }
            }
            Data::Closed => {}
        }
        Ok(())
    }

    fn packet(&mut self, packet: &mut [u8], emit: &mut dyn FnMut(SpeakerEvent)) {
        if packet.len() <= RTP_HEADER_LEN + TAG_LEN + 8 || packet[0] >> 6 != 2 {
            return;
        }
        let (header, body) = packet.split_at_mut(RTP_HEADER_LEN);
        let (payload, trailer) = body.split_at_mut(body.len() - TAG_LEN - 8);
        let mut nonce = Nonce::default();
        nonce[4..].copy_from_slice(&trailer[TAG_LEN..]);
        if self
            .cipher
            .decrypt_in_place_detached(
                &nonce,
                &header[4..],
                payload,
                Tag::from_slice(&trailer[..TAG_LEN]),
            )
            .is_err()
        {
            tracing::debug!("AirPlay audio packet failed authentication");
            return;
        }
        let sequence = if self.buffered {
            u32::from_be_bytes(header[..4].try_into().unwrap()) % BUFFERED_SEQUENCES
        } else {
            u32::from(u16::from_be_bytes([header[2], header[3]]))
        };
        if self.flushes.discard(sequence, self.buffered) {
            return;
        }
        if self.buffered {
            let Some(code) = 1u64.checked_shl(u32::from(header[8])) else {
                return;
            };
            if code != self.format.code {
                let Some(format) = AudioFormat::new(code, None) else {
                    return;
                };
                self.presentation = self.presentation.with_sample_rate(format.sample_rate);
                self.format = format;
                emit(self.format_event());
            }
        }
        let rtp_time = u32::from_be_bytes(header[4..8].try_into().unwrap());
        emit(SpeakerEvent::Frame {
            position: FramePosition { sequence, rtp_time },
            data: payload.to_vec(),
        })
    }

    pub fn format_event(&self) -> SpeakerEvent {
        SpeakerEvent::Format {
            format: self.format,
            buffered: self.buffered,
            presentation: self.presentation.clone(),
        }
    }
}
