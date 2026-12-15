use std::io::{Cursor, Write};
use std::net::{TcpStream, UdpSocket};
use std::time::Instant;

use super::*;
use crate::airplay2::{binary, dictionary};
use crate::browse::{Event, InstanceKey, Kind};
use crate::hap::{self, Counted};
use crate::packet::{self, BUFFERED_SEQUENCES};
use crate::pairing;
use crate::ptp::{Config, Endpoint};
use crate::rtsp::{Connection, PLIST, Request, Response};
use crate::stream::Settings;
use crate::tlv8::{self, Tlv};
use crate::{Browser, FRAMES_PER_PACKET, Protocol, Render, Stream};
use plist::Value;

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn clock(priority1: u8) -> Arc<Ptp> {
    Ptp::bind(Config {
        event_port: 0,
        general_port: 0,
        priority1,
    })
    .unwrap()
}

fn speaker(
    clock: Arc<Ptp>,
    endpoint: Endpoint,
) -> (Speaker, Browser, mpsc::Receiver<SpeakerEvent>) {
    let info = Advertisement::new("Loopback").unwrap();
    let browser = Browser::offline();
    let key = InstanceKey {
        kind: Kind::AirPlay,
        name: info.name.clone(),
        interface: 1,
    };
    let (send, events) = mpsc::channel();
    let txt = info.airplay.clone();
    let mut server = Server {
        info,
        clock,
        endpoint: Some(endpoint),
        volume: -15.0,
        emit: Box::new(move |e| {
            let _ = send.send(e);
        }),
        session: None,
    };
    let listener = audio::listen(local(0)).unwrap();
    let speaker = Speaker::spawn(listener.local_addr().unwrap().port(), move |stop| {
        serve(&mut server, &[listener], stop).unwrap();
        server.end();
    })
    .unwrap();
    browser.shared().apply([
        Event::Resolved {
            key: key.clone(),
            host: "localhost".into(),
            port: speaker.port(),
            txt,
        },
        Event::AddressAdded {
            key,
            address: local(0).ip(),
            scope: 0,
        },
    ]);
    (speaker, browser, events)
}

const TIMEOUT: Duration = Duration::from_secs(12);

#[test]
fn buffered_stream_delivers_the_rendered_frames_on_the_senders_schedule() {
    let sender = clock(248);
    let receiver = clock(250);
    let (_speaker, browser, events) = speaker(receiver.clone(), sender.endpoint(local(0)));
    let found = browser.receivers().unwrap().pop().unwrap();
    assert_eq!(found.protocol(), Ok(Protocol::AirPlay2));
    assert!(found.takes_buffered_audio());
    let settings = Settings {
        timing: Some(Ok((sender, receiver.endpoint(local(0))))),
        first_rtp: u32::MAX - 4000,
        first_seq: BUFFERED_SEQUENCES - 12,
        ..Settings::new().unwrap()
    };
    let (send, renders) = mpsc::channel();
    let mut counter = 0i16;
    let stream = Stream::start_with(
        &browser,
        found.id,
        Ok(settings),
        move |render: Render<'_>| {
            let [l, r] = render.channels;
            for i in 0..FRAMES_PER_PACKET {
                l[i] = f32::from(counter) / 32768.0;
                r[i] = -(i as f32) / 32768.0;
            }
            let _ = send.send((counter, render.play_at));
            counter += 1;
        },
    );
    stream.set_volume(0.75);
    let deadline = Instant::now() + TIMEOUT;
    let mut frames = vec![];
    let mut presentation = None;
    let mut volume = None;
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("{e}: {:?}", stream.status()));
        match event {
            SpeakerEvent::Format {
                format,
                buffered,
                presentation: p,
            } => {
                assert!(buffered);
                assert_eq!(format, AudioFormat::new(1 << 18, Some(352)).unwrap());
                presentation = Some(p);
            }
            SpeakerEvent::VolumeDb(db) => volume = Some(db),
            SpeakerEvent::Frame { position, data } => {
                let (index, play_at) = renders.recv_timeout(TIMEOUT).unwrap();
                let (counted, samples) = crate::fake::decode_alac(&data);
                assert!(!counted);
                assert_eq!(samples.len(), FRAMES_PER_PACKET);
                for (i, sample) in samples.iter().enumerate() {
                    assert_eq!(*sample, [index, -(i as i16)]);
                }
                frames.push((position, play_at));
                let mapping = presentation.as_ref().unwrap();
                if frames.len() >= 32 && mapping.at(position.rtp_time).is_some() {
                    assert_eq!(volume, Some(-7.5));
                    for (pos, scheduled) in &frames {
                        let at = mapping.at(pos.rtp_time).unwrap();
                        let difference = at
                            .duration_since(*scheduled)
                            .max(scheduled.duration_since(at));
                        assert!(
                            difference <= Duration::from_millis(2),
                            "{pos:?} off by {difference:?}"
                        );
                    }
                    break;
                }
            }
            SpeakerEvent::SessionEnded => panic!("ended early: {:?}", stream.status()),
            _ => {}
        }
    }
    stream.stop().wait();
    while !matches!(
        events.recv_timeout(TIMEOUT).unwrap(),
        SpeakerEvent::SessionEnded
    ) {}
    assert_eq!(presentation.unwrap().at(0), None);
}

