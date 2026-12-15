# Spaghetti

Audio routing tool for macOS and Windows. Routes a source (a tapped app, or a stream received over SRT or WebRTC) to destinations (any output device, an AirPlay receiver, an SRT peer, or a WebRTC peer). Ships as a daemon and a CLI, and on macOS a virtual Core Audio driver.

## Crates

- **`crates/audio-server-plugin/`** — user-space Core Audio HAL plugin as a library: virtual loopback devices, each with a volume and mute that either scale its audio or are only reported (`Volume`). A device can instead have its input play what another of the plugin's devices plays (`input_from`), the two lined up by host time, and can be hidden from device lists while programs still open it by UID. A driver bundle describes itself with a `Plugin` (manufacturer, built-in devices, config files to watch, activity device, log path) and calls `create` from the factory function its Info.plist names, so any program can ship its own driver.
- **`crates/asp-driver/`** — Spaghetti's driver bundle on that library. Publishes `SpaghettiDevice_UID` always and the devices in the daemon's config file. Info.plist configures the bundle.
- **`crates/engine/`** (`spaghetti-engine`) — the audio engine as a library: the routing graph (`Router`), app and device listing, the virtual device registry (`DeviceManager`) and the driver's activity reader. A program can embed it instead of talking to the daemon, and bring its own audio I/O as program inputs and outputs. It builds for macOS, Windows and iOS. Each platform's audio hardware sits behind `src/platform/`: Core Audio on macOS, WASAPI on Windows (`platform/wasapi/`), and on iOS nothing, so taps, input devices, device buses and device outputs are refused there. On Windows a tap captures one process and those under it through process loopback; the capture follows the app's session volume and mute, so a tap that mutes its app is refused. There are no device buses, so a tap reaches a device through a ring, and no virtual devices. Codecs sit behind `src/codec/`: AudioToolbox on Apple platforms, libopus and Media Foundation on Windows. An AirPlay source advertises a speaker, decodes AAC-LC and ALAC to 48 kHz stereo and applies the sender's volume. `Router::list_sources` reports the connected sender's name, model and volume in dB.
- **`crates/airplay/`** (`airplay`) — AirPlay sender and receiver as a library with no dependency on the other crates. `Browser` finds receivers through the system's DNS-SD: mDNSResponder on macOS, and on Windows `DnsServiceBrowse`, restarted every 15 s since a running browse reports goodbyes but not services announced after it started, with each record dropped once its TTL lapses; `Stream` plays to one over AirPlay 2 (transient pairing, an encrypted session, sealed audio) when the receiver pairs transiently, otherwise over AirPlay 1 (RAOP), and asks its renderer for each packet `LATENCY`, 2 s, before the packet plays. AirPlay 2 to a receiver whose `_airplay._tcp` features include buffered audio and PTP (bits 40 and 41) is buffered audio over TCP timed by PTP; to any other receiver, or when the receiver refuses buffered audio or PTP does not settle within 8 s of the session SETUP, it is realtime audio over UDP timed by NTP. `Stream::set_volume` sets the receiver's own volume over the session's RTSP connection (SET_PARAMETER, 0 to 1 mapped linearly onto -30 to 0 dB, -144 for muted) once the stream starts and on each change; `Stream::receiver_volume` gives the volume as last set, and reads it back with GET_PARAMETER every 2 s after the last volume request while the receiver answers, which corrects a change the receiver refused. A volume request refused or unanswered never ends a stream. `Router::set_receiver_volume` sets it for an AirPlay route. `Speaker` advertises an audio-only AirPlay 2 receiver, pairs transiently and answers FairPlay setup with fixed replies. It receives buffered audio over TCP and realtime audio over UDP, follows the sender's PTP clock including its correction fields, and delivers decrypted, undecoded frames with a mapping from RTP timestamps to presentation times.
- **`crates/daemon/`** (`spaghettid`) — long-running process. Owns an engine, source and route lifecycles, and an IPC control socket (a named pipe on Windows). Managed as a macOS LaunchAgent (`com.spaghetti.daemon`); on Windows it runs in a terminal, and virtual devices and driver activity are refused.
- **`crates/cli/`** (`spaghetti`) — user-facing CLI. `spaghetti tap <app>`, `spaghetti receive srt://...`, `spaghetti receive airplay://NAME [--lead MS]`, `spaghetti airplay-lead <source_id> <ms>`, `spaghetti sources`, `spaghetti route <source_id> <device_uid|airplay://...|srt://...>`, `spaghetti airplay`, `spaghetti calibrate <destination> --reference <destination>`, `spaghetti daemon install/restart/logs` (macOS only), etc. `calibrate` and `system-devices` run an engine in the CLI process and need no daemon; `calibrate` asks a running daemon whether it plays to an AirPlay receiver being calibrated, and refuses when it does or does not answer properly within 2 s. WebRTC peers come only from a signaling controller over IPC, such as `connect-adapter-spaghetti`; the CLI lists them but cannot create them.
- **`crates/common/`** — IPC protocol definitions (`ipc_protocol.rs`) and shared types.

