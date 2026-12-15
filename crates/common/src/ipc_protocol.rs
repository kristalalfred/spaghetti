use serde::{Deserialize, Serialize};
use std::io::{Read, Result as IoResult, Write};

use crate::device_config::Volume;

/// How a tap affects its source process's audio output.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum TapMode {
    /// Source continues playing; the tap is a parallel copy.
    #[default]
    Mirror,
    /// Source output is silenced while the tap is active; audio only flows via the route.
    MuteSourceWhenTapped,
}

impl TapMode {
    pub fn label(self) -> &'static str {
        match self {
            TapMode::Mirror => "mirror",
            TapMode::MuteSourceWhenTapped => "muted",
        }
    }
}

/// Claude: changes whenever a request or response changes shape, so a client
/// can refuse a daemon it does not speak.
pub const IPC_VERSION: u32 = 6;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Status,
    ListApps,
    /// `tag` is the client's own name for the source, listed back with it.
    CreateSource { source: SourceSpec, tag: Option<String> },
    DestroySource { source_id: u32 },
    /// Replace the processes a tap source names, those it mixes or for a
    /// `TapAll` those it leaves out, keeping its routes running.
    SetTapProcesses { source_id: u32, pids: Vec<u32> },
    SetAirPlayLead { source_id: u32, lead_ms: u32 },
    ListSources,
    CreateRoute { source_id: u32, destination: Destination, volume: f32 },
    DestroyRoute { route_id: u32 },
    ListRoutes,
    SetVolume { route_id: u32, volume: f32 },
    /// Ask the AirPlay receiver a route plays to for its own volume, from 0.0
    /// (muted) to 1.0.
    SetReceiverVolume { route_id: u32, volume: f32 },
    /// Hand a WebRTC peer the answer to its offer, or the offer it answers.
    SetRemoteDescription { peer: PeerRef, generation: u32, sdp: String },
    CreateDevice {
        name: String,
        channels: Option<u32>,
        #[serde(default)]
        volume: Volume,
    },
    DestroyDevice { device_uid: String },
    ListDevices,
    GetActivity,
    ListSystemDevices,
    ListAirPlayReceivers,
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Error { message: String },
    Status(DaemonStatus),
    Apps(Vec<AppInfo>),
    Sources(Vec<SourceInfo>),
    Routes(Vec<RouteInfo>),
    SourceCreated { source_id: u32 },
    RouteCreated { route_id: u32 },
    DeviceCreated { device_uid: String },
    Devices(Vec<DeviceInfo>),
    Activity(ActivityInfo),
    SystemDevices(Vec<SystemDeviceInfo>),
    AirPlayReceivers(Vec<AirPlayReceiverInfo>),
}

/// Where a route's audio comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceSpec {
    /// The audio of these processes, mixed to stereo.
    Tap { pids: Vec<u32>, mode: TapMode },
    /// What every process but these and the engine's own plays, mixed to
    /// stereo: to the output device with this UID, or to any device.
    TapAll {
        except: Vec<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_uid: Option<String>,
        mode: TapMode,
    },
    AirPlay { name: String, lead_ms: u32 },
    /// AAC in MPEG-TS received over SRT.
    Srt(SrtSocket),
    /// Opus received from one WebRTC peer, decoded to 48 kHz stereo.
    WebRtc(WebRtcPeer),
}

/// Where a route sends its source's audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Destination {
    /// A Core Audio output device, by UID. With `delay_ms`, each frame sounds
    /// that long after its source captured it, so routes with one delay play
    /// in step, on this Mac and on Macs receiving the source over WebRTC.
    /// Codex: SRT sources cannot date their frames.
    Device {
        uid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latency_offset_ms: Option<i32>,
    },
    AirPlay {
        receiver: String,
        delay_ms: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latency_offset_ms: Option<i32>,
    },
    /// AAC in MPEG-TS sent over SRT.
    Srt(SrtSocket),
    /// Opus sent to one WebRTC peer: 48 kHz stereo in 20 ms packets.
    WebRtc(WebRtcPeer),
}

/// One end of a WebRTC peer link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebRtcPeer {
    /// The controller's id for the link, opaque to spaghetti.
    pub link: String,
    /// Bumped by the controller whenever the link must start over.
    pub generation: u32,
    pub role: PeerRole,
    /// STUN servers as host:port; empty for host candidates only.
    pub stun: Vec<String>,
    /// TURN servers, each adding a relayed candidate; empty for none.
    pub turn: Vec<TurnServer>,
}

/// A UDP TURN server and the credentials to allocate a relay on it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnServer {
    /// host:port
    pub address: String,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for TurnServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnServer")
            .field("address", &self.address)
            .field("username", &self.username)
            .field("credential", &"<redacted>")
            .finish()
    }
}

