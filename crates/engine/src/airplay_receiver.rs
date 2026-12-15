use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use airplay::{AudioFormat, Flush, FramePosition, Presentation, Speaker, SpeakerEvent};
use spaghetti_common::ipc_protocol::{AirPlaySender, FlowStatus};

use crate::codec::{DECODED_RATE, Decoder};
use crate::delivery::DeliverySpan;
use crate::flow::{FlowMeter, Link};
use crate::host_time;
use crate::ring::{CHANNELS, Captured, Ring};
use crate::sinks::{MAX_SINKS, SourceTiming};

const MAX_BYTES: usize = 48 * 1024 * 1024;
const MAX_PACKETS: usize = 32768;
const RECHECK_CLOCK: Duration = Duration::from_millis(10);

pub struct AirPlaySource {
    pub label: String,
    _speaker: Speaker,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl AirPlaySource {
    pub fn open(name: &str, lead_ms: u32) -> Result<Self, String> {
        let shared = Shared::new(lead_ms);
        let speaker = Speaker::advertise(name, shared.callback())?;
        Self::start(name, shared, speaker)
    }

    #[cfg(test)]
    pub(crate) fn loopback(lead_ms: u32) -> (Self, airplay::Loopback) {
        let shared = Shared::new(lead_ms);
        let (speaker, sender) = airplay::Loopback::listen(shared.callback());
        (Self::start("Loopback", shared, speaker).unwrap(), sender)
    }

    fn start(name: &str, shared: Arc<Shared>, speaker: Speaker) -> Result<Self, String> {
        let worker = thread::Builder::new()
            .name("airplay-decode".into())
            .spawn({
                let shared = shared.clone();
                move || shared.run()
            })
            .map_err(|e| format!("start AirPlay decoder: {e}"))?;
        Ok(Self {
            label: name.into(),
            _speaker: speaker,
            shared,
            worker: Some(worker),
        })
    }

    pub fn timing(&self) -> SourceTiming {
        SourceTiming {
            sample_rate: f64::from(DECODED_RATE),
            delivery: self.shared.delivery.clone(),
        }
    }

    pub fn add_sink(&mut self, ring: Arc<Ring>) -> Result<usize, String> {
        let mut state = self.shared.state.lock().unwrap();
        let slot = state.sinks.iter().position(Option::is_none)
            .ok_or_else(|| format!("a source can feed at most {MAX_SINKS} routes"))?;
        state.sinks[slot] = Some(ring);
        Ok(slot)
    }

    pub fn remove_sink(&mut self, slot: usize) {
        self.shared.state.lock().unwrap().sinks[slot] = None;
    }

    pub fn set_lead(&self, lead_ms: u32) {
        let mut state = self.shared.state.lock().unwrap();
        let lead = Duration::from_millis(lead_ms.into());
        if state.lead != lead {
            state.lead = lead;
            state.discontinuity();
            self.shared.changed.notify_one();
        }
    }

    pub fn snapshot(&self) -> (FlowStatus, Option<AirPlaySender>, Option<String>) {
        let state = self.shared.state.lock().unwrap();
        let status = state.meter.status(match &state.peer {
            None => Link::Idle,
            Some(peer) => Link::Connected {
                peer: Some(peer.clone()),
                packets_lost: state.queue.dropped,
                packets_retransmitted: 0,
            },
        });
        (status, state.sender.clone(), state.failure.clone())
    }
}

impl Drop for AirPlaySource {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.changed.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Frame {
    position: FramePosition,
    data: Vec<u8>,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    bytes: usize,
    dropped: u64,
}

impl Queue {
    fn push(&mut self, position: FramePosition, data: Vec<u8>) {
        if self.frames.len() >= MAX_PACKETS || data.len() > MAX_BYTES - self.bytes {
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                tracing::warn!(dropped = self.dropped, "AirPlay encoded queue full");
            }
            return;
        }
        self.bytes += data.len();
        self.frames.push_back(Frame { position, data });
    }