## Boundaries

Spaghetti stands on its own. Add a capability only when it is general: useful to anyone using the driver, daemon, CLI or engine, and designed the way it would be without any particular consumer. Behavior that serves one program built on spaghetti belongs in that program. Do not shape APIs, defaults, the IPC protocol or data formats around one consumer, and do not reference closed-source consumers anywhere in this repository.

## Build + install

Daemon is installed system-wide. Standard loop after editing `crates/engine/` or `crates/daemon/`:

```bash
sudo chown -R $USER target/release
cargo build --release --workspace
codesign --sign - --force target/release/spaghettid
sudo cp target/release/spaghettid /usr/local/bin/spaghettid
spaghetti daemon restart
```

Daemon logs: `~/Library/Logs/spaghetti/spaghettid.log`. Follow with `spaghetti daemon logs --follow` or `tail -f`.

Windows code is checked on a Windows machine reached over SSH (PowerShell shell; Rust's MSVC toolchain, Visual Studio Build Tools, CMake and NASM installed): `just check-windows <ssh-host>` copies the checkout there and runs clippy and the tests.

## Architecture: source → route pipeline

The routing path is the trickiest part. A tap routed to a device without a delay goes through that device's bus:

```
target apps
  → one process tap per route, a slot of the device's `DeviceBus`
  → one private aggregate device per destination device: the device as main sub-device
    (clock and output) plus every slot tap, drift-compensated by the HAL
  → one IOProc per bus reads each slot's tap and adds it, ramped to the route's volume,
    into the device's output buffer in the same cycle: no ring, resampler or jitter buffer
  → destination device
```

Changing an aggregate's tap list while it runs drops 20–35 ms of audio for every tap in it, but pointing a tap at other processes does not, so a bus keeps a fixed set of slot taps, points free ones at no process, and doubles them in one rebuild when full. Core Audio fixes the device a tap listens to when it creates the tap and ignores later changes, so a route of a `TapAll` limited to one device gets a slot created for that device, added in a rebuild of its own when none is free. Every tap costs `coreaudiod` CPU each cycle, empty or not. A started aggregate waits for a tapped app to play before it runs but keeps running after the apps stop, so the bus watcher restarts it once no slot's process has played for 3 s.

Every other route goes through a ring. Flow for a tap routed to SRT, WebRTC or a device on a delay:

```
target app
  → Core Audio process tap (AudioHardwareCreateProcessTap), opened while a ring route needs it
  → private aggregate device (wraps the tap + the default output as main sub-device for clocking)
  → one IOProc per tap (AudioDeviceCreateIOProcID) delivers AudioBufferList directly
  → per route sink (lock-free `RtSlots` the IOProc iterates) → SPSC ring of tap-rate frames
  → the route's output, as below
```

A network source routed to a device plays through an AUHAL:

```
SRT source: srt-tokio receive → TsDemuxer → ADTS → AudioToolbox AAC decode at 48 kHz
  → per route ring → per route output AUHAL render callback: rubato async resampler
    (source rate → dest rate) pulls exactly the input it needs; the AUHAL runs at the
    device-native format. A jitter buffer holds output silent until the ring reaches its
    target fill, and a PI controller on the fill trims the ratio by up to 0.5% so the
    source's clock and the destination's clock (mach time for virtual devices) stay matched

SRT destination: the route's ring → encoder thread (every 5 ms, 1024-frame chunks)
  → AudioToolbox AAC-LC 256 kb/s → ADTS → TsMuxer → 1316-byte messages → srt-tokio send

WebRTC source: str0m MediaData (40 ms reorder timeout) → decoder thread: one AudioToolbox
  Opus decode per packet, an empty-packet concealment per missing 20 ms of RTP time
  → 48 kHz stereo into the same per route rings, dated by the sender's clock once known

WebRTC destination: the route's ring → encoder thread (every 5 ms, 960-frame chunks)
  → AudioToolbox Opus 48 kHz stereo, 20 ms packets, RTP time +960 each, wallclock = capture time
  → one str0m Writer::write per packet, dropped until connected

An AirPlay source takes this path
  airplay::Speaker → bounded queue of encoded packets → decode at presentation time
  minus the lead (250 ms by default in the CLI) → per route rings dated at that instant.
  Set a route's delay to the same lead to play at the sender's presentation time.
  Router::set_airplay_lead changes the lead while the session stays connected.

AirPlay destination: the route's ring → Playout on a schedule at 44.1 kHz, rendered on the
  stream's pacing thread for each 352-frame packet LATENCY (2 s) before its play time
  → uncompressed ALAC, then one of:
  buffered AirPlay 2: sealed with ChaCha20-Poly1305 in length-prefixed packets (23-bit
    sequence, the format's code as SSRC) on the stream's TCP data connection, through an
    outbox of whole packets that ends the stream when one is still unsent at its play time.
    One SETRATEANCHORTIME, accepted before the first render, maps the first RTP time to its
    play time on the receiver's PTP timeline; each packet's play time is that timeline read
    in host time through the stream's PTP peer, so the route follows the receiver's clock
    rate. A grandmaster change, a phase step or lost timing ends the stream
  realtime AirPlay 2 and AirPlay 1: RTP over UDP, sealed over AirPlay 2. Sync packets map
    RTP time to the stream's NTP clock, the host's monotonic clock, so each packet plays at
    the time its render was given; timing replies run on their own thread; lost packets are
    resent from a backlog
  Removing the route fades it, then `finish` lets the receiver play out what it holds
  before TEARDOWN

PTP clock: one per process (`Ptp::shared`) on UDP 319 and 320, shared by speakers and buffered outputs.
  Each peer is reached from the RTSP connection's local address. The
  clock announces as a Mac does (priority1 250), follows a receiver that announces better
  (sending a Delay_Req after each Sync), and leads one that has not done so 2 s after the
  peer is added. For a received stream the clock applies the sender's PTP corrections.
  For an outgoing stream it ignores them. Sender and receiver exchange PTP directly, with no
  transparent clock between them to add residence time, and with the fields applied an
  HK Citation's exchanges gave negative round trips (its first exchange's Follow_Up and
  Delay_Resp carried 40-50 ms; aPTP, its PTP stack, writes its own delays there). A followed timeline settles once its statistical offset
  uncertainty is within 5 ms, using a +/-100 ppm rate prior until a fitted rate is better,
  holds over a silent master for 15 s, and is then lost

Program input: a program embedding the engine registers it by name (`Router::add_program_input`)
  and keeps its real-time end in its own capture callback → `ProgramInput::push`, dated by
  capture time → every route's ring, as a tap's IOProc pushes

Program output: registered by name with its rate and least latency (`Router::add_program_output`)
  → the program's playback callback calls `ProgramOutput::render` with when its first frame is
  heard → each route's `Playout` and `Fader` through `RtSlots`, summed and clamped. Routes join
  and leave while the callback runs; a route on a delay schedules against the heard time

WebRTC clock: the offerer adds an unordered, unretransmitted "clock" data channel. The
  receiving end probes every 100 ms, then every second after ten round trips; the sending end
  replies with its host clock and the RTP and capture time of its latest packet. `SenderClock`
  filters the round trips into the sender's offset and drift, and dates each decoded frame
  as captured on this host's clock, net of Opus's 312-frame pre-skip
```

A device or program route reports its `Playback` in `Router::list_routes`: `Playing` when its output's latest render played the route's source, at any volume, `Silent` while it waits for audio or for its schedule or after a refused render, and `Stopped` once the output has not rendered for `IDLE` plus 4096 frames at its rate. A delayed route is refused when its delay less its output's latency cannot be held in its ring beside the resampler's input (`Playout::max_held_seconds`). A route's source and output each run between 8 and 768 kHz, the rates a program input or output may run at; others are refused. Each played output's ring is sized by its playout, from the source's and the output's rates, so a route holds at least the delay a 48 kHz source's does at the same output rate.

Calibration (`Router::calibrate`) measures how much later one scheduled destination sounds than another where one recording hears both. `calibrate` checks only what needs no hardware (each leg on a delay, a receiver or program output free), reserves an AirPlay receiver or program output against new routes (`Reservations`, consulted by `resolve`), and hands a `Job` to a worker thread; it looks up, builds and opens nothing itself. The worker finds the devices and checks both legs' schedules as `create_route` would for the emitter's timing before it opens anything, then opens each leg through the same `Output::open` routes use, fed by its own `Emitter` (dated silence plus probe trains of five 200 ms chirps between 500 Hz and 6 kHz at -20 dBFS: the reference's sweeping up, at 0, 0.5, 1.5, 2.75 and 3.5 s, the output's the same reversed, sweeping down, at the mirrored 0, 0.75, 2.0, 3.0 and 3.5 s: within each layout the differences between probe starts all lie at least 0.25 s apart, so echoes of different probes line up as a false, earlier train only at delays differing by 0.25 s or more, an extra path of 86 m), and records through its own input capture or a leased sink on a program input, at 16 kHz or more. Trains alternate reference and output, a reference first, each once its leg has played for a second, each searched 0.5 s before to 2 s after it and measured once the recording passes its end. The detector matches each train with its own leg's probe and layout only, so neither leg's sound leaking into the other's recording is measured as it: each filter answers the other leg's probe 32.6 dB under its own, smeared over a third of a second, and a train of one leg at any lag lines up with the other's layout on at most two probes. Alignments of the layout, each giving every probe its strongest peak near its place, are candidates where no alignment beside them ranks better by the probes heard, then by their loudness in decibels summed, so one loud sound cannot outweigh a whole train. A candidate with four probes heard (each probe's median level) is significant within 15 dB of the loudest such, and a group, one path of the train, when its probes agree with the layout within 1 ms, each taken where its own cluster of peaks starts (its earliest within 15 dB of its strongest, at most 4 ms before it, from the train's earliest path on). A train is measured only when every significant candidate is a group or a group's own later paths: no louder than a significant group and arriving, probe by probe, from its arrival to 100 ms after it, as a speaker's reflections do (a soundbar's reflection clusters came 17.6 to 75.4 ms after its direct path live, one wandering 3.3 ms from probe to probe). Otherwise the loudest that is not fails it by its own arrivals, as `Moved` or `Disagree`, so neither a quieter train, such as the reference leaking into the output's recording, nor a later echo stands in for a louder sound left unexplained. The train arrives with the earliest significant group; no group under the significant ones removes or excludes anything. With no candidate heard, the best-ranked is measured, to say why it fails. A probe is heard when it stands 20 dB over the background (the median envelope, floored at what a probe at -120 dBFS makes, so a recording silent to the last bit, as a virtual device's loopback is, gives numerical residue nothing to stand out against). A probe's arrival is its earliest peak heard within 15 dB of the arriving group's, up to 0.35 s before it, that no later, stronger peak's sidelobes explain (within 6 dB of their upper envelope) and that is not where a significant group has another of its probes, so a direct path under a later echo is found and pre-ringing is not, unless the train takes it as its path below. Which path that is, the train decides: a probe arrives no more than 1 ms ahead of the train's earliest path, the earliest peak within 15 dB of its probe's strongest that four probes hear within 15 dB of theirs within 0.5 ms of it, and a group's probes take their cluster's start the same way. So a path near the 15 dB bound is the arrival on every probe or on none: a soundbar's pre-sound, 2.3 to 2.5 ms ahead of its arrival and 17 to 22 dB under its strongest, came within 15 dB on some probes of a train only, and per-probe arrivals refused those trains as `Disagree` 2.3 to 2.6 ms. The train is measured where four probes' arrivals agree with the layout within 1 ms, unless an earlier path makes it ambiguous: peaks heard on four probes at one place within 1 ms, no more than 27 dB under their probes' strongest and more than 3.3 ms ahead of the train's earliest agreeing arrival, or an earlier group 15 to 27 dB under the loudest candidate more than 3.3 ms ahead, however far. The train decides it, not each probe, so a direct path whose level straddles a threshold from probe to probe cannot leave a later path measured (a soundbar's did live, 18 to 20.5 dB under its strongest on some probes, past 21 on others, 3.7 to 4.1 ms ahead, and was measured 4.5 ms late); a soundbar's own pre-sound, 15.6 to 24 dB under up to 2.9 ms ahead of its arrival in 102 recordings, stays inside the 3.3 ms, and becomes the train's path, 2.3 to 2.5 ms early, when four probes hear it within 15 dB. Otherwise it fails as one of four kinds: fewer than four probes heard (`NotFound`, with the counts), an earlier path (`Ambiguous`, with the counts), four or more measurable arrivals within 1 ms of a line through their probes' times whose slope stands 10 standard errors from zero against their scatter about it, the destination's timing having moved during the train (`Moved`), or otherwise scattered (`Disagree`). The offset is the output's residual less the reference's, interpolated to when the output played, so a recording's bias that drifts linearly cancels. The calibration waits for the output to settle, since some receivers settle slowly after a session starts: it ends once its latest two output trains and the three reference trains around them are steady, none drifting within its train more than 0.02 ms a second by over three standard errors of its drift, the error from its arrivals' scatter about its line (the outputs against the references around them, the references against one another), since a speaker whose arrival alternates between two peaks 0.3 ms apart from probe to probe tilts each train's line without moving, and the two outputs' lateness against the reference, about 12.4 s apart, agrees within 0.25 ms. Those are acceptance gates chosen from one receiver's settling curve, not accuracy bounds: only an output settling exponentially with a time constant of at most about a minute, as that receiver did, is left at most about 1.2 and 1.3 ms from where it settles; a slower one passes further off (10 ms settling with a time constant of 600 s passes both about 9.7 ms from where it ends). Live against a soundbar, eight calibrations in a row settled without a false rejection: seven in five trains, one in seven while its output still moved about 0.4 ms a train. A train whose timing moved while it played counts as not yet settled, and so does an output train not heard or refused, as a receiver that plays nothing for a train while its stream runs cleanly leaves; a reference train not heard or refused ends the calibration, since every output train is placed against the reference trains around it and a reference not heard is the setup's fault, which more trains do not mend. When the trains run out, it reports `Unsettled` from the latest window of five trains all heard, and with no such window, the output's latest refusal. After five output trains without that, it fails `Unsettled`, naming the leg that kept moving and what showed it (`Movement`): its probes moving against their schedules within a train, the output drifting against the reference trains around it, the reference trains' drifts apart, or the output moving against the reference between its trains. A calibration whose output settles at once takes five trains, about 32 s with short delays; one that never does stops after eleven, about 69 s. Clipped or non-finite samples, frames missing or repeated (sample positions for inputs, push dates within a quarter frame of their fitted line for program inputs), undated pushes and any glitch of a leg's output during its train fail it, and so does a recording that has not dated past a train 2 s after the train's search ends, or that holds more than 2 s beyond what it captured since the first audio a train needs; it forgets audio no train needs. Program endpoints hold their slots as `Leases`, so removing one withdraws a calibration's slots at once, without waiting for a callback under way (what it may still hold is freed by a later call), and the worker reports `EndpointRemoved`; dropping the router does the same. The worker releases everything, AirPlay streams stopped at once rather than played out and their session threads ended, before it reports `Done`, and reports `Cancelled` or `EndpointRemoved` instead of a result when either happened by then.

