use super::*;
use crate::Browser;
use crate::browse::{Event, InstanceKey, Kind};
use crate::ptp::{Config, Endpoint};

pub(super) fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

pub(super) fn clock(priority1: u8) -> Arc<Ptp> {
    Ptp::bind(Config {
        event_port: 0,
        general_port: 0,
        priority1,
    })
    .unwrap()
}

pub(super) fn listen(
    clock: Arc<Ptp>,
    endpoint: Endpoint,
    emit: impl FnMut(SpeakerEvent) + Send + 'static,
) -> (Speaker, impl Fn() -> Browser) {
    let info = Advertisement::new("Loopback").unwrap();
    let key = InstanceKey {
        kind: Kind::AirPlay,
        name: info.name.clone(),
        interface: 1,
    };
    let txt = info.airplay.clone();
    let mut server = Server {
        info,
        clock,
        endpoint: Some(endpoint),
        volume: -15.0,
        emit: Box::new(emit),
        session: None,
    };
    let listener = audio::listen(local(0)).unwrap();
    let speaker = Speaker::spawn(listener.local_addr().unwrap().port(), move |stop| {
        serve(&mut server, &[listener], stop).unwrap();
        server.end();
    })
    .unwrap();
    let port = speaker.port();
    let browse = move || {
        let browser = Browser::offline();
        browser.shared().apply([
            Event::Resolved {
                key: key.clone(),
                host: "localhost".into(),
                port,
                txt: txt.clone(),
            },
            Event::AddressAdded {
                key: key.clone(),
                address: local(0).ip(),
                scope: 0,
            },
        ]);
        browser
    };
    (speaker, browse)
}

#[cfg(feature = "test-support")]
pub struct Loopback {
    sender: Arc<Ptp>,
    receiver: Endpoint,
    browse: Box<dyn Fn() -> Browser>,
}

#[cfg(feature = "test-support")]
impl Loopback {
    pub fn listen(emit: impl FnMut(SpeakerEvent) + Send + 'static) -> (Speaker, Self) {
        let sender = clock(248);
        let receiver = clock(250);
        let endpoint = receiver.endpoint(local(0));
        let (speaker, browse) = listen(receiver, sender.endpoint(local(0)), emit);
        (
            speaker,
            Self {
                sender,
                receiver: endpoint,
                browse: Box::new(browse),
            },
        )
    }

    pub fn send(&self, render: impl FnMut(crate::Render<'_>) + Send + 'static) -> crate::Stream {
        let browser = (self.browse)();
        let id = browser.receivers().unwrap().pop().unwrap().id;
        let settings = crate::stream::Settings {
            timing: Some(Ok((self.sender.clone(), self.receiver))),
            ..crate::stream::Settings::new().unwrap()
        };
        crate::Stream::start_with(&browser, id, Ok(settings), render)
    }
}