    fn pop(&mut self) -> Frame {
        let frame = self.frames.pop_front().unwrap();
        self.bytes -= frame.data.len();
        frame
    }

    fn flush(&mut self, flush: Flush, buffered: bool) {
        self.frames.retain(|frame| {
            if flush.contains(frame.position, buffered) {
                self.bytes -= frame.data.len();
                false
            } else {
                true
            }
        });
    }
}

struct State {
    lead: Duration,
    peer: Option<String>,
    sender: Option<AirPlaySender>,
    meter: FlowMeter,
    stream: Option<Stream>,
    queue: Queue,
    sinks: [Option<Arc<Ring>>; MAX_SINKS],
    failure: Option<String>,
    stop: bool,
}

struct Stream {
    format: AudioFormat,
    buffered: bool,
    presentation: Presentation,
    paused: bool,
    decoder: Option<Decoder>,
    next_rtp: Option<u32>,
    decoded: u64,
    input: u64,
}

impl State {
    fn new(lead_ms: u32) -> Self {
        Self {
            lead: Duration::from_millis(lead_ms.into()),
            peer: None,
            sender: None,
            meter: FlowMeter::new(),
            stream: None,
            queue: Queue::default(),
            sinks: Default::default(),
            failure: None,
            stop: false,
        }
    }

    fn discontinuity(&self) {
        for ring in self.sinks.iter().flatten() {
            ring.discontinuity();
        }
    }

    fn reset(&mut self) {
        self.stream = None;
        self.queue = Queue::default();
        self.failure = None;
        self.meter.restart();
        self.discontinuity();
    }

    fn event(&mut self, event: SpeakerEvent) {
        match event {
            SpeakerEvent::SessionStarted(sender) => {
                self.reset();
                self.peer = Some(sender.address.to_string());
                self.sender = Some(AirPlaySender {
                    name: sender.name,
                    model: sender.model,
                    volume_db: -15.0,
                });
            }
            SpeakerEvent::SessionEnded => {
                self.reset();
                self.peer = None;
                self.sender = None;
            }
            SpeakerEvent::StreamEnded => self.reset(),
            SpeakerEvent::Format { format, presentation, buffered } => {
                self.reset();
                self.stream = Some(Stream {
                    format,
                    buffered,
                    presentation,
                    paused: false,
                    decoder: None,
                    next_rtp: None,
                    decoded: 0,
                    input: 0,
                });
            }
            SpeakerEvent::Frame { position, data } => {
                if self.stream.is_some() {
                    self.queue.push(position, data);
                }
            }
            SpeakerEvent::Flush(flush) => {
                if let Some(stream) = &self.stream {
                    self.queue.flush(flush, stream.buffered);
                    if flush.from.is_none() {
                        self.discontinuity();
                    }
                }
            }
            SpeakerEvent::Rate(rate) => {
                if let Some(stream) = &mut self.stream {
                    stream.paused = rate == 0.0;
                    if stream.paused {
                        self.meter.restart();
                        self.discontinuity();
                    }
                }
            }
            SpeakerEvent::VolumeDb(db) => {
                if let Some(sender) = &mut self.sender {
                    sender.volume_db = db;
                }
            }
        }
    }

