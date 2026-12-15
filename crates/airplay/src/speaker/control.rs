use std::io::{self, Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use plist::{Dictionary, Value};
use tracing::{debug, warn};

use super::advertisement::Advertisement;
use super::audio::{Audio, listen};
use super::timing::Anchor;
use super::{Flush, SenderInfo, SpeakerEvent};
use crate::airplay2::{binary, dictionary};
use crate::hap::Channel;
use crate::pairing::PairSetup;
use crate::ptp::{Endpoint, Peer, Ptp};
use crate::rtsp::{IncomingRequest as Request, PLIST, decode_request};
use crate::sys::Interest;
use crate::tlv8::Tlv;

const METHODS: &str = "SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, OPTIONS, POST, GET, SET_PARAMETER, GET_PARAMETER, SETPEERS, SETPEERSX, SETRATEANCHORTIME";

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Reply {
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: String::new(),
            body: vec![],
        }
    }

    fn body(kind: &str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            headers: format!("Content-Type: {kind}\r\n"),
            body,
        }
    }

    fn plist(value: Value) -> Self {
        Self::body(PLIST, binary(value))
    }

    fn encode(self, request: &Request) -> Vec<u8> {
        let status = match self.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            415 => "Unsupported Media Type",
            453 => "Not Enough Bandwidth",
            454 => "Session Not Found",
            455 => "Method Not Valid in This State",
            461 => "Unsupported Transport",
            501 => "Not Implemented",
            _ => "Internal Server Error",
        };
        let cseq = request
            .header("CSeq")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default();
        let mut bytes = format!(
            "RTSP/1.0 {} {status}\r\nCSeq: {cseq}\r\nServer: AirTunes/366.0\r\n{}Content-Length: {}\r\n\r\n",
            self.status, self.headers, self.body.len()
        ).into_bytes();
        bytes.extend(self.body);
        bytes
    }
}

pub(super) struct Client {
    pub id: u64,
    socket: TcpStream,
    local: SocketAddr,
    remote: SocketAddr,
    name: Option<String>,
    pairing: PairSetup,
    channel: Option<Channel>,
    input: Vec<u8>,
    output: Vec<u8>,
    last_request: Instant,
}

impl Client {
    pub fn new(id: u64, socket: TcpStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        socket.set_nodelay(true)?;
        let mut local = socket.local_addr()?;
        local.set_port(0);
        Ok(Self {
            id,
            local,
            remote: socket.peer_addr()?,
            socket,
            name: None,
            pairing: PairSetup::default(),
            channel: None,
            input: vec![],
            output: vec![],
            last_request: Instant::now(),
        })
    }

    pub fn log_close(&self, reason: impl std::fmt::Display) {
        debug!(
            sender = %self.remote,
            encrypted = self.channel.is_some(),
            pending = self.input.len(),
            %reason,
            "AirPlay speaker connection closed"
        );
    }

    pub fn expired(&self, active: bool) -> bool {
        self.last_request.elapsed() > Duration::from_secs(if active { 90 } else { 15 })
    }

    pub fn interest(&self) -> Interest {
        if self.output.is_empty() {
            Interest::readable(&self.socket)
        } else {
            Interest::writable(&self.socket)
        }
    }