Routes start and stop without clicks. Every volume change ramps over `RAMP`, 50 ms, across as many buffers as that takes, since a ramp shorter than a bass wave clicks however small the buffer; a playout ramps up from silence over the same 50 ms whenever it primes, from its first real frame. Destroying a route playing on a device drops its volume, waits out the ramp and three more cycles of the render callback or bus IOProc (counted by `Cycles`) so the device plays it out, then tears it down, its tap muting the app meanwhile; `Router::fade_volume` sets a volume and waits the same way. A bus slot starts at the route's volume, so a tap taking over from an app playing on its own does so seamlessly; a caller wanting a fade-in creates the route at 0 and raises it. While the tapped processes play, a new bus slot or tap capture returns only once its IOProc has run, so a tap replacing another never leaves the app unmuted. Opening a process tap can glitch what the app's other taps hear for about 10 ms, so a caller replacing a playing route with one that opens a tap fades the old one out first.

Ring pushes carry the host time their first frame was captured, when the source knows it: measured, as a tap's IOProc input time, an input device's time stamp less its input latency, or a program input's capture time, or estimated, as a WebRTC source's date from its sender's clock. A ring's frames come in runs. The first push starts one, and a push the ring has no room for, a measured push dated more than 1 ms off where the previous one ended, a counted push (an input device's, carrying the device's sample time) that does not start at the very frame where the previous one ended, or a `discontinuity` the producer marks (a WebRTC or SRT source after a gap it does not conceal, a program input on request) starts a new run. Each push keeps a record of its own (its first frame's position, capture time, arrival and, when counted, the device's sample time) in a bounded queue beside the frames, so every frame is dated by the push it came in; a push with no free record is refused like one with no room. The producer publishes each push, its record and its run together once its frames are written, behind a sequence count, all counts in 64 bits. A consumer reads only a run it took (`Ring::take_discontinuity`, which the first push already requires): taking drops what is left of the earlier runs and returns when the new run's first frame was captured, and `Ring::run_ended` tells a consumer that a newer run waits. A playout primes again on the new run: one without a delay at once, one on a delay once it has played, or found too late, what the run it took holds, each frame at its own time, fading that run's last 50 ms, so a capture that stalls or restarts under a playing route costs only the audio it lost; the WebRTC and SRT senders advance RTP time or PTS by the gap (`StreamClock`), so the receiver conceals it rather than splicing the runs. A device route with a delay plays on a schedule rather than on its fill: unprimed, `Playout` drops frames it cannot play, undated (`Ring::discard_undated`) or already too late, and starts the earliest mid-render behind silence; primed, the PI controller trims the ratio against how far the tail frame runs from sounding `delay` after its capture, counting the device's own and its stream's latency, plus the route's `latency_offset_ms`, a calibration for an output that sounds later (positive) or earlier (negative) than it reports. Routes with one delay play their source in step, within a frame or two on one host and within the clock estimate across hosts. SRT sources do not date their frames.