    fn release(&mut self, at: Instant, delivery: &DeliverySpan, pcm: &mut Vec<f32>) {
        let frame = self.queue.pop();
        let stream = self.stream.as_mut().unwrap();
        let format = stream.format;
        let rate = f64::from(format.sample_rate);
        let duration = Duration::from_secs_f64(f64::from(format.samples_per_frame) / rate);
        if at.elapsed() >= duration {
            return;
        }
        let rtp = frame.position.rtp_time;
        pcm.clear();
        let frames = match stream.decoder.as_mut().unwrap().decode(&frame.data, pcm) {
            Ok(frames) => frames,
            Err(error) => {
                tracing::debug!(%error, "discarded invalid AirPlay packet");
                stream.decoder = None;
                self.discontinuity();
                return;
            }
        };
        stream.next_rtp = Some(rtp.wrapping_add(format.samples_per_frame));
        // Codex: resampling 352 frames from 44.1 kHz yields a short first push and then
        // alternating lengths. Date the PCM by how much the converter has returned.
        let offset = stream.decoded as f64 / f64::from(DECODED_RATE) - stream.input as f64 / rate;
        stream.decoded += frames as u64;
        stream.input += u64::from(format.samples_per_frame);
        if frames == 0 {
            return;
        }
        let db = self.sender.as_ref().map_or(0.0, |sender| sender.volume_db);
        let gain = if db <= -144.0 {
            0.0
        } else {
            10.0f64.powf(db.min(0.0) / 20.0) as f32
        };
        let frequency = host_time::ticks_per_second();
        let (now, heard) = host_time::sample(at, frequency);
        let lead_ticks = ((self.lead.as_secs_f64() - offset) * frequency).round() as u64;
        let captured = heard.saturating_sub(lead_ticks);
        delivery.publish(frames as f64);
        for ring in self.sinks.iter().flatten() {
            ring.push_with(frames, now, Captured::Estimated(captured), |f, ch| {
                pcm[f * CHANNELS + ch] * gain
            });
        }
        self.meter.record(frame.data.len() as u64, now);
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    delivery: Arc<DeliverySpan>,
}

impl Shared {
    fn new(lead_ms: u32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::new(lead_ms)),
            changed: Condvar::new(),
            delivery: Arc::new(DeliverySpan::new(1024.0)),
        })
    }

    fn callback(self: &Arc<Self>) -> impl FnMut(SpeakerEvent) + Send + 'static {
        let shared = self.clone();
        move |event| {
            let mut state = shared.state.lock().unwrap();
            let wake = !matches!(event, SpeakerEvent::Frame { .. }) || state.queue.frames.is_empty();
            state.event(event);
            if wake {
                shared.changed.notify_one();
            }
        }
    }

    fn prepare(&self, format: AudioFormat) {
        let decoder = Decoder::airplay(format);
        let mut state = self.state.lock().unwrap();
        let Some(stream) = state.stream.as_mut().filter(|s| s.format == format) else {
            return;
        };
        match decoder {
            Ok(decoder) => {
                stream.decoder = Some(decoder);
                stream.input = 0;
                stream.decoded = 0;
                stream.next_rtp = None;
                state.discontinuity();
            }
            Err(error) => {
                tracing::warn!(%error, "refused AirPlay stream");
                state.reset();
                state.failure = Some(error);
            }
        }
    }

    fn run(&self) {
        let mut pcm = Vec::new();
        loop {
            let mut state = self.state.lock().unwrap();
            if state.stop {
                return;
            }
            let next = state.queue.frames.front().map(|f| f.position.rtp_time);
            if let Some(stream) = &state.stream {
                let gap = stream.next_rtp.zip(next).is_some_and(|(a, b)| a != b);
                if stream.decoder.is_none() || gap {
                    let format = stream.format;
                    drop(state);
                    self.prepare(format);
                    continue;
                }
            }
            let Some((stream, rtp)) = state.stream.as_ref().filter(|s| !s.paused).zip(next) else {
                drop(self.changed.wait(state).unwrap());
                continue;
            };
            let mut wait = RECHECK_CLOCK;
            if let Some(at) = stream.presentation.at(rtp) {
                let ahead = at.saturating_duration_since(Instant::now());
                if ahead <= state.lead {
                    state.release(at, &self.delivery, &mut pcm);
                    continue;
                }
                wait = wait.min(ahead - state.lead);
            }
            drop(self.changed.wait_timeout(state, wait).unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::tests::{measure, tone};
    use crate::codec::{Codec, Encoder};

    fn position(sequence: u32) -> FramePosition {
        FramePosition { sequence, rtp_time: sequence.wrapping_mul(352) }
    }

    #[test]
    fn bounded_encoded_audio_flushes_across_sequence_wrap() {
        let mut queue = Queue::default();
        for seq in [0x7ffffe, 0x7fffff, 0, 1, 2] {
            queue.push(position(seq), vec![0; 9]);
        }
        queue.flush(Flush { from: Some(position(0x7fffff)), until: Some(position(1)) }, true);
        assert_eq!(queue.bytes, 27);
        assert_eq!(queue.pop().position.sequence, 0x7ffffe);
        queue.flush(Flush { from: None, until: Some(position(2)) }, true);
        assert_eq!(queue.pop().position.sequence, 2);
        assert_eq!(queue.bytes, 0);
        for n in 0..=MAX_PACKETS {
            queue.push(position(n as u32), vec![1]);
        }
        assert_eq!(queue.frames.len(), MAX_PACKETS);
        assert_eq!(queue.dropped, 1);
        queue.flush(Flush { from: None, until: None }, true);
        assert!(queue.frames.is_empty());
        queue.bytes = MAX_BYTES;
        queue.push(position(1), vec![0]);
        assert_eq!(queue.dropped, 2);
    }

    #[test]
    fn aac_lc_decodes_at_both_advertised_rates() {
        for rate in [44100, 48000] {
            let format = AudioFormat::aac_lc(rate);
            let mut decoder = Decoder::airplay(format).unwrap();
            let mut encoder = Encoder::new(Codec::Aac, rate).unwrap();
            let mut pcm = Vec::new();
            for chunk in tone(rate.into(), 1000.0, 0.5, 48 * 1024).chunks(2048) {
                encoder.encode(chunk, |unit| {
                    decoder.decode(unit, &mut pcm).unwrap();
                }).unwrap();
            }
            assert!(pcm.len() > 80000);
            let (hz, rms) = measure(&pcm[40000..], 2, DECODED_RATE.into());
            assert!((hz - 1000.0).abs() < 5.0, "{hz} Hz");
            assert!((rms - 0.354).abs() < 0.03, "RMS {rms}");
        }
    }

    fn wait(mut ready: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(12);
        while !ready() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn pause_flush_mute_and_takeover_keep_the_same_source() {
        let (mut source, sender) = AirPlaySource::loopback(250);
        let ring = Arc::new(Ring::new(f64::from(DECODED_RATE)));
        source.add_sink(ring.clone()).unwrap();
        let fill = |r: airplay::Render<'_>| {
            for plane in r.channels {
                plane.fill(0.5);
            }
        };
        let first = sender.send(fill);
        first.set_volume(0.0);
        let state = || source.shared.state.lock().unwrap();
        wait(|| state().queue.frames.len() > 40);
        let peer = source.snapshot().0.peer.unwrap();
        let mut emit = source.shared.callback();
        emit(SpeakerEvent::Rate(0.0));
        let until = state().queue.frames[20].position;
        emit(SpeakerEvent::Flush(Flush { from: None, until: Some(until) }));
        assert_eq!(state().queue.frames.front().unwrap().position, until);
        source.set_lead(2500);
        thread::sleep(Duration::from_millis(80));
        assert!(ring.take_discontinuity().is_none());
        assert_eq!(source.snapshot().1.unwrap().volume_db, -144.0);
        emit(SpeakerEvent::Rate(1.0));
        wait(|| ring.take_discontinuity().is_some());
        let mut audio = [1.0; 512];
        assert_eq!(ring.pop_into(&mut audio), 256);
        assert!(audio.iter().all(|&s| s == 0.0));
        let second = sender.send(fill);
        second.set_volume(1.0);
        wait(|| source.snapshot().0.peer.is_some_and(|p| p != peer));
        wait(|| source.snapshot().1.is_some_and(|s| s.volume_db == 0.0));
        wait(|| ring.take_discontinuity().is_some());
        wait(|| ring.available() >= 2048);
        ring.discard(1024);
        assert_eq!(ring.pop_into(&mut audio), 256);
        assert!(audio.iter().all(|&s| (s - 0.5).abs() < 0.01));
        first.stop().wait();
        second.stop().wait();
        wait(|| source.snapshot().1.is_none());
    }
}
