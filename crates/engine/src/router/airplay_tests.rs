use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use super::*;
use crate::{HostTime, host_time};

const LATENCY: Duration = Duration::from_millis(27);
const RATE: f64 = 48000.0;
const PERIOD: Duration = Duration::from_millis(5);

fn route(router: &mut Router, source: u32, lead: u32) -> ProgramOutput {
    let output = format!("silent-{lead}");
    let sink = router.add_program_output(&output, RATE, LATENCY).unwrap();
    router.create_route(source, Destination::Program {
        output,
        delay_ms: Some(lead),
        latency_offset_ms: None,
    }, 1.0).unwrap();
    sink
}

fn render(output: &mut ProgramOutput, at: Instant) -> [f32; 240] {
    thread::sleep(at.saturating_duration_since(Instant::now()));
    let (_, ticks) = host_time::sample(at + LATENCY, host_time::ticks_per_second());
    let mut left = [0.0; 240];
    output.render([&mut left, &mut [0.0; 240]], HostTime::from_ticks(ticks)).unwrap();
    left
}

fn measure(audio: &[f32], times: &[Instant], lead: u32, start: Instant) {
    let mut worst = 0.0f64;
    for (i, &play_at) in times.iter().enumerate() {
        let expected = (play_at - (start + LATENCY)).as_secs_f64() * RATE
            + 176.0 * RATE / f64::from(airplay::SAMPLE_RATE);
        let first = expected as usize - 144;
        let (index, &peak) = audio[first..first + 288].iter().enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
        let delta_ms = (first as f64 + index as f64 - expected) / RATE * 1000.0;
        assert!(peak > 0.01, "lead {lead}, packet {i}, peak {peak}, offset {delta_ms} ms");
        worst = worst.max(delta_ms.abs());
    }
    eprintln!("lead {lead} ms, {} packets, maximum error {worst:.3} ms", times.len());
    assert!(worst < 2.0);
}

#[test]
fn alac_packets_play_at_the_senders_times_across_a_lead_change() {
    let (mut source, sender) = AirPlaySource::loopback(180);
    let monitor = Arc::new(Ring::new(RATE));
    source.add_sink(monitor.clone()).unwrap();
    let mut router = Router::new();
    let spec = SourceSpec::AirPlay { name: source.label.clone(), lead_ms: 180 };
    router.sources.insert(1, SourceEntry { spec, tag: None, source: Source::AirPlay(source) });
    let mut first = route(&mut router, 1, 180);
    let (send, renders) = mpsc::channel();
    let stream = sender.send(move |render| {
        for plane in render.channels {
            plane.fill(0.0);
            plane[176] = 0.85;
        }
        let _ = send.send(render.play_at);
    });
    stream.set_volume(1.0);
    let times: Vec<_> = (0..220).map(|_| {
        renders.recv_timeout(Duration::from_secs(12)).unwrap_or_else(|e| {
            panic!("{e}: {:?}", stream.status())
        })
    }).collect();
    let start = times[0] - Duration::from_millis(90);
    let mut tick = start;
    let mut old = Vec::new();
    while tick < times[65] {
        old.extend(render(&mut first, tick));
        tick += PERIOD;
    }
    assert!(monitor.take_discontinuity().is_some());
    let sender = router.list_sources().pop().unwrap().airplay_sender.unwrap();
    assert_eq!(sender.volume_db, 0.0);
    let mut second = route(&mut router, 1, 380);
    router.set_airplay_lead(1, 380).unwrap();
    let info = router.list_sources().pop().unwrap();
    assert_eq!(info.airplay_sender.as_ref(), Some(&sender));
    assert!(matches!(info.spec, SourceSpec::AirPlay { lead_ms: 380, .. }));
    let switch = tick;
    let mut new = Vec::new();
    while tick < times[219] + PERIOD {
        old.extend(render(&mut first, tick));
        new.extend(render(&mut second, tick));
        tick += PERIOD;
    }
    assert!(monitor.run_ended());
    let mut boundary = 0;
    while let Some(popped) = monitor.pop_push(&mut [0.0; 1024]) {
        assert_eq!(popped.offset, 0);
        boundary += 1;
    }
    assert!((65..105).contains(&boundary));
    measure(&old, &times[..boundary], 180, start);
    measure(&new, &times[boundary..], 380, switch);
    stream.stop().wait();
    let deadline = Instant::now() + Duration::from_secs(3);
    while router.list_sources()[0].airplay_sender.is_some() {
        assert!(Instant::now() < deadline);
        thread::sleep(PERIOD);
    }
    assert_eq!(router.list_sources()[0].status.state, FlowState::Idle);
}