A source reports its `SourceTiming`: its rate, and its `DeliverySpan`, how far behind their capture its frames may land. A tap publishes its IOProc buffer; SRT and WebRTC sources measure the span from each push's media time and arrival, growing it at once past a stall it fell short of and shedding it slowly once delivery calms. `Playout` holds the live span on top of what the resampler needs, and re-primes once when the span grows under a playing route rather than resample audibly up to it.

Key files:
- `crates/engine/src/router.rs` — `Router`, the routing graph: sources, routes, the device buses, and attaching a route either to a bus or through a ring to its source and its output.
- `crates/engine/src/bus.rs` — `DeviceBus`: the slot taps and aggregate device that mix taps into one device, `bus_ioproc`, and the watcher that lets an idle bus wait for an app to play.
- `crates/engine/src/tap.rs` — `TapSource`: a process tap, its private aggregate device and the capture IOProc (`capture_ioproc`) that pushes into every attached route's ring, opened only while a ring route needs them. FFI wrappers around the ObjC bridge, and `list_audio_apps`.
- `crates/engine/src/device_output.rs` — `DeviceOutput`: a route's output AUHAL and `route_render_callback`.
- `crates/engine/src/playout.rs` — `Playout`, a route's output side: the resampler, jitter buffer and clock-drift controller between the ring and the render callback, or on a `Schedule`, the same controller holding each frame to its capture time plus the delay.
- `crates/engine/src/clock.rs` — `ClockFilter`, a two-state Kalman filter over a remote clock's offset and drift after Sendspin's time filter, the clock channel's `ClockMessage`s, and `SenderClock`, which dates a WebRTC source's frames.
- `crates/engine/src/mixer.rs` — `Fader`, a route's volume ramped over `RAMP`, and `Cycles`, which an output ticks each cycle so the control side can wait for a change to be played.
- `crates/engine/src/ring.rs` — the SPSC ring of interleaved stereo frames, its runs, and a record of each push it holds, which `pop_push` reads with the frames.
- `crates/engine/src/route_output.rs` — `Output`, what plays a ring route, opened from a `Target` the router resolved, and the evidence a calibration reads from it.
- `crates/engine/src/calibration/` — `Calibrating` and the public types (`mod.rs`), the worker's `Job` (`job.rs`), the probe and train (`probe.rs`), `Emitter`, `Recorder` with its checks, the matched-filter `Detector` (`detect.rs`), and the simulated-room and lifecycle tests (`tests.rs`). `scripts/calibration-check.sh` (`just calibration-check`) checks it silently on a virtual device and a private shairport-sync receiver, played onto the device at the times it plans by `examples/shairport_to_device.rs`. The receiver covers AirPlay 1 only: shairport-sync takes no AirPlay 2 stream timed by NTP, as spaghetti's are, so the AirPlay 2 path is checked by the fake receiver's tests and on real receivers.
- `crates/engine/src/leases.rs` + `reservations.rs` — program endpoints' slots held under IDs of their own, and the endpoints calibrations hold against routes.
- `crates/engine/src/watch.rs` + `bridge/watch.m` — Core Audio property listeners as blocks on a private serial queue that own their context, so no call outlives its data.
- `crates/engine/src/program_io.rs` — `ProgramInput`, `ProgramOutput` and `Frames`: the real-time ends of program I/O, and the router's `ProgramSource` and `ProgramRoute`.
- `crates/engine/src/spec.rs` — the engine's `SourceSpec`, `Destination`, `SourceInfo`, `RouteInfo` and `Playback`, and their conversions to and from the IPC types, which have no program variants.
- `crates/engine/src/host_time.rs` — `HostTime` and the mach clock every engine timestamp is in, which iOS also has.
- `crates/engine/src/input.rs` — `InputSource`: an input device's IOProc, opened while a consumer takes its frames, its dating rule (the time stamp less device and stream input latency, no safety offset), and the property listeners whose change ends the source as `Lost`. `scripts/input-loopback.sh` checks it silently on a virtual device.
- `crates/engine/src/no_hal.rs` — uninhabited stand-ins for the tap, input, bus and device-output modules on targets without the HAL.
- `crates/engine/src/stream_clock.rs` — `StreamClock`, how a sender's media time crosses a discontinuity in its ring.
- `crates/engine/src/delivery.rs` — `DeliverySpan`, the span a source shares with its routes, and `DeliveryMeter`, which measures it for network sources.
- `crates/engine/src/sinks.rs` + `rt_slots.rs` — `Sinks`, the rings a source feeds, held in `RtSlots`, the lock-free handoff that lets routes join and leave a running capture.
- `crates/engine/bridge/tap_bridge.m` + `.h` — ObjC bridge for `AudioHardwareCreateProcessTap`, retargeting taps, and aggregate device creation. Compiled by `build.rs`.
- `crates/engine/src/airplay_receiver.rs` and `airplay_sender.rs` cover `AirPlaySource`, which feeds the rings, and `AirPlayOutput`, a route's `airplay::Stream` and the renderer that plays the route's ring through `Playout` into each packet.
- `crates/airplay/src/stream.rs` — `Stream` and `Finishing`: the session thread (connecting with fallbacks from buffered to realtime AirPlay 2 and from AirPlay 2 to AirPlay 1, pacing, keep-alive, play-out and TEARDOWN) over a delivery: `stream/realtime.rs` (UDP audio, sync packets, resends, the timing responder) or `stream/buffered.rs` (the TCP outbox, play times through the PTP peer). `session.rs` holds what both protocols share, `raop.rs` the AirPlay 1 handshake, `airplay2.rs` the AirPlay 2 pairing and realtime handshake, `airplay2/buffered.rs` the buffered handshake (PTP session SETUP, RECORD, SETPEERS, stream SETUP 103, SETRATEANCHORTIME), `pairing.rs` + `srp.rs` + `tlv8.rs` + `hap.rs` transient pairing and the encrypted channel, `events.rs` the event connection, `rtsp.rs` the RTSP client, `packet.rs` the RTP, ALAC and control packet layouts, `clock.rs` the NTP clock and packet timeline. `ptp.rs` + `ptp/` — the PTP clock: `wire.rs` the PTPv2 messages, `servo.rs` the offset and rate estimate, `runtime.rs` each peer's election and exchanges, `datagram.rs` sends pinned to a peer's local address.
- `crates/airplay/src/fake.rs` + `fake/` — a fake receiver speaking both protocols, realtime and buffered AirPlay 2 with a PTP clock of its own, for the crate's session tests.
- `crates/airplay/src/browse.rs` + `dns_sd.rs` + `receiver.rs` — `Browser`, the dns_sd FFI that browses `_raop._tcp` and `_airplay._tcp`, and `Receiver`, `ReceiverId` and the rule for which protocol a stream speaks to each receiver (`Receiver::protocol`). `turns.rs` makes streams to one receiver take turns.
- `crates/engine/src/srt.rs` — `SrtLink`, one SRT connection that reconnects when it drops, with its `FlowStatus`.
- `crates/engine/src/srt_receiver.rs` + `srt_sender.rs` — `SrtSource` (decode thread) and `SrtOutput` (encode thread).
- `crates/engine/src/webrtc.rs` — `PeerLink`, one str0m peer connection run by a tokio task on UDP sockets of its own, one per IPv4 interface that is up and each a host candidate, the default route's first (another interface's when there is none): STUN and TURN allocation on that first socket before the SDP (one 2 s bound), the offer or answer exchanged whole through `SetRemoteDescription` and `local_description`, transmits from a relayed address sent through TURN, its status (including whether recent datagrams came through a relay), and close on drop.
- `crates/engine/src/turn.rs` — `Relays`, a link's TURN allocations without I/O of their own: Allocate with the long-term credential (401 challenge, 438 stale nonce), Refresh at half the granted lifetime, CreatePermission for the remote's candidates, Send and Data indications, and release on close.
- `crates/engine/src/webrtc_receiver.rs` + `webrtc_sender.rs` — `WebRtcSource` (decode thread, gap concealment) and `WebRtcOutput` (encode thread).
- `crates/engine/src/stun.rs` — STUN messages: building and parsing them, XOR addresses, and long-term MESSAGE-INTEGRITY.
- `crates/engine/src/codec/` provides `Encoder` and `Decoder` for AAC-LC and Opus, and `Decoder` for ALAC. Every stream decodes to 48 kHz.
- `crates/engine/src/adts.rs` + `ts.rs` — ADTS framing of AAC access units, and a single-stream MPEG-TS muxer and demuxer.
- `crates/engine/src/flow.rs` — `FlowMeter`, which every source and output uses to report idle, connecting, connected, flowing or stalled.