#[test]
fn non_transient_pairing_and_bad_proofs_do_not_upgrade_the_connection() {
    let mut setup = pairing::PairSetup::default();
    let m1 = |flags| {
        Tlv::encode(&[
            (tlv8::METHOD, &[0]),
            (tlv8::STATE, &[1]),
            (tlv8::FLAGS, &[flags]),
        ])
    };
    assert!(setup.answer(&m1(0)).is_err());
    let (m2, channel) = setup.answer(&m1(0x10)).unwrap();
    assert!(channel.is_none());
    let reply = Tlv::decode(&m2).unwrap();
    assert_eq!(reply.get(tlv8::SALT).unwrap().len(), 16);
    assert_eq!(reply.get(tlv8::PUBLIC_KEY).unwrap().len(), 384);
    let m3 = Tlv::encode(&[
        (tlv8::STATE, &[3]),
        (tlv8::PUBLIC_KEY, &[1; 384]),
        (tlv8::PROOF, &[0; 64]),
    ]);
    let (m4, channel) = setup.answer(&m3).unwrap();
    assert!(channel.is_none());
    assert_eq!(Tlv::decode(&m4).unwrap().get(tlv8::ERROR), Some(&[2][..]));
}

fn exchange(c: &mut Connection, method: &str, body: Value) -> Response {
    let bytes = binary(body);
    c.exchange(
        &Request {
            method,
            uri: "rtsp://127.0.0.1/1",
            headers: vec![],
            body: Some((PLIST, &bytes)),
        },
        TIMEOUT,
        &|| false,
    )
    .unwrap()
}

fn setup(c: &mut Connection, kind: u64, code: u64) -> Dictionary {
    let stream = dictionary([
        ("type", kind.into()),
        ("audioFormat", code.into()),
        ("shk", Value::Data(vec![3; 32])),
    ]);
    let reply = exchange(
        c,
        "SETUP",
        dictionary([("streams", Value::Array(vec![stream]))]),
    );
    assert_eq!(reply.status, 200);
    let reply = Value::from_reader(Cursor::new(reply.body))
        .unwrap()
        .into_dictionary()
        .unwrap();
    reply["streams"].as_array().unwrap()[0]
        .as_dictionary()
        .unwrap()
        .clone()
}

fn packet(seq: u32, rtp: u32, code: u8) -> Vec<u8> {
    let mut data = vec![0; 12 + 4 + 24];
    data[..4].copy_from_slice(&(seq | 0x80000000).to_be_bytes());
    data[4..8].copy_from_slice(&rtp.to_be_bytes());
    data[8] = code;
    data[12..16].copy_from_slice(&seq.to_be_bytes());
    let mut cipher = Counted::new(&[3; 32]);
    packet::seal_audio(&mut cipher, &mut data, 16);
    data
}

