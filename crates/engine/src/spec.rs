//! Claude: what the engine's sources read and its routes play to. The IPC
//! protocol carries the sources and destinations another process can ask
//! for; a program embedding the engine also names the inputs and outputs it
//! registered, which exist only in its own process.

use spaghetti_common::ipc_protocol::{self as wire, FlowStatus, SrtSocket, TapMode, WebRtcPeer};

/// Claude: what a source reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceSpec {
    /// Claude: the audio of these processes, mixed to stereo.
    Tap { pids: Vec<u32>, mode: TapMode },
    /// Claude: what every process but `except` and this one plays, mixed to
    /// stereo: to the output device `device_uid` names, or to any device.
    TapAll {
        except: Vec<u32>,
        device_uid: Option<String>,
        mode: TapMode,
    },
    AirPlay { name: String, lead_ms: u32 },
    /// Claude: AAC in MPEG-TS received over SRT, decoded to 48 kHz stereo.
    Srt(SrtSocket),
    /// Claude: Opus received from one WebRTC peer, decoded to 48 kHz stereo.
    WebRtc(WebRtcPeer),
    /// Claude: the program input registered under this name.
    Program { input: String },
    /// Claude: what a Core Audio input device captures, from its first input
    /// stream: its first two channels, or its one channel on both. Each frame
    /// is dated by when it reached the device, its input latency counted back
    /// from the device's time stamp, and counted by the device's frame count.
    Input { device_uid: String },
}

impl SourceSpec {
    pub(crate) fn tap(&self) -> Option<(Tapped, TapMode)> {
        match self {
            Self::Tap { pids, mode } => Some((Tapped::Processes(pids.clone()), *mode)),
            Self::TapAll {
                except,
                device_uid,
                mode,
            } => Some((
                Tapped::AllBut {
                    except: except.clone(),
                    device_uid: device_uid.clone(),
                },
                *mode,
            )),
            _ => None,
        }
    }
}

/// Claude: the processes a tap captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tapped {
    Processes(Vec<u32>),
    /// Claude: every process but these and this one, playing to the device
    /// with this UID, or to any device.
    AllBut {
        except: Vec<u32>,
        device_uid: Option<String>,
    },
}

#[cfg(any(target_os = "macos", test))]
impl Tapped {
    /// Claude: the processes it names: those it captures, or those it leaves
    /// out.
    pub(crate) fn pids(&self) -> &[u32] {
        match self {
            Self::Processes(pids) | Self::AllBut { except: pids, .. } => pids,
        }
    }

    pub(crate) fn with_pids(&self, pids: Vec<u32>) -> Self {
        match self {
            Self::Processes(_) => Self::Processes(pids),
            Self::AllBut { device_uid, .. } => Self::AllBut {
                except: pids,
                device_uid: device_uid.clone(),
            },
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn device_uid(&self) -> Option<&str> {
        match self {
            Self::Processes(_) => None,
            Self::AllBut { device_uid, .. } => device_uid.as_deref(),
        }
    }
}

/// Claude: where a route plays its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// Claude: a Core Audio output device, by UID. With `delay_ms`, each frame
    /// sounds that long after its source captured it.
    Device {
        uid: String,
        delay_ms: Option<u32>,
        latency_offset_ms: Option<i32>,
    },
    AirPlay {
        receiver: String,
        delay_ms: u32,
        latency_offset_ms: Option<i32>,
    },
    /// Claude: AAC in MPEG-TS sent over SRT.
    Srt(SrtSocket),
    /// Claude: Opus sent to one WebRTC peer.
    WebRtc(WebRtcPeer),
    /// Claude: the program output registered under this name, mixed with the
    /// other routes to it. With `delay_ms`, each frame is heard that long
    /// after its source captured it, by the `heard` times the program passes,
    /// corrected by `latency_offset_ms` as a device's latency is.
    Program {
        output: String,
        delay_ms: Option<u32>,
        latency_offset_ms: Option<i32>,
    },
}

/// Claude: whether a route's output is playing it, as of the output's latest
/// render. An output that runs renders again within 100 ms plus the time 4096
/// frames take at its rate, 185 ms at 48 kHz; past that it counts as stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playback {
    /// Claude: the latest render played the route's source, at whatever volume.
    Playing,
    /// Claude: the latest render played the route silence: the route waits for
    /// enough audio or for its schedule, or the output refused the render.
    Silent,
    /// Claude: the output has not rendered within 100 ms plus the time 4096
    /// frames take at its rate.
    Stopped,
}