## Core Audio gotchas (learned the hard way)

**Don't use AUHAL for tap capture.** AUHAL input units on a tap aggregate device return `-10863 kAudioUnitErr_CannotDoInCurrentContext` when you try to `AudioUnitRender`. Use `AudioDeviceCreateIOProcID` directly.

**Private tap aggregates need a main sub-device.** Without `kAudioAggregateDeviceMainSubDeviceKey` pointing at a real output device (currently we use the system default output), the aggregate has no clock source and the IOProc never fires. See `tap_bridge.m` `spaghetti_create_aggregate_for_tap`.

**`coreaudio_sys::AudioBufferList` is a flexible-array-member trap.** It's declared `mBuffers: [AudioBuffer; 1]`. Writing to `mBuffers.as_mut_ptr().add(i)` for `i ≥ 1` is out-of-provenance in Rust → UB → Core Audio's validator rejects the ABL with `-50 paramErr`. When building a multi-buffer ABL on the stack, use a `#[repr(C)]` wrapper struct with a correctly-sized array. When reading/writing a multi-buffer ABL handed in from C, compute byte offsets via `mem::offset_of!(AudioBufferList, mBuffers)` instead of going through the `[AudioBuffer; 1]` field.

**Tap ASBD ≠ IOProc delivery shape.** Process taps report themselves as one thing via `kAudioDevicePropertyStreamFormat` but can deliver a different layout in the IOProc. In practice we see **interleaved stereo f32** (`mNumberBuffers=1, mNumberChannels=2, mBytesPerFrame=8, mFormatFlags=9`) even when other codepaths imply non-interleaved. `push_buffers` in `tap.rs` accepts either layout.