fn connect(speaker: &Speaker) -> Connection {
    Connection::open(
        &[local(speaker.port())],
        TIMEOUT,
        Instant::now() + TIMEOUT,
        vec![],
        &|| false,
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn pair(c: &mut Connection) {
    let secret = pairing::pair_transiently(c, TIMEOUT, &|| false).unwrap();
    c.encrypt(&hap::keys(
        &secret,
        "Control-Salt",
        "Control-Write-Encryption-Key",
        "Control-Read-Encryption-Key",
    ));
}

#[test]
fn audio_authentication_after_transient_pairing_leads_to_setup() {
    use sha2::{Digest, Sha256};

    let sender = clock(250);
    let (speaker, _, _events) = speaker(clock(248), sender.endpoint(local(0)));
    let mut c = connect(&speaker);
    let info = c
        .exchange(
            &Request {
                method: "GET",
                uri: "/info",
                headers: vec![],
                body: None,
            },
            TIMEOUT,
            &|| false,
        )
        .unwrap();
    assert_eq!(info.status, 200);
    let info = Value::from_reader(Cursor::new(info.body))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let features = info["features"].as_unsigned_integer().unwrap();
    assert_ne!(features & (1 << 14), 0);
    assert_eq!(features & (1 << 26), 0);
    pair(&mut c);
    let mut fp = |bytes: &[u8]| {
        c.exchange(
            &Request {
                method: "POST",
                uri: "/fp-setup",
                headers: vec![("X-Apple-ProtocolVersion", "1".into())],
                body: Some(("application/octet-stream", bytes)),
            },
            TIMEOUT,
            &|| false,
        )
        .unwrap()
    };
    let mut challenge = *b"FPLY\x03\x01\x01\x00\x00\x00\x00\x04\x02\x00\x03\x0b";
    let hashes = [
        "8e1a11ea61e4c397f30480910786893aaebb5bff59bf2074db9d7e84fda49dbc",
        "e3730ce34481b93312c97ecbebe5b2128ee16a8e4d0140e89904ac9ff7509df3",
        "c6ab6f9488d29f4c7ec395981cdd12f14a5fa5c51ce61ae6ce43c570f7eae989",
        "8c53e03e2a08e23558e48287851d1cf39297039a7a60bf906a582e22c92f826b",
    ];
    for (mode, hash) in hashes.iter().enumerate() {
        challenge[14] = mode as u8;
        let reply = fp(&challenge);
        assert_eq!(reply.status, 200);
        assert_eq!(format!("{:x}", Sha256::digest(reply.body)), *hash);
    }
    challenge[14] = 4;
    assert_eq!(fp(&challenge).status, 400);
    let mut confirmation = b"FPLY\x03\x01\x03\x00\x00\x00\x00\x98".to_vec();
    confirmation.extend(0..152);
    assert_eq!(fp(&confirmation[..163]).status, 400);
    let reply = fp(&confirmation);
    assert_eq!(reply.status, 200);
    let mut expected = b"FPLY\x03\x01\x04\x00\x00\x00\x00\x14".to_vec();
    expected.extend(132..152);
    assert_eq!(reply.body, expected);
    let session = dictionary([("timingProtocol", "PTP".into())]);
    assert_eq!(exchange(&mut c, "SETUP", session).status, 200);
}

#[test]
fn setup_anchor_flush_pause_and_switch_to_realtime_over_one_paired_connection() {
    let receiver = clock(248);
    let sender = clock(250);
    let (speaker, _, events) = speaker(receiver.clone(), sender.endpoint(local(0)));
    let mut c = connect(&speaker);
    let session = || {
        dictionary([
            ("timingProtocol", "PTP".into()),
            ("name", "Test".into()),
            ("model", "Phone".into()),
        ])
    };
    assert_eq!(exchange(&mut c, "SETUP", session()).status, 403);
    pair(&mut c);
    assert_eq!(
        exchange(
            &mut c,
            "SETUP",
            dictionary([("timingProtocol", "NTP".into())])
        )
        .status,
        461
    );
    assert_eq!(exchange(&mut c, "SETUP", session()).status, 200);
    let recv = || events.recv_timeout(TIMEOUT).unwrap();
    let SpeakerEvent::SessionStarted(info) = recv() else {
        panic!()
    };
    assert_eq!(info.name.as_deref(), Some("Test"));
    assert_eq!(info.model.as_deref(), Some("Phone"));
    assert!(matches!(recv(), SpeakerEvent::VolumeDb(-15.0)));
    let reply = setup(&mut c, 103, 1 << 22);
    let port = |reply: &Dictionary, key| local(integer(reply, key).unwrap() as u16);
    let mut tcp = TcpStream::connect(port(&reply, "dataPort")).unwrap();
    let SpeakerEvent::Format {
        format,
        presentation,
        buffered: true,
    } = recv()
    else {
        panic!()
    };
    assert_eq!(
        format.decoder,
        DecoderConfig::AacLc {
            audio_specific_config: [0x12, 0x10]
        }
    );
    let anchor = |rate: f64| {
        dictionary([
            ("rate", rate.into()),
            ("rtpTime", (u32::MAX - 99).into()),
            ("networkTimeSecs", 8u64.into()),
            ("networkTimeFrac", i64::MIN.into()),
            (
                "networkTimeTimelineID",
                (receiver.identity().as_u64() as i64).into(),
            ),
        ])
    };
    assert_eq!(
        exchange(&mut c, "SETRATEANCHORTIME", anchor(2.0)).status,
        200
    );
    assert!(matches!(recv(), SpeakerEvent::Rate(2.0)));
    let deadline = Instant::now() + TIMEOUT;
    while presentation.at(0).is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let start = presentation.at(u32::MAX - 99).unwrap();
    assert_eq!(
        presentation.at(44000).unwrap() - start,
        Duration::from_millis(500)
    );
    let flush = dictionary([
        ("flushFromSeq", (BUFFERED_SEQUENCES - 1).into()),
        ("flushFromTS", 100u32.into()),
        ("flushUntilSeq", 1u32.into()),
        ("flushUntilTS", 2148u32.into()),
    ]);
    assert_eq!(exchange(&mut c, "FLUSHBUFFERED", flush).status, 200);
    assert!(matches!(
        recv(),
        SpeakerEvent::Flush(Flush {
            from: Some(_),
            until: Some(_)
        })
    ));
    for seq in [BUFFERED_SEQUENCES - 2, BUFFERED_SEQUENCES - 1, 0, 1, 2] {
        let mut frame = packet(seq, seq * 2, 22);
        if seq == 1 {
            frame[14] ^= 1;
        }
        tcp.write_all(&((frame.len() + 2) as u16).to_be_bytes())
            .unwrap();
        tcp.write_all(&frame).unwrap();
    }
    for seq in [BUFFERED_SEQUENCES - 2, 2] {
        let SpeakerEvent::Frame { position, data } = recv() else {
            panic!()
        };
        assert_eq!(position.sequence, seq);
        assert_eq!(data, seq.to_be_bytes());
    }
    assert_eq!(
        exchange(
            &mut c,
            "SETRATEANCHORTIME",
            dictionary([("rate", 0u64.into())])
        )
        .status,
        200
    );
    assert!(matches!(recv(), SpeakerEvent::Rate(0.0)));
    assert!(presentation.at(0).is_none());
    assert_eq!(
        exchange(&mut c, "SETRATEANCHORTIME", anchor(1.0)).status,
        200
    );
    assert!(matches!(recv(), SpeakerEvent::Rate(1.0)));
    assert_eq!(
        presentation.at(44000).unwrap() - start,
        Duration::from_secs(1)
    );
    let flush = dictionary([
        ("flushUntilSeq", 3u32.into()),
        ("flushUntilTS", 3000u32.into()),
    ]);
    assert_eq!(exchange(&mut c, "FLUSHBUFFERED", flush).status, 200);
    assert!(presentation.at(0).is_none());
    assert!(matches!(recv(), SpeakerEvent::Rate(0.0)));
    assert!(matches!(
        recv(),
        SpeakerEvent::Flush(Flush { from: None, .. })
    ));
    let reply = setup(&mut c, 96, 1 << 18);
    assert!(matches!(recv(), SpeakerEvent::StreamEnded));
    let SpeakerEvent::Format {
        buffered: false,
        presentation,
        ..
    } = recv()
    else {
        panic!()
    };
    let udp = UdpSocket::bind(local(0)).unwrap();
    let mut sync = [0; 28];
    sync[1] = 0xd7;
    sync[4..8].copy_from_slice(&(11_025u32 - 100).to_be_bytes());
    sync[8..16].copy_from_slice(&8_500_000_000u64.to_be_bytes());
    sync[20..].copy_from_slice(&receiver.identity().0);
    udp.send_to(&sync, port(&reply, "controlPort")).unwrap();
    assert!(matches!(recv(), SpeakerEvent::Rate(1.0)));
    assert_eq!(presentation.at(u32::MAX - 99), Some(start));
    let flush = Request {
        method: "FLUSH",
        uri: "rtsp://127.0.0.1/1",
        headers: vec![("RTP-Info", "seq=7;rtptime=44000".into())],
        body: None,
    };
    assert_eq!(c.exchange(&flush, TIMEOUT, &|| false).unwrap().status, 200);
    assert!(matches!(
        recv(),
        SpeakerEvent::Flush(Flush {
            until: Some(FramePosition {
                sequence: 7,
                rtp_time: 44000
            }),
            ..
        })
    ));
    udp.send_to(&packet(6, 43648, 18), port(&reply, "dataPort"))
        .unwrap();
    udp.send_to(&packet(7, 44000, 18), port(&reply, "dataPort"))
        .unwrap();
    assert!(matches!(
        recv(),
        SpeakerEvent::Frame {
            position: FramePosition {
                sequence: 7,
                rtp_time: 44000
            },
            ..
        }
    ));
    assert_eq!(exchange(&mut c, "TEARDOWN", dictionary([])).status, 200);
    assert!(matches!(recv(), SpeakerEvent::SessionEnded));
    assert_eq!(presentation.at(0), None);
}

#[test]
fn only_a_paired_ptp_session_can_take_over() {
    let sender = clock(250);
    let (speaker, _, events) = speaker(clock(248), sender.endpoint(local(0)));
    let session = || dictionary([("timingProtocol", "PTP".into())]);
    let recv = || events.recv_timeout(TIMEOUT).unwrap();
    let mut first = connect(&speaker);
    pair(&mut first);
    assert_eq!(exchange(&mut first, "SETUP", session()).status, 200);
    assert!(matches!(recv(), SpeakerEvent::SessionStarted(_)));
    assert!(matches!(recv(), SpeakerEvent::VolumeDb(_)));
    let mut next = connect(&speaker);
    assert_eq!(exchange(&mut next, "SETUP", session()).status, 403);
    pair(&mut next);
    assert_eq!(
        exchange(
            &mut next,
            "SETUP",
            dictionary([("timingProtocol", "NTP".into())])
        )
        .status,
        461
    );
    assert_eq!(
        exchange(&mut first, "SETPEERSX", Value::Array(vec![])).status,
        200
    );
    assert_eq!(exchange(&mut next, "SETUP", session()).status, 200);
    assert!(matches!(recv(), SpeakerEvent::SessionEnded));
    assert!(matches!(recv(), SpeakerEvent::SessionStarted(_)));
    assert!(matches!(recv(), SpeakerEvent::VolumeDb(_)));
    for (kind, code, key_size, status) in [
        (110, 1 << 18, 32, 461),
        (103, 1 << 18, 31, 400),
        (103, 1 << 9, 32, 415),
    ] {
        let stream = dictionary([
            ("type", Value::from(kind as u64)),
            ("audioFormat", Value::from(code as u64)),
            ("shk", Value::Data(vec![0; key_size])),
        ]);
        let request = dictionary([("streams", Value::Array(vec![stream]))]);
        assert_eq!(exchange(&mut next, "SETUP", request).status, status);
    }
    drop(next);
    assert!(matches!(recv(), SpeakerEvent::SessionEnded));
}