#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub source_id: u32,
    pub spec: SourceSpec,
    pub tag: Option<String>,
    pub label: String,
    pub airplay_sender: Option<wire::AirPlaySender>,
    pub status: FlowStatus,
    /// Claude: why the source stopped, or why it could not start the last time
    /// a route needed it.
    pub failure: Option<String>,
    /// Claude: a WebRTC peer's offer or answer, once it has one.
    pub local_description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub route_id: u32,
    pub source_id: u32,
    pub destination: Destination,
    pub volume: f32,
    pub status: FlowStatus,
    /// Claude: for a route to a device or a program output; a network route
    /// has no output of its own to play it.
    pub playback: Option<Playback>,
    /// Claude: for a route to an AirPlay receiver, the receiver's own volume
    /// from 0 to 1, as last asked or as the receiver last reported it.
    pub receiver_volume: Option<f32>,
    /// Claude: a WebRTC peer's offer or answer, once it has one.
    pub local_description: Option<String>,
}

impl From<wire::SourceSpec> for SourceSpec {
    fn from(spec: wire::SourceSpec) -> Self {
        match spec {
            wire::SourceSpec::Tap { pids, mode } => Self::Tap { pids, mode },
            wire::SourceSpec::TapAll {
                except,
                device_uid,
                mode,
            } => Self::TapAll {
                except,
                device_uid,
                mode,
            },
            wire::SourceSpec::AirPlay { name, lead_ms } => Self::AirPlay { name, lead_ms },
            wire::SourceSpec::Srt(socket) => Self::Srt(socket),
            wire::SourceSpec::WebRtc(peer) => Self::WebRtc(peer),
        }
    }
}

impl From<wire::Destination> for Destination {
    fn from(destination: wire::Destination) -> Self {
        match destination {
            wire::Destination::Device {
                uid,
                delay_ms,
                latency_offset_ms,
            } => Self::Device {
                uid,
                delay_ms,
                latency_offset_ms,
            },
            wire::Destination::AirPlay {
                receiver,
                delay_ms,
                latency_offset_ms,
            } => Self::AirPlay {
                receiver,
                delay_ms,
                latency_offset_ms,
            },
            wire::Destination::Srt(socket) => Self::Srt(socket),
            wire::Destination::WebRtc(peer) => Self::WebRtc(peer),
        }
    }
}

/// Claude: a source or destination that only means something in the
/// process that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InProcess(pub String);

impl std::fmt::Display for InProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} exists only in the process that made it", self.0)
    }
}

impl std::error::Error for InProcess {}

impl TryFrom<SourceSpec> for wire::SourceSpec {
    type Error = InProcess;

    fn try_from(spec: SourceSpec) -> Result<Self, InProcess> {
        match spec {
            SourceSpec::Tap { pids, mode } => Ok(Self::Tap { pids, mode }),
            SourceSpec::TapAll {
                except,
                device_uid,
                mode,
            } => Ok(Self::TapAll {
                except,
                device_uid,
                mode,
            }),
            SourceSpec::AirPlay { name, lead_ms } => Ok(Self::AirPlay { name, lead_ms }),
            SourceSpec::Srt(socket) => Ok(Self::Srt(socket)),
            SourceSpec::WebRtc(peer) => Ok(Self::WebRtc(peer)),
            SourceSpec::Program { input } => Err(InProcess(format!("program input '{input}'"))),
            SourceSpec::Input { device_uid } => Err(InProcess(format!(
                "a source of input device '{device_uid}'"
            ))),
        }
    }
}

impl TryFrom<Destination> for wire::Destination {
    type Error = InProcess;

    fn try_from(destination: Destination) -> Result<Self, InProcess> {
        match destination {
            Destination::Device {
                uid,
                delay_ms,
                latency_offset_ms,
            } => Ok(Self::Device {
                uid,
                delay_ms,
                latency_offset_ms,
            }),
            Destination::AirPlay {
                receiver,
                delay_ms,
                latency_offset_ms,
            } => Ok(Self::AirPlay {
                receiver,
                delay_ms,
                latency_offset_ms,
            }),
            Destination::Srt(socket) => Ok(Self::Srt(socket)),
            Destination::WebRtc(peer) => Ok(Self::WebRtc(peer)),
            Destination::Program { output, .. } => {
                Err(InProcess(format!("program output '{output}'")))
            }
        }
    }
}

impl TryFrom<SourceInfo> for wire::SourceInfo {
    type Error = InProcess;

    fn try_from(info: SourceInfo) -> Result<Self, InProcess> {
        Ok(Self {
            source_id: info.source_id,
            spec: info.spec.try_into()?,
            tag: info.tag,
            label: info.label,
            airplay_sender: info.airplay_sender,
            failure: info.failure,
            status: info.status,
            local_description: info.local_description,
        })
    }
}

impl TryFrom<RouteInfo> for wire::RouteInfo {
    type Error = InProcess;