**`AudioConverterFillComplexBuffer` output ABL must match the destination ASBD's layout.** For non-interleaved stereo output, the output ABL needs `mNumberBuffers = 2`, each with `mNumberChannels = 1`. Sizing it from the input ABL (which might be interleaved, so `mNumberBuffers = 1`) gives `-50 paramErr`.

**srt-tokio releases received packets unevenly.** Packets stamped 21.3 ms apart arrive 9 to 34 ms apart, so 25 ms of lateness is the floor of `SrtSource`'s measured delivery span. The sender stamps each packet with the capture time of its audio, from the ring's push times, rather than its send time; stamping with send time added the encoder's polling and AAC batching on top.

**The driver's activity region is system-wide.** Creating it unlinks the existing `/spaghetti.activity` first, so any process that loads the driver and creates the region replaces the live driver's, and every daemon started afterwards reads zeros until coreaudiod restarts. `Initialize` creates it only when given a host, which only coreaudiod passes; the driver tests pass none.

**Sample rate conversion happens per route on the output side, with rubato.** The render callback needs an exact frame count, which a fixed-output resampler provides by pulling a variable amount from the ring. `AudioConverter` was dropped because it resets its filter, and glitches, whenever its rate is changed at runtime.

## IPC

Unix domain socket at `spaghetti_common::ipc_protocol::SOCKET_PATH`, a named pipe on Windows. Request/response enum in `crates/common/src/ipc_protocol.rs`; bump `IPC_VERSION` when a payload changes shape. Daemon dispatches to the engine in `crates/daemon/src/server.rs`, converting the wire `SourceSpec` and `Destination` into the engine's and its listings back; program endpoints have no wire form. The CLI client is `crates/cli/src/client.rs`.