    pub fn ready(&mut self, server: &mut Server) -> io::Result<()> {
        if self.output.is_empty() {
            let mut data = [0; 16384];
            let n = self.socket.read(&mut data)?;
            if n == 0 {
                return Err(io::Error::other("sender closed the TCP connection"));
            }
            if let Some(channel) = &mut self.channel {
                channel
                    .open(&data[..n], &mut self.input)
                    .map_err(io::Error::other)?;
            } else {
                self.input.extend_from_slice(&data[..n]);
            }
        }
        loop {
            if !self.output.is_empty() {
                let n = self.socket.write(&self.output)?;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                self.output.drain(..n);
                if !self.output.is_empty() {
                    return Ok(());
                }
            }
            let Some((request, n)) = decode_request(&self.input).map_err(io::Error::other)? else {
                return Ok(());
            };
            self.input.drain(..n);
            self.last_request = Instant::now();
            let mut upgrade = None;
            if let Some(name) = request.header("X-Apple-Client-Name") {
                self.name = Some(name.to_owned());
            }
            let path = request.uri.split('?').next().unwrap_or_default();
            let pairing = path.starts_with("/pair-");
            let challenge = request.header("Apple-Challenge").is_some();
            let authorization = request.header("Authorization").is_some();
            if matches!(path, "/auth-setup" | "/fp-setup") || challenge || authorization {
                debug!(
                    sender = %self.remote,
                    uri = path,
                    encrypted = self.channel.is_some(),
                    protocol_version = request.header("X-Apple-ProtocolVersion"),
                    bytes = request.body.len(),
                    apple_challenge = challenge,
                    authorization,
                    "AirPlay authentication attempt"
                );
            }
            if pairing {
                debug!(
                    sender = %self.remote,
                    uri = path,
                    hkp = request.header("X-Apple-HKP"),
                    tlv = %Tlv::summary(&request.body),
                    "AirPlay pairing received"
                );
            }
            let answer = match (request.method.as_str(), path) {
                ("OPTIONS", _) => Reply {
                    headers: format!("Public: {METHODS}\r\n"),
                    ..Reply::empty(200)
                },
                ("GET", "/info") => Reply::plist(server.info.info(self.remote, server.volume)),
                ("POST", "/pair-setup") if self.channel.is_none() => {
                    match self.pairing.answer(&request.body) {
                        Ok((body, channel)) => {
                            upgrade = channel;
                            Reply::body("application/octet-stream", body)
                        }
                        Err(reason) => {
                            debug!(sender = %self.remote, %reason, "AirPlay pairing refused");
                            Reply::empty(400)
                        }
                    }
                }
                _ if self.channel.is_none() => Reply::empty(403),
                _ => server.handle(self, &request).unwrap_or_else(Reply::empty),
            };
            if pairing && !answer.body.is_empty() {
                debug!(
                    sender = %self.remote,
                    uri = path,
                    tlv = %Tlv::summary(&answer.body),
                    upgrade = upgrade.is_some(),
                    "AirPlay pairing reply"
                );
            }
            debug!(
                sender = %self.remote,
                method = %request.method,
                uri = path,
                encrypted = self.channel.is_some(),
                status = answer.status,
                "AirPlay speaker request"
            );
            let reply = answer.encode(&request);
            self.output = if let Some(channel) = &mut self.channel {
                channel.seal(&reply)
            } else {
                reply
            };
            if let Some(channel) = upgrade {
                if !self.input.is_empty() {
                    return Err(io::Error::other("plaintext after pairing"));
                }
                self.channel = Some(channel);
            }
        }
    }
}

pub(super) struct Server {
    pub info: Advertisement,
    pub clock: Arc<Ptp>,
    #[cfg(any(test, feature = "test-support"))]
    pub endpoint: Option<Endpoint>,
    pub volume: f64,
    pub emit: Box<dyn FnMut(SpeakerEvent) + Send>,
    pub session: Option<Session>,
}

pub(super) struct Session {
    owner: u64,
    peer: Arc<Peer>,
    event_port: TcpListener,
    events: Option<TcpStream>,
    sender: SocketAddr,
    audio: Option<Audio>,
}

fn plist(request: &Request) -> Result<Dictionary, u16> {
    Value::from_reader(Cursor::new(&request.body))
        .ok()
        .and_then(Value::into_dictionary)
        .ok_or(400)
}

impl Server {
    pub fn owner(&self) -> Option<u64> {
        self.session.as_ref().map(|s| s.owner)
    }

    pub fn end(&mut self) {
        if self.session.take().is_some() {
            (self.emit)(SpeakerEvent::SessionEnded)
        }
    }

    pub fn interests(&self) -> [Interest; 3] {
        let mut result = [Interest::NONE; 3];
        if let Some(session) = &self.session {
            if session.events.is_none() {
                result[0] = Interest::readable(&session.event_port);
            }
            if let Some(audio) = &session.audio {
                result[1..].copy_from_slice(&audio.interests());
            }
        }
        result
    }