#[test]
#[ignore = "advertises Receiver test until interrupted"]
fn live_airplay_receiver() {
    let mut router = Router::new();
    let lead_ms = 250;
    let spec = SourceSpec::AirPlay { name: "Receiver test".into(), lead_ms };
    let id = router.create_source(spec, None).unwrap();
    let mut output = route(&mut router, id, lead_ms);
    let reference = Arc::new(Ring::new(RATE));
    router.sources.get_mut(&id).unwrap().source.add_sink(reference.clone()).unwrap();
    let frequency = host_time::ticks_per_second();
    let mut buffer = vec![0.0; 16384];
    let mut pending = None;
    let mut samples = Vec::new();
    let mut last = None;
    let mut tick = Instant::now();
    let mut next = tick;
    eprintln!("Receiver test ready. Silent 48 kHz program output, 250 ms lead, 27 ms latency.");
    loop {
        if tick.elapsed() > Duration::from_millis(100) {
            tick = Instant::now();
            pending = None;
        }
        let audio = render(&mut output, tick);
        let (_, heard) = host_time::sample(tick + LATENCY, frequency);
        tick += PERIOD;
        if reference.take_discontinuity().is_some() {
            pending = None;
        }
        while let Some(popped) = reference.pop_push(&mut buffer) {
            if tick >= next && popped.frames >= 256 {
                let due = popped.push.captured.unwrap() + host_time::from_nanos(250_000_000);
                let probe = buffer[..512].iter().step_by(2).copied().collect::<Vec<_>>();
                let energy = probe.iter().map(|s| s * s).sum::<f32>();
                if energy > 1e-8 {
                    pending = Some((due, probe, energy));
                    samples.clear();
                    next = tick + Duration::from_secs(1);
                }
            }
        }
        if let Some((due, probe, energy)) = &pending {
            let frame = ((heard as f64 - *due as f64) * RATE / frequency).round() as i64;
            if frame >= -720 {
                samples.extend(audio);
                if frame >= 720 {
                    let first = frame + 240 - samples.len() as i64;
                    let best = samples.windows(probe.len()).enumerate().map(|(i, window)| {
                        let cross = window.iter().zip(probe).map(|(x, y)| x * y).sum::<f32>();
                        let power = window.iter().map(|x| x * x).sum::<f32>();
                        (first + i as i64, cross / (power * energy).sqrt().max(1e-12))
                    }).max_by(|a, b| a.1.total_cmp(&b.1));
                    if let Some((offset, score)) = best {
                        let at = *due as f64 / frequency;
                        let delta = offset as f64 / RATE;
                        if score > 0.9 {
                            eprintln!("presentation {at:.6} s, output {:.6} s, error {:+.3} ms, correlation {score:.3}",
                                at + delta, delta * 1000.0);
                        } else {
                            eprintln!("presentation {at:.6} s, no reliable match (correlation {score:.3})");
                        }
                    }
                    pending = None;
                }
            }
        }
        let info = router.list_sources().pop().unwrap();
        let state = (info.airplay_sender, info.status.state, info.failure);
        if last.as_ref() != Some(&state) {
            eprintln!("{state:?}");
            last = Some(state);
        }
    }
}