/// The side of the offer/answer exchange a peer takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerRole {
    Offer,
    Answer,
}

/// A WebRTC peer, by the source or route it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerRef {
    Source(u32),
    Route(u32),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SrtSocket {
    pub mode: SrtMode,
    pub latency_ms: u32,
    pub passphrase: Option<String>,
    /// AES key length in bytes: 16, 24 or 32. Only used with a passphrase.
    pub key_size: Option<u8>,
}

impl std::fmt::Debug for SrtSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtSocket")
            .field("mode", &self.mode)
            .field("latency_ms", &self.latency_ms)
            .field("passphrase", &self.passphrase.as_ref().map(|_| "<redacted>"))
            .field("key_size", &self.key_size)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SrtMode {
    /// Wait for a caller on this UDP port on every interface.
    Listen { port: u16 },
    /// Dial a listener.
    Call { host: String, port: u16 },
}

/// How media moves through one end of a source or route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowState {
    /// Not running, for example a tap no route reads from.
    Idle,
    /// Waiting for a peer or dialing one.
    Connecting,
    /// Running, but no media has moved yet.
    Connected,
    /// Media moved within the last few seconds.
    Flowing,
    /// Media moved before but not within the last few seconds.
    Stalled,
    /// The peer was never reached. Final until the spec changes.
    Unreachable,
    /// The connection to the peer ended. Final until the spec changes.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStatus {
    pub state: FlowState,
    /// Payload bytes moved so far: encoded bytes for SRT and WebRTC, PCM bytes otherwise.
    pub bytes: u64,
    /// The connected SRT or WebRTC peer.
    pub peer: Option<String>,
    /// Claude: most of a connected WebRTC flow's recent datagrams came through
    /// a TURN relay: this end's, or the remote's at one of this link's servers.
    pub relayed: bool,
    pub packets_lost: u64,
    pub packets_retransmitted: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub ipc_version: u32,
    pub source_count: u32,
    pub route_count: u32,
}

