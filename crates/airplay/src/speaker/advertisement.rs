use std::net::SocketAddr;

use ed25519_dalek::SigningKey;
use plist::Value;

use super::format::BUFFERED_FORMATS;
use crate::airplay2::{ALAC_44100_16_2, dictionary, uuid_v4};
use crate::browse::Kind;
#[cfg(unix)]
use crate::dns_sd as dns;
#[cfg(windows)]
use crate::dns_service as dns;
use crate::receiver::{ReceiverId, Txt};

const MODEL: &str = "Spaghetti";
const VERSION: &str = "366.0";
const AUDIO: u64 = 1 << 9;
const FP_SETUP: u64 = 1 << 14;
const AUDIO_FORMATS: u64 = (1 << 18) | (1 << 19) | (1 << 20);
const RAOP: u64 = 1 << 30;
const ENCRYPTION: u64 = 1 << 38;
const BUFFERED_PTP: u64 = (1 << 40) | (1 << 41);
const TRANSIENT: u64 = 1 << 48;
const FEATURES: u64 =
    AUDIO | FP_SETUP | AUDIO_FORMATS | (1 << 22) | RAOP | ENCRYPTION | BUFFERED_PTP | TRANSIENT;
const STATUS: u64 = 4;

pub(super) struct Advertisement {
    pub name: String,
    device: ReceiverId,
    uuid: String,
    psi: String,
    key: [u8; 32],
    pub airplay: Txt,
    raop: Txt,
}

impl Advertisement {
    pub fn new(name: &str) -> Result<Self, String> {
        if name.trim().is_empty() || name.contains('\0') || name.len() > 50 {
            return Err("a speaker name needs 1 to 50 bytes without NUL".into());
        }
        let mut seed = [0; 32];
        getrandom::fill(&mut seed).map_err(|e| e.to_string())?;
        let key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let pk: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let mut mac: [u8; 6] = key[..6].try_into().unwrap();
        mac[0] = mac[0] & !3 | 2;
        let device = mac
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>()
            .parse()?;
        let uuid = uuid_v4(key[6..22].try_into().unwrap());
        let psi = uuid_v4(key[16..].try_into().unwrap());
        let features = format!("0x{:X},0x{:X}", FEATURES as u32, FEATURES >> 32);
        let airplay = Txt::from_strings([
            "protovers=1.1",
            &format!("deviceid={device}"),
            &format!("features={features}"),
            &format!("model={MODEL}"),
            &format!("flags=0x{STATUS:X}"),
            &format!("srcvers={VERSION}"),
            "acl=0",
            "rsf=0x0",
            &format!("pi={uuid}"),
            &format!("psi={psi}"),
            &format!("gid={uuid}"),
            "igl=0",
            "gcgl=0",
            &format!("pk={pk}"),
            "vv=2",
        ]);
        let raop = Txt::from_strings([
            "txtvers=1",
            "ch=2",
            "cn=1,2",
            "et=4",
            "sr=44100",
            "ss=16",
            "tp=TCP,UDP",
            "vn=65537",
            "da=true",
            "sv=false",
            "pw=false",
            &format!("am={MODEL}"),
            &format!("ft={features}"),
            &format!("sf=0x{STATUS:X}"),
            &format!("vs={VERSION}"),
            &format!("pk={pk}"),
        ]);
        Ok(Self {
            name: name.to_owned(),
            device,
            uuid,
            psi,
            key,
            airplay,
            raop,
        })
    }

    pub fn register(&self, port: u16) -> Result<[dns::Registration; 2], String> {
        let raop = format!("{}@{}", self.device.as_str().replace(':', ""), self.name);
        Ok([
            dns::register(Kind::AirPlay, &self.name, port, &self.airplay)?,
            dns::register(Kind::Raop, &raop, port, &self.raop)?,
        ])
    }

    pub fn info(&self, sender: SocketAddr, volume: f64) -> Value {
        dictionary([
            ("name", self.name.clone().into()),
            ("deviceID", self.device.to_string().into()),
            ("macAddress", self.device.to_string().into()),
            ("model", MODEL.into()),
            ("features", FEATURES.into()),
            ("statusFlags", STATUS.into()),
            ("sourceVersion", VERSION.into()),
            ("protocolVersion", "1.1".into()),
            ("vv", 2u64.into()),
            ("pi", self.uuid.clone().into()),
            ("psi", self.psi.clone().into()),
            ("pk", Value::Data(self.key.to_vec())),
            ("senderAddress", sender.to_string().into()),
            ("txtAirPlay", Value::Data(self.airplay.encode())),
            ("initialVolume", Value::Real(volume)),
            ("volumeControlType", 3u64.into()),
            ("canRecordScreenStream", false.into()),
            (
                "supportedFormats",
                dictionary([
                    ("audioStream", ALAC_44100_16_2.into()),
                    ("bufferStream", BUFFERED_FORMATS.into()),
                ]),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_services_and_info_describe_the_same_audio_only_speaker() {
        let advertisement = Advertisement::new("Studio").unwrap();
        let info = advertisement
            .info("127.0.0.1:1234".parse().unwrap(), -12.0)
            .into_dictionary()
            .unwrap();
        let encoded = Txt::parse(info["txtAirPlay"].as_data().unwrap());
        assert_eq!(encoded, advertisement.airplay);
        assert_eq!(encoded.get("deviceid"), info["deviceID"].as_string());
        assert_eq!(encoded.get("pi"), info["pi"].as_string());
        assert_eq!(encoded.get("psi"), info["psi"].as_string());
        assert_eq!(encoded.get("features"), advertisement.raop.get("ft"));
        let features = info["features"].as_unsigned_integer().unwrap();
        assert_eq!(encoded.get("features"), Some("0x405C4200,0x10340"));
        assert_eq!(features, 0x0001_0340_405C_4200);
        for bit in [0, 1, 2, 3, 4, 5, 7, 8, 13, 33, 42, 46] {
            assert_eq!(features & (1 << bit), 0);
        }
        for bit in [9, 14, 19, 20, 38, 40, 41, 48] {
            assert_ne!(features & (1 << bit), 0);
        }
        assert!(Advertisement::new(&"a".repeat(51)).is_err());
    }
}