    fn try_from(info: RouteInfo) -> Result<Self, InProcess> {
        Ok(Self {
            route_id: info.route_id,
            source_id: info.source_id,
            destination: info.destination.try_into()?,
            volume: info.volume,
            status: info.status,
            receiver_volume: info.receiver_volume,
            local_description: info.local_description,
        })
    }
}

#[cfg(test)]
mod tests {
    use spaghetti_common::ipc_protocol::{FlowState, PeerRole, SrtMode};

    use super::*;

    fn srt() -> SrtSocket {
        SrtSocket {
            mode: SrtMode::Listen { port: 9000 },
            latency_ms: 120,
            passphrase: None,
            key_size: None,
        }
    }

    #[test]
    fn every_wire_source_and_destination_converts_there_and_back() {
        let peer = WebRtcPeer {
            link: "a".into(),
            generation: 1,
            role: PeerRole::Offer,
            stun: Vec::new(),
            turn: Vec::new(),
        };
        let sources = [
            wire::SourceSpec::Tap {
                pids: vec![1, 2],
                mode: TapMode::Mirror,
            },
            wire::SourceSpec::TapAll {
                except: vec![3],
                device_uid: Some("d".into()),
                mode: TapMode::MuteSourceWhenTapped,
            },
            wire::SourceSpec::TapAll {
                except: Vec::new(),
                device_uid: None,
                mode: TapMode::Mirror,
            },
            wire::SourceSpec::AirPlay { name: "Kitchen".into(), lead_ms: 250 },
            wire::SourceSpec::Srt(srt()),
            wire::SourceSpec::WebRtc(peer.clone()),
        ];
        for spec in sources {
            let back: wire::SourceSpec = SourceSpec::from(spec.clone()).try_into().unwrap();
            assert_eq!(back, spec);
        }
        let destinations = [
            wire::Destination::Device {
                uid: "d".into(),
                delay_ms: Some(300),
                latency_offset_ms: None,
            },
            wire::Destination::Device {
                uid: "d".into(),
                delay_ms: None,
                latency_offset_ms: None,
            },
            wire::Destination::AirPlay {
                receiver: "AA:BB:CC:DD:EE:FF".into(),
                delay_ms: 2500,
                latency_offset_ms: None,
            },
            wire::Destination::Srt(srt()),
            wire::Destination::WebRtc(peer),
        ];
        for destination in destinations {
            let back: wire::Destination =
                Destination::from(destination.clone()).try_into().unwrap();
            assert_eq!(back, destination);
        }
    }

    #[test]
    fn replacing_the_processes_an_all_but_tap_names_keeps_its_device() {
        let (tapped, mode) = SourceSpec::TapAll {
            except: vec![1],
            device_uid: Some("d".into()),
            mode: TapMode::Mirror,
        }
        .tap()
        .unwrap();
        assert_eq!(mode, TapMode::Mirror);
        assert_eq!(
            tapped.with_pids(vec![2, 3]),
            Tapped::AllBut {
                except: vec![2, 3],
                device_uid: Some("d".into()),
            }
        );
        assert_eq!(Tapped::Processes(vec![1]).with_pids(vec![2]).pids(), [2]);
    }

    #[test]
    fn latency_offsets_survive_the_engine_wire_boundary() {
        for encoded in [
            r#"{"Device":{"uid":"Speakers","delay_ms":2500,"latency_offset_ms":83}}"#,
            r#"{"AirPlay":{"receiver":"C4:38:75:04:5E:80","delay_ms":2500,"latency_offset_ms":-47}}"#,
        ] {
            let wire: wire::Destination = serde_json::from_str(encoded).unwrap();
            let back: wire::Destination = Destination::from(wire).try_into().unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), encoded);
        }
    }

    #[test]
    fn program_endpoints_have_no_wire_form() {
        let route = RouteInfo {
            route_id: 1,
            source_id: 1,
            destination: Destination::Program {
                output: "speaker".into(),
                delay_ms: None,
                latency_offset_ms: None,
            },
            volume: 1.0,
            status: FlowStatus {
                state: FlowState::Idle,
                bytes: 0,
                peer: None,
                relayed: false,
                packets_lost: 0,
                packets_retransmitted: 0,
            },
            playback: Some(Playback::Stopped),
            receiver_volume: None,
            local_description: None,
        };
        let refused = wire::RouteInfo::try_from(route).unwrap_err();
        assert_eq!(refused, InProcess("program output 'speaker'".into()));
        let refused = wire::SourceSpec::try_from(SourceSpec::Program {
            input: "mic".into(),
        });
        assert!(refused.is_err());
        let refused = wire::SourceSpec::try_from(SourceSpec::Input {
            device_uid: "BuiltInMicrophoneDevice".into(),
        });
        assert!(refused.is_err());
    }
}
