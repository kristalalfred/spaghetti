use std::time::Instant;

use airplay::{Presentation, Speaker, SpeakerEvent};
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let name = std::env::args().nth(1).ok_or("usage: receive NAME")?;
    let mut timing: Option<Presentation> = None;
    let speaker = Speaker::advertise(&name, move |event| match event {
        SpeakerEvent::SessionStarted(sender) => println!("session {sender:?}"),
        SpeakerEvent::Format {
            format,
            buffered,
            presentation,
        } => {
            println!(
                "{} {format:?}",
                if buffered { "buffered" } else { "realtime" }
            );
            timing = Some(presentation);
        }
        SpeakerEvent::VolumeDb(db) => println!("volume {db} dB"),
        SpeakerEvent::Rate(rate) => println!("rate {rate}"),
        SpeakerEvent::Flush(range) => println!("flush {range:?}"),
        SpeakerEvent::Frame { position, data } => {
            let now = Instant::now();
            let at = timing.as_ref().and_then(|p| p.at(position.rtp_time));
            let presentation = match at {
                Some(t) => format!(
                    "{t:?} ({:+.3} ms)",
                    (t.duration_since(now).as_secs_f64() - now.duration_since(t).as_secs_f64())
                        * 1000.0
                ),
                None => "pending".into(),
            };
            println!(
                "seq {} RTP {} {} bytes at {presentation} arrived {now:?}",
                position.sequence,
                position.rtp_time,
                data.len()
            );
        }
        SpeakerEvent::StreamEnded => {
            timing = None;
            println!("stream ended");
        }
        SpeakerEvent::SessionEnded => {
            timing = None;
            println!("session ended");
        }
    })?;
    println!("Advertising {name:?} on port {}", speaker.port());
    loop {
        std::thread::park();
    }
}