    pub fn receive(&mut self, [event, control, data]: [bool; 3]) -> io::Result<()> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        if event {
            let (socket, from) = session.event_port.accept()?;
            if from.ip() == session.sender.ip() {
                session.events = Some(socket)
            }
        }
        if (control || data)
            && let Some(audio) = &mut session.audio
        {
            audio.receive([control, data], &mut self.emit)?;
        }
        Ok(())
    }

    fn setup(&mut self, client: &Client, d: &Dictionary) -> Result<Reply, u16> {
        if let Some(streams) = d.get("streams") {
            let Some([Value::Dictionary(stream)]) = streams.as_array().map(Vec::as_slice) else {
                return Err(461);
            };
            let session = self
                .session
                .as_mut()
                .filter(|s| s.owner == client.id)
                .ok_or(454u16)?;
            let (audio, reply) =
                Audio::setup(stream, client.local, client.remote.ip(), &session.peer)?;
            if session.audio.take().is_some() {
                (self.emit)(SpeakerEvent::StreamEnded)
            }
            (self.emit)(audio.format_event());
            session.audio = Some(audio);
            return Ok(Reply::plist(reply));
        }
        if d.get("timingProtocol").and_then(Value::as_string) != Some("PTP") {
            return Err(461);
        }
        let event_port = listen(client.local).map_err(|_| 500u16)?;
        let port = event_port.local_addr().map_err(|_| 500u16)?.port();
        let endpoint = Endpoint::standard(client.remote);
        #[cfg(any(test, feature = "test-support"))]
        let endpoint = self.endpoint.unwrap_or(endpoint);
        let peer = self.clock.add_source(client.local, endpoint);
        let address = client.local.ip().to_string();
        let response = dictionary([
            ("eventPort", port.into()),
            ("timingPort", 0u64.into()),
            (
                "timingPeerInfo",
                dictionary([
                    ("ID", address.clone().into()),
                    ("Addresses", Value::Array(vec![address.into()])),
                    ("ClockID", (self.clock.identity().as_u64() as i64).into()),
                ]),
            ),
        ]);
        let field = |key| d.get(key).and_then(Value::as_string).map(str::to_owned);
        let sender = SenderInfo {
            address: client.remote,
            name: field("name").or_else(|| client.name.clone()),
            model: field("model"),
        };
        self.end();
        self.session = Some(Session {
            owner: client.id,
            peer: Arc::new(peer),
            event_port,
            events: None,
            sender: client.remote,
            audio: None,
        });
        (self.emit)(SpeakerEvent::SessionStarted(sender));
        (self.emit)(SpeakerEvent::VolumeDb(self.volume));
        Ok(Reply::plist(response))
    }

    fn handle(&mut self, client: &Client, r: &Request) -> Result<Reply, u16> {
        match (r.method.as_str(), r.uri.as_str()) {
            ("POST", "/fp-setup") => {
                return Ok(Reply::body(
                    "application/octet-stream",
                    super::fp_setup::answer(&r.body)?,
                ));
            }
            ("SETUP", _) => return self.setup(client, &plist(r)?),
            ("POST", "/feedback" | "/command" | "/audioMode") => return Ok(Reply::empty(200)),
            ("GET_PARAMETER", _) => {
                return Ok(Reply::body(
                    "text/parameters",
                    format!("volume: {:.6}\r\n", self.volume).into_bytes(),
                ));
            }
            _ => {}
        }
        let session = self
            .session
            .as_mut()
            .filter(|s| s.owner == client.id)
            .ok_or(454u16)?;
        match r.method.as_str() {
            "SETPEERS" | "SETPEERSX" => {}
            "RECORD" => {
                return Ok(Reply {
                    headers: "Audio-Latency: 0\r\n".into(),
                    ..Reply::empty(200)
                });
            }
            "SET_PARAMETER" => {
                if r.header("Content-Type")
                    .is_none_or(|t| t.starts_with("text/parameters"))
                    && let Ok(text) = std::str::from_utf8(&r.body)
                {
                    for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
                        if key.trim() == "volume" {
                            let db = value
                                .trim()
                                .parse::<f64>()
                                .ok()
                                .filter(|v| v.is_finite())
                                .ok_or(400u16)?;
                            self.volume = db;
                            (self.emit)(SpeakerEvent::VolumeDb(db));
                        }
                    }
                }
            }
            "TEARDOWN" => {
                if !r.body.is_empty() && plist(r)?.contains_key("streams") {
                    if session.audio.take().is_some() {
                        (self.emit)(SpeakerEvent::StreamEnded)
                    }
                } else {
                    self.end()
                }
            }
            "SETRATEANCHORTIME" | "PAUSE" | "FLUSHBUFFERED" | "FLUSH" => {
                let audio = session.audio.as_mut().ok_or(455u16)?;
                match r.method.as_str() {
                    "SETRATEANCHORTIME" => {
                        let anchor = Anchor::parse(&plist(r)?).ok_or(400u16)?;
                        debug!(?anchor, "AirPlay speaker anchor");
                        audio.anchor(anchor, &mut self.emit);
                    }
                    "PAUSE" => audio.anchor(None, &mut self.emit),
                    "FLUSHBUFFERED" => {
                        audio.flush(Flush::buffered(&plist(r)?).ok_or(400u16)?, &mut self.emit)?
                    }
                    _ => audio.flush(Flush::immediate(r.header("RTP-Info")), &mut self.emit)?,
                }
            }
            _ => {
                warn!(method=%r.method,"unsupported AirPlay speaker request");
                return Err(501);
            }
        }
        Ok(Reply::empty(200))
    }
}
