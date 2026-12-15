mod advertisement;
mod audio;
mod control;
mod flush;
mod format;
mod fp_setup;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod loopback;
mod timing;

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use plist::Dictionary;
use socket2::{Domain, Socket, Type};
use tracing::warn;

use crate::ptp::Ptp;
use crate::sys::{self, Interest};
use advertisement::Advertisement;
use control::{Client, Server};
pub use flush::{Flush, FramePosition};
pub use format::{AudioFormat, DecoderConfig};
pub use timing::Presentation;

#[derive(Clone, Debug)]
pub struct SenderInfo {
    pub address: SocketAddr,
    pub name: Option<String>,
    pub model: Option<String>,
}

pub enum SpeakerEvent {
    SessionStarted(SenderInfo),
    Format {
        format: AudioFormat,
        buffered: bool,
        presentation: Presentation,
    },
    Frame {
        position: FramePosition,
        data: Vec<u8>,
    },
    Rate(f64),
    VolumeDb(f64),
    Flush(Flush),
    StreamEnded,
    SessionEnded,
}

pub struct Speaker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    port: u16,
}

impl Speaker {
    pub fn advertise(
        name: &str,
        emit: impl FnMut(SpeakerEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let mut server = Server {
            info: Advertisement::new(name)?,
            clock: Ptp::shared()
                .map_err(|e| format!("AirPlay PTP needs UDP ports 319 and 320: {e}"))?,
            #[cfg(any(test, feature = "test-support"))]
            endpoint: None,
            volume: -15.0,
            emit: Box::new(emit),
            session: None,
        };
        let v6 = Socket::new(Domain::IPV6, Type::STREAM, None).map_err(|e| e.to_string())?;
        v6.set_only_v6(true).map_err(|e| e.to_string())?;
        v6.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())
            .map_err(|e| e.to_string())?;
        v6.listen(16).map_err(|e| e.to_string())?;
        let v6 = TcpListener::from(v6);
        let port = v6.local_addr().map_err(|e| e.to_string())?.port();
        let v4 = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|e| e.to_string())?;
        let listeners = [v4, v6];
        for listener in &listeners {
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        }
        let (ready, started) = mpsc::sync_channel(1);
        let speaker = Self::spawn(port, move |stopping| {
            let _services = match server.info.register(port) {
                Ok(services) => services,
                Err(reason) => {
                    let _ = ready.send(Err(reason));
                    return;
                }
            };
            if ready.send(Ok(())).is_err() {
                return;
            }
            if let Err(error) = serve(&mut server, &listeners, stopping) {
                warn!(%error, "AirPlay speaker stopped");
            }
            server.end();
        })?;
        started.recv().map_err(|e| e.to_string())??;
        Ok(speaker)
    }

    fn spawn(port: u16, run: impl FnOnce(&AtomicBool) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::Builder::new()
            .name("airplay-speaker".into())
            .spawn(move || run(&stopping))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

fn integer(d: &Dictionary, key: &str) -> Option<u64> {
    let value = d.get(key)?;
    value
        .as_unsigned_integer()
        .or_else(|| value.as_signed_integer().map(|n| n as u64))
}

fn serve(server: &mut Server, listeners: &[TcpListener], stop: &AtomicBool) -> io::Result<()> {
    let mut clients: Vec<Client> = Vec::new();
    let mut next = 0;
    while !stop.load(Ordering::Acquire) {
        let mut interests = [Interest::NONE; 8];
        interests[..3].copy_from_slice(&server.interests());
        for (i, client) in clients.iter().enumerate() {
            interests[3 + i] = client.interest();
        }
        for (i, listener) in listeners.iter().enumerate() {
            interests[6 + i] = Interest::readable(listener);
        }
        let mut ready = [false; 8];
        if let Err(error) = sys::wait(&interests, &mut ready, Duration::from_millis(50)) {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let mut close = Vec::new();
        if let Err(error) = server.receive([ready[0], ready[1], ready[2]])
            && error.kind() != io::ErrorKind::WouldBlock
        {
            warn!(%error, "AirPlay speaker stream lost");
            close.extend(server.owner());
            server.end();
        }
        for (i, client) in clients.iter_mut().enumerate() {
            if close.contains(&client.id) {
                continue;
            }
            let owner = server.owner();
            if client.expired(owner == Some(client.id)) {
                client.log_close("idle timeout");
                close.push(client.id);
            } else if ready[3 + i]
                && let Err(error) = client.ready(server)
                && error.kind() != io::ErrorKind::WouldBlock
            {
                client.log_close(error);
                close.push(client.id);
            }
            if owner != server.owner() && owner != Some(client.id) {
                if let Some(id) = owner {
                    tracing::debug!(id, "AirPlay session replaced by another sender");
                }
                close.extend(owner)
            }
            if close.contains(&client.id) && server.owner() == Some(client.id) {
                server.end()
            }
        }
        clients.retain(|c| !close.contains(&c.id));
        for (i, listener) in listeners.iter().enumerate() {
            if ready[6 + i]
                && let Ok((socket, _)) = listener.accept()
                && clients.len() < 3
            {
                next += 1;
                if let Ok(client) = Client::new(next, socket) {
                    clients.push(client)
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