/// An app and the processes of it Core Audio knows.
#[derive(Debug, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub bundle_id: Option<String>,
    /// The app the processes run from: its `.app` on macOS, absent for a process
    /// outside any bundle, and its executable on Windows.
    pub bundle_path: Option<String>,
    pub pids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AirPlaySender {
    pub name: Option<String>,
    pub model: Option<String>,
    pub volume_db: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SourceInfo {
    pub source_id: u32,
    pub spec: SourceSpec,
    pub tag: Option<String>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub airplay_sender: Option<AirPlaySender>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    pub status: FlowStatus,
    /// A WebRTC peer's offer or answer, once it has one.
    pub local_description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RouteInfo {
    pub route_id: u32,
    pub source_id: u32,
    pub destination: Destination,
    pub volume: f32,
    pub status: FlowStatus,
    /// For a route to an AirPlay receiver, the receiver's own volume from 0.0
    /// to 1.0, as last asked or as the receiver last reported it.
    #[serde(default)]
    pub receiver_volume: Option<f32>,
    /// A WebRTC peer's offer or answer, once it has one.
    pub local_description: Option<String>,
}

/// Snapshot of driver-side audio activity, derived from the shared-memory region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityInfo {
    /// True when IO is running AND the driver wrote a block within the freshness window.
    pub active: bool,
    /// Frames-per-second over a ~500ms rolling window.
    pub frames_per_second: u64,
    /// Peak amplitude of the last block in dBFS. Floored at -96.0.
    pub peak_db: f32,
    /// Raw `io_running` flag from the driver.
    pub io_running: bool,
    /// Total frames the driver has ever written.
    pub total_frames: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub uid: String,
    pub name: String,
    pub channels: u32,
    /// True for the built-in Spaghetti device that cannot be destroyed.
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub volume: Volume,
}

/// A CoreAudio device as seen by the system — not necessarily daemon-managed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemDeviceInfo {
    pub uid: String,
    pub name: String,
    /// Output channel count (0 for input-only devices).
    pub channels: u32,
    /// False when the device has no output streams.
    pub is_output: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AirPlayReceiverInfo {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub support: AirPlaySupport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AirPlaySupport {
    Supported,
    Unsupported { reason: String },
}

/// Where the daemon listens: a Unix socket's path, or on Windows a named pipe's.
#[cfg(unix)]
pub const SOCKET_PATH: &str = "/tmp/spaghetti.sock";
#[cfg(windows)]
pub const SOCKET_PATH: &str = r"\\.\pipe\spaghetti";

/// Write a length-prefixed JSON message.
pub fn write_message<W: Write>(writer: &mut W, msg: &impl Serialize) -> IoResult<()> {
    let json = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let len = (json.len() as u32).to_be_bytes();
    writer.write_all(&len)?;
    writer.write_all(&json)?;
    writer.flush()
}

/// Claude: the longest message either end reads, far beyond any real one.
pub const MAX_MESSAGE_BYTES: usize = 16 << 20;

/// Read a length-prefixed JSON message.
pub fn read_message<R: Read, T: serde::de::DeserializeOwned>(reader: &mut R) -> IoResult<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("a message of {len} bytes is longer than any this protocol sends"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_longer_than_any_the_protocol_sends_is_refused_unread() {
        let length = ((MAX_MESSAGE_BYTES + 1) as u32).to_be_bytes();
        let read = read_message::<_, Response>(&mut &length[..]).unwrap_err();
        assert_eq!(read.kind(), std::io::ErrorKind::InvalidData);
        let mut fits = Vec::new();
        write_message(&mut fits, &Response::Ok).unwrap();
        assert!(matches!(
            read_message::<_, Response>(&mut &fits[..]),
            Ok(Response::Ok)
        ));
    }

    /// Claude: `value` serializes to exactly `json`, and `json` reads back to it.
    fn golden<T: Serialize + serde::de::DeserializeOwned>(value: &T, json: &str) {
        assert_eq!(serde_json::to_string(value).unwrap(), json);
        let read: T = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), json);
    }

    fn answering() -> WebRtcPeer {
        WebRtcPeer {
            link: "link-7".into(),
            generation: 2,
            role: PeerRole::Answer,
            stun: vec!["stun.l.google.com:19302".into(), "203.0.113.9:3478".into()],
            turn: vec![TurnServer {
                address: "turn.example.net:3478".into(),
                username: "1767225600:link-7".into(),
                credential: "c2VjcmV0".into(),
            }],
        }
    }

    fn offering() -> WebRtcPeer {
        WebRtcPeer {
            link: "link-7".into(),
            generation: 3,
            role: PeerRole::Offer,
            stun: Vec::new(),
            turn: Vec::new(),
        }
    }

    const ANSWERING: &str = r#"{"link":"link-7","generation":2,"role":"Answer","stun":["stun.l.google.com:19302","203.0.113.9:3478"],"turn":[{"address":"turn.example.net:3478","username":"1767225600:link-7","credential":"c2VjcmV0"}]}"#;
    const OFFERING: &str = r#"{"link":"link-7","generation":3,"role":"Offer","stun":[],"turn":[]}"#;

    fn connecting() -> FlowStatus {
        FlowStatus {
            state: FlowState::Connecting,
            bytes: 0,
            peer: None,
            relayed: false,
            packets_lost: 0,
            packets_retransmitted: 0,
        }
    }

    #[test]
    fn a_device_destination_carries_its_delay_only_when_it_has_one() {
        golden(
            &Destination::Device {
                uid: "Speakers".into(),
                delay_ms: None,
                latency_offset_ms: None,
            },
            r#"{"Device":{"uid":"Speakers"}}"#,
        );
        golden(
            &Destination::Device {
                uid: "Speakers".into(),
                delay_ms: Some(300),
                latency_offset_ms: None,
            },
            r#"{"Device":{"uid":"Speakers","delay_ms":300}}"#,
        );
    }

    #[test]
    fn latency_offsets_have_a_signed_optional_wire_shape() {
        for encoded in [
            r#"{"Device":{"uid":"Speakers","delay_ms":2500,"latency_offset_ms":-47}}"#,
            r#"{"AirPlay":{"receiver":"C4:38:75:04:5E:80","delay_ms":2500,"latency_offset_ms":83}}"#,
            r#"{"Device":{"uid":"Speakers","delay_ms":2500,"latency_offset_ms":0}}"#,
        ] {
            let destination: Destination = serde_json::from_str(encoded).unwrap();
            golden(&destination, encoded);
        }
        assert_eq!(IPC_VERSION, 6);
    }

    #[test]
    fn airplay_messages_have_a_fixed_wire_shape() {
        golden(&Request::ListAirPlayReceivers, r#""ListAirPlayReceivers""#);
        golden(
            &Request::CreateRoute {
                source_id: 4,
                destination: Destination::AirPlay {
                    receiver: "C4:38:75:04:5E:80".into(),
                    delay_ms: 2500,
                    latency_offset_ms: None,
                },
                volume: 1.0,
            },
            r#"{"CreateRoute":{"source_id":4,"destination":{"AirPlay":{"receiver":"C4:38:75:04:5E:80","delay_ms":2500}},"volume":1.0}}"#,
        );
        assert!(
            serde_json::from_str::<Destination>(r#"{"AirPlay":{"receiver":"C4:38:75:04:5E:80"}}"#)
                .is_err()
        );
        golden(
            &Response::AirPlayReceivers(vec![
                AirPlayReceiverInfo {
                    id: "C4:38:75:04:5E:80".into(),
                    name: "Kitchen".into(),
                    model: Some("Speaker".into()),
                    support: AirPlaySupport::Supported,
                },
                AirPlayReceiverInfo {
                    id: "C4:38:75:04:5E:81".into(),
                    name: "Living room".into(),
                    model: None,
                    support: AirPlaySupport::Unsupported {
                        reason: "pairing required".into(),
                    },
                },
            ]),
            r#"{"AirPlayReceivers":[{"id":"C4:38:75:04:5E:80","name":"Kitchen","model":"Speaker","support":"Supported"},{"id":"C4:38:75:04:5E:81","name":"Living room","model":null,"support":{"Unsupported":{"reason":"pairing required"}}}]}"#,
        );
    }

    #[test]
    fn webrtc_specs_have_a_fixed_wire_shape() {
        golden(&answering(), ANSWERING);
        golden(&offering(), OFFERING);
        golden(&SourceSpec::WebRtc(answering()), &format!(r#"{{"WebRtc":{ANSWERING}}}"#));
        golden(&Destination::WebRtc(offering()), &format!(r#"{{"WebRtc":{OFFERING}}}"#));
        golden(
            &answering().turn[0],
            r#"{"address":"turn.example.net:3478","username":"1767225600:link-7","credential":"c2VjcmV0"}"#,
        );
        golden(&PeerRole::Offer, r#""Offer""#);
        golden(&PeerRole::Answer, r#""Answer""#);
        golden(&PeerRef::Source(4), r#"{"Source":4}"#);
        golden(&PeerRef::Route(9), r#"{"Route":9}"#);
        golden(&FlowState::Unreachable, r#""Unreachable""#);
        golden(&FlowState::Lost, r#""Lost""#);
    }

    #[test]
    fn a_turn_credential_stays_out_of_debug_output() {
        let debug = format!("{:?}", answering());
        assert!(debug.contains("turn.example.net:3478"), "{debug}");
        assert!(debug.contains("1767225600:link-7"), "{debug}");
        assert!(!debug.contains("c2VjcmV0"), "{debug}");
    }

    #[test]
    fn webrtc_requests_have_a_fixed_wire_shape() {
        golden(
            &Request::SetRemoteDescription {
                peer: PeerRef::Route(9),
                generation: 3,
                sdp: "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n".into(),
            },
            r#"{"SetRemoteDescription":{"peer":{"Route":9},"generation":3,"sdp":"v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\n"}}"#,
        );
        golden(
            &Request::CreateSource {
                source: SourceSpec::WebRtc(answering()),
                tag: Some("mic".into()),
            },
            &format!(r#"{{"CreateSource":{{"source":{{"WebRtc":{ANSWERING}}},"tag":"mic"}}}}"#),
        );
        golden(
            &Request::CreateRoute {
                source_id: 4,
                destination: Destination::WebRtc(offering()),
                volume: 1.0,
            },
            &format!(r#"{{"CreateRoute":{{"source_id":4,"destination":{{"WebRtc":{OFFERING}}},"volume":1.0}}}}"#),
        );
    }

    #[test]
    fn listings_carry_the_local_description() {
        golden(
            &SourceInfo {
                source_id: 4,
                spec: SourceSpec::WebRtc(answering()),
                tag: None,
                label: "link-7".into(),
                airplay_sender: None,
                failure: None,
                status: connecting(),
                local_description: Some("v=0\r\n".into()),
            },
            &format!(
                r#"{{"source_id":4,"spec":{{"WebRtc":{ANSWERING}}},"tag":null,"label":"link-7","status":{{"state":"Connecting","bytes":0,"peer":null,"relayed":false,"packets_lost":0,"packets_retransmitted":0}},"local_description":"v=0\r\n"}}"#
            ),
        );
        golden(
            &RouteInfo {
                route_id: 9,
                source_id: 4,
                destination: Destination::WebRtc(offering()),
                volume: 0.5,
                status: FlowStatus {
                    state: FlowState::Flowing,
                    bytes: 1200,
                    peer: Some("203.0.113.1:3478".into()),
                    relayed: true,
                    packets_lost: 3,
                    packets_retransmitted: 0,
                },
                receiver_volume: None,
                local_description: None,
            },
            &format!(
                r#"{{"route_id":9,"source_id":4,"destination":{{"WebRtc":{OFFERING}}},"volume":0.5,"status":{{"state":"Flowing","bytes":1200,"peer":"203.0.113.1:3478","relayed":true,"packets_lost":3,"packets_retransmitted":0}},"receiver_volume":null,"local_description":null}}"#
            ),
        );
    }
}