## Virtual devices — the multi-device model

The plugin publishes N independent virtual devices, each with its own ring buffer, ASBD, and volume/mute controls. Per-device state lives in `DeviceInstance`; the plugin holds an `ArcSwap<DeviceRegistry>` keyed by object ID so IO callbacks resolve lock-free. The daemon is the sole writer of `/Library/Application Support/Spaghetti/devices.json` (fallback `/tmp/spaghetti.devices.json` when Library isn't writable), and the plugin polls the file's mtime every 500 ms and republishes `DeviceList` on change. The built-in `SpaghettiDevice_UID` always exists — destroying it is refused by the daemon, and the plugin re-inserts it even if the config omits it. Object IDs are monotonically allocated in blocks of 5 (device + 2 streams + volume + mute) and never recycle.

```json
{
  "version": 1,
  "devices": [
    { "uid": "SpaghettiDevice_UID",            "name": "Spaghetti",    "channels": 2, "sample_rate": 48000 },
    { "uid": "spaghetti_virtual_<uuid>",       "name": "Stream Audio", "channels": 2, "sample_rate": 48000 }
  ]
}
```

The activity shm is still single-region — only the first (default) device feeds frame counters and peak into the shared region. Multi-device activity reporting is follow-up work.

## Conventions

- Edition 2024.
- `anyhow` for app-level errors, `Result<T, String>` in some places (daemon_mgmt, router setup).
- Logging via `tracing`; default filter is `info`. Real-time paths (IOProc, render callback) use first-fire gates so we log once per route, not per callback.
- No heap allocation in real-time callbacks. Pre-allocate buffers in `Playout` / `OutputCallbackState`.
- No AI attribution in commits.

## Diagnostic logging

Real-time paths emit first-fire diagnostics that are invaluable for debugging format/rate mismatches:
- `tap ASBD` — source format from `query_device_stream_format`.
- `destination device format` — the device side of the output AUHAL; its rate is the route's rate.
- `dst_asbd` — the output AUHAL's client format.
- `created resampler` — tap and device rates and the resampler's delay in frames.
- `IOProc first call` — the ABL shape the tap actually delivers.
- `render callback first fire` — output ABL layout and the ring fill at the first render.
- `route playout health` (debug, every 10 s) — each route's smoothed ring fill against its target, its source's delivery span (`delivery_ms`), the controller's ratio correction in ppm, and glitch counters.
- `route playout glitched since the last report` (info) — underruns, re-primes to a grown span, resyncs, ring overflows, ring discontinuities and renders whose output time stamp was invalid (`unstamped_renders`) since the previous report, and the span and target at the latest of them (`glitch_delivery_ms`, `glitch_target_ms`).
- `input IOProc first call` (info) — an input source's buffer shape, layout and first dating. `input capture ended` (warn) — why an input source ended.
- `AirPlay stream started` (info) — a receiver accepted a stream, with the protocol, the timing protocol (PTP or NTP), the audio mode (buffered or realtime) and, for realtime, its Audio-Latency, reported or assumed. `... could not start; falling back to ...` (warn) — why a stream fell back from buffered to realtime AirPlay 2 or to AirPlay 1. `AirPlay buffered stream timed` (debug) — the accepted anchor's first packet and timebase. `AirPlay stream lost` / `AirPlay receiver unreachable` (warn) — why a stream ended or never started. `RTSP request` / `RTSP response` (debug, `RUST_LOG=airplay=debug`) — the full RTSP exchange.
- `route AirPlay health` (debug, every 10 s) — an AirPlay route's packets sent and resent.
- `PTP peer settled following` / `PTP peer settled leading` (info) — a receiver's timing settled, with the followed clock, the offset uncertainty, the asymmetry bound, the rate uncertainty and whether the rate is assumed or measured. `PTP master silent` / `PTP peer lost` (warn) — a followed master stopped timing, or a peer's timeline ended. `PTP sent` and `PTP peer added` (debug, `RUST_LOG=airplay=debug`) — the message flow.
- `SRT connected` / `SRT sender disconnected` / `SRT receiver disconnected` (info) — each SRT link's peer coming and going.
- `SRT stream format` (info) — the AAC rate and channels of a received stream, logged when they change.
- `route SRT health` (debug, every 10 s) — an SRT route's state, bytes and packet counters.

Grep these strings in `~/Library/Logs/spaghetti/spaghettid.log` when routing breaks.
