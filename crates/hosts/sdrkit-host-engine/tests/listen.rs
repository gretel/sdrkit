//! The listening mode `probe`: a tone for the power at the frequency where the session listens, in place of the sound
//! of the stack.

mod common;

use common::*;
use sdrkit_core::{Complex32, Value};
use sdrkit_graph::{GraphPlan, PortRef, Registry};
use sdrkit_host_engine::{Engine, Input, OwnerRef, SessionId, Samples};
use std::time::Duration;

const T: f64 = 10.0;

/// The frequency of the tone of `samples`, from its upward crossings of zero.
fn tone_hz(samples: &[f32], rate_hz: f64) -> f64 {
    let mut up = Vec::new();
    for i in 0..samples.len() - 1 {
        let (a, b) = (samples[i], samples[i + 1]);
        if a <= 0.0 && b > 0.0 {
            up.push(i as f64 + f64::from(a / (a - b)));
        }
    }
    assert!(up.len() >= 2, "a tone of {} crossings", up.len());
    rate_hz * (up.len() - 1) as f64 / (up[up.len() - 1] - up[0])
}

/// Takes `frames` frames of the audio of session `s`: the left channel, the right channel and the rate.
fn take(e: &Engine, s: SessionId, frames: usize) -> (Vec<f32>, Vec<f32>, f64) {
    let mut buf = vec![0.0f32; 4800];
    let (mut left, mut right) = (Vec::new(), Vec::new());
    let mut rate = 0.0;
    let got = wait_for(T, || {
        while let Some(a) = e.audio(s, &mut buf).unwrap() {
            assert_eq!(a.channels, 2, "{a:?}");
            rate = a.rate_hz;
            for f in buf[..2 * a.frames].as_chunks::<2>().0 {
                left.push(f[0]);
                right.push(f[1]);
            }
        }
        (left.len() >= frames).then_some(())
    });
    assert!(got.is_some(), "{} frames of {frames}", left.len());
    (left, right, rate)
}

/// One run of the audio of a session: its channel count and its interleaved samples.
type AudioRun = (u16, Vec<f32>);

/// Drains the audio of session `s` into `runs`, joining calls of the same channel count.
fn drain_runs(e: &Engine, s: SessionId, runs: &mut Vec<AudioRun>) {
    let mut buf = vec![0.0f32; 4800];
    while let Some(a) = e.audio(s, &mut buf).unwrap() {
        let n = a.frames * usize::from(a.channels);
        match runs.last_mut() {
            Some((ch, samples)) if *ch == a.channels => samples.extend_from_slice(&buf[..n]),
            _ => runs.push((a.channels, buf[..n].to_vec())),
        }
    }
}

/// Waits up to [`T`] for `frames` frames of the audio of session `s`, draining them into `runs`.
fn collect_runs(e: &Engine, s: SessionId, runs: &mut Vec<AudioRun>, frames: usize) -> bool {
    wait_for(T, || {
        drain_runs(e, s, runs);
        let got: usize = runs
            .iter()
            .map(|(ch, samples)| samples.len() / usize::from(*ch))
            .sum();
        (got >= frames).then_some(())
    })
    .is_some()
}

/// Drops the audio of session `s` of `secs`, then takes `frames` frames of what follows.
fn take_runs(e: &Engine, s: SessionId, secs: f64, frames: usize) -> Vec<AudioRun> {
    std::thread::sleep(Duration::from_secs_f64(secs));
    let mut dropped = Vec::new();
    drain_runs(e, s, &mut dropped);
    let mut runs = Vec::new();
    assert!(collect_runs(e, s, &mut runs, frames), "frames of audio");
    runs
}

/// The largest absolute sample of the runs.
fn peak(runs: &[AudioRun]) -> f32 {
    runs.iter()
        .flat_map(|(_, samples)| samples.iter())
        .fold(0.0f32, |m, x| m.max(x.abs()))
}

/// Runs `f` on a graph session that writes stack audio for the host: the FM demodulator of a 2 kHz tone on one channel.
/// The feed pushes the tone every 2 ms while `f` runs. With `host_out` the audio goes through a `host.out` sink, else it
/// is an output of the plan.
fn audio_session_with(host_out: bool, f: impl FnOnce(&Engine, SessionId)) {
    let e = engine();
    let feed = e.open_feed(48e3, 100e6);
    let reg = Registry::standard();
    let mut plan = GraphPlan::new();
    let fm = plan.add(&reg, "fm", "dsp.fm_demod").unwrap();
    let audio = plan.add(&reg, "audio", "dsp.real_to_audio").unwrap();
    plan.input(PortRef::new(fm, 0)).unwrap();
    plan.connect(PortRef::new(fm, 0), PortRef::new(audio, 0))
        .unwrap();
    if host_out {
        let out = plan.add(&reg, "out", "host.out").unwrap();
        plan.connect(PortRef::new(audio, 0), PortRef::new(out, 0))
            .unwrap();
    } else {
        plan.output(PortRef::new(audio, 0)).unwrap();
    }
    let s = e.start_graph(plan, Input::Feed(feed)).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    /// Stops the feed even when `f` panics, so the scoped thread joins.
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let feeder = scope.spawn(|| {
            let step = std::f64::consts::TAU * 2000.0 / 48e3;
            let mut phase = 0.0f64;
            let mut iq = vec![Complex32::new(0.0, 0.0); 480];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for x in &mut iq {
                    *x = Complex32::from_polar(0.5, phase as f32);
                    phase = (phase + step) % std::f64::consts::TAU;
                }
                let _ = e.push(feed, Samples::Iq(&iq));
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let _stop = Stop(&stop);
        f(&e, s);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        feeder.join().unwrap();
    });
}

/// Runs `f` on [`audio_session_with`] with the audio at an output of the plan.
fn audio_session(f: impl FnOnce(&Engine, SessionId)) {
    audio_session_with(false, f);
}

/// Runs `f` on [`audio_session_with`] with the audio at a `host.out` sink.
fn host_out_session(f: impl FnOnce(&Engine, SessionId)) {
    audio_session_with(true, f);
}

/// Waits `secs`, drops the audio of that time, and takes the next whole step of the tone of session `s`: the step has
/// the pitch of the newest spectrum frame, settled.
fn listen(e: &Engine, s: SessionId, secs: f64) -> (Vec<f32>, Vec<f32>, f64) {
    let mut buf = [0.0f32; 4800];
    std::thread::sleep(Duration::from_secs_f64(secs));
    while e.audio(s, &mut buf).unwrap().is_some() {}
    take(e, s, 4800)
}

/// A session of the meter stack on its test tone at 100 MHz + 50 kHz, in a radio of 48 kHz: the tone aliases to 2 kHz
/// above the centre, beside the noise of the test signal.
fn tone_session() -> (Engine, SessionId) {
    let e = engine();
    let r = tone_radio(&e, 48e3);
    let v = defaults(&e, e.find("stack.meter").unwrap());
    let s = e
        .start_stack("meter", None, &v, Input::Radio(r), None)
        .unwrap();
    (e, s)
}

#[test]
fn probe_plays_a_tone_for_the_power_where_the_session_listens() {
    let (e, s) = tone_session();
    let session = OwnerRef::Session(s);
    // The setting is one of every session; the stack makes no sound, and `listen` starts off.
    let id = e
        .owner(session, |o| o.schema().id("listen_mode"))
        .unwrap()
        .expect("the session has the setting listen");
    let decl = e
        .owner(session, |o| o.schema().setting(id).cloned())
        .unwrap()
        .expect("the declaration of listen");
    assert_eq!(decl.default, Value::Choice(0), "off");
    assert!(wait_for(T, || (number(&e, session, "session.samples") > 0.0).then_some(())).is_some());
    assert!(
        e.audio(s, &mut [0.0; 4800]).unwrap().is_none(),
        "no sound from the stack"
    );

    // At the centre of the input is the noise of the test signal: a low tone on both channels, at a quarter of full
    // scale.
    e.set(session, "listen_mode", "probe").unwrap();
    let (left, right, rate) = listen(&e, s, 0.8);
    assert_eq!(rate, 48e3);
    assert_eq!(left, right, "the tone on both channels");
    assert!(left.iter().all(|x| x.is_finite()));
    let peak = left.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    assert!((peak - 0.08).abs() < 0.01, "the peak of the tone {peak}");
    let quiet = tone_hz(&left[2400..], rate);
    assert!(quiet < 600.0, "the noise at the centre gives {quiet} Hz");

    // On the tone the probe plays a higher tone: the tone of the test signal is at 100 MHz + 50 kHz.
    e.set(session, "tuned_hz", Value::Hz(100e6 + 2000.0)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let loud = tone_hz(&left[2400..], rate);
    assert!(loud > quiet + 200.0, "the tone rose from {quiet} Hz to {loud}");
    assert!(loud <= 2000.0, "{loud}");

    // Off: the tone falls within 10 ms and the session writes no more sound.
    e.set(session, "listen_mode", "off").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let mut buf = [0.0f32; 4800];
    while e.audio(s, &mut buf).unwrap().is_some() {}
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        e.audio(s, &mut buf).unwrap().is_none(),
        "no sound after off"
    );

    // On again, the tone returns to the pitch that it had on the tone.
    e.set(session, "listen_mode", "probe").unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let again = tone_hz(&left[2400..], rate);
    assert!((again - loud).abs() / loud < 0.05, "{again} for {loud} Hz");
}

#[test]
fn the_listening_settings_move_the_pitches() {
    // A steady signal at the centre of a feed: every spectrum frame has the same power there, so the pitch of the probe
    // is the same for each measurement and scales exactly with the tuning.
    let e = engine();
    let feed = e.open_feed(48e3, 100e6);
    let v = defaults(&e, e.find("stack.meter").unwrap());
    let s = e
        .start_stack("meter", None, &v, Input::Feed(feed), None)
        .unwrap();
    let session = OwnerRef::Session(s);
    // The five settings of the listening modes, with the defaults that the tones of the test above assume.
    for (key, default) in [
        ("listen_low_hz", 200.0),
        ("listen_high_hz", 2000.0),
        ("listen_floor_db", -100.0),
        ("listen_note_ms", 400.0),
        ("listen_decay_ms", 60.0),
    ] {
        let id = e
            .owner(session, |o| o.schema().id(key))
            .unwrap()
            .unwrap_or_else(|_| panic!("the session has the setting {key}"));
        let got = e
            .owner(session, |o| o.values().and_then(|v| v.value(id)).cloned())
            .unwrap()
            .unwrap_or_else(|| panic!("the value of {key}"));
        assert!(
            matches!(got, Value::F64(x) | Value::Hz(x) if (x - default).abs() < 1e-9),
            "{key}: {got:?}"
        );
    }
    e.set(session, "listen_mode", "probe").unwrap();
    // A constant complex sample of magnitude 0.001 is a steady -60 dBFS at the centre: one spectrum frame is the
    // same as the next, and the probe holds the pitch of that power.
    let iq = vec![Complex32::new(0.001, 0.0); 4800];
    e.push(feed, Samples::Iq(&iq)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let quiet = tone_hz(&left[2400..], rate);
    assert!(quiet > 200.0 && quiet < 800.0, "the -60 dBFS signal gives {quiet} Hz");
    // The same power with both pitches raised by five times gives five times the pitch.
    e.set(session, "listen_low_hz", Value::Hz(1000.0)).unwrap();
    e.set(session, "listen_high_hz", Value::Hz(10000.0)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let lifted = tone_hz(&left[2400..], rate);
    assert!(
        (lifted / quiet - 5.0).abs() / 5.0 < 0.01,
        "{lifted} Hz for {quiet} Hz"
    );
    // A floor at -30 dBFS is above the -60 dBFS signal, so the probe plays the low pitch, and the note settings are
    // accepted.
    e.set(session, "listen_floor_db", Value::F64(-30.0)).unwrap();
    e.set(session, "listen_note_ms", Value::F64(100.0)).unwrap();
    e.set(session, "listen_decay_ms", Value::F64(15.0)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let floored = tone_hz(&left[2400..], rate);
    assert!(
        (floored - 1000.0).abs() / 1000.0 < 0.01,
        "the floor at -30 dBFS gives the low pitch: {floored} Hz"
    );
}

#[test]
fn events_mode_plays_a_note_for_each_event() {
    let e = engine();
    let feed = e.open_feed(48e3, 100e6);
    let v = defaults(&e, e.find("stack.meter").unwrap());
    let s = e
        .start_stack("meter", None, &v, Input::Feed(feed), None)
        .unwrap();
    let session = OwnerRef::Session(s);
    e.set(session, "listen_mode", "events").unwrap();
    // The meter stack raises the event `meter.block` for every block it is fed: `events` plays a note for each.
    let iq = vec![Complex32::new(0.25, 0.0); 480];
    let mut buf = vec![0.0f32; 4800];
    let (mut left, mut right) = (Vec::new(), Vec::new());
    let mut rate = 0.0;
    let got = wait_for(T, || {
        for _ in 0..4 {
            let _ = e.push(feed, Samples::Iq(&iq));
            std::thread::sleep(Duration::from_millis(5));
        }
        while let Some(a) = e.audio(s, &mut buf).unwrap() {
            assert_eq!(a.channels, 2, "{a:?}");
            rate = a.rate_hz;
            for f in buf[..2 * a.frames].as_chunks::<2>().0 {
                left.push(f[0]);
                right.push(f[1]);
            }
        }
        (left.len() >= 24_000).then_some(())
    });
    assert!(got.is_some(), "{} frames of notes", left.len());
    assert_eq!(rate, 48e3);
    assert_eq!(left, right, "the same note on both channels");
    assert!(left.iter().all(|x| x.is_finite()));
    let peak = left.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    // Two notes of different kinds can sound together, scaled by one over the square root of two.
    assert!(
        peak > 0.01 && peak <= 0.08 * 2.0f32.sqrt() + 1e-4,
        "the peak of the notes {peak}"
    );
    // Off: the notes fall within 10 ms and the session writes no more sound.
    e.set(session, "listen_mode", "off").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    while e.audio(s, &mut buf).unwrap().is_some() {}
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        e.audio(s, &mut buf).unwrap().is_none(),
        "no sound after off"
    );
}

#[test]
fn listen_mode_replaces_the_stack_audio() {
    audio_session(|e, s| {
        let session = OwnerRef::Session(s);
        // Off: the stack's audio reaches the host on one channel, near 0.4 (the 2 kHz tone of the FM discriminator).
        let off = take_runs(e, s, 0.2, 4800);
        assert!(
            off.iter().all(|(ch, _)| *ch == 1),
            "the stack writes one channel: {:?}",
            off.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(peak(&off) > 0.2, "the sound of the stack is {}", peak(&off));
        assert!(off.iter().all(|(_, xs)| xs.iter().all(|x| x.is_finite())));

        // Probe: the tone takes the place of the stack, on two channels at 0.08.
        e.set(session, "listen_mode", "probe").unwrap();
        let probe = take_runs(e, s, 0.8, 4800);
        assert!(
            probe.iter().all(|(ch, _)| *ch == 2),
            "the probe plays two channels, not the stack: {:?}",
            probe.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        let probe_peak = peak(&probe);
        assert!(
            probe_peak > 0.05 && probe_peak <= 0.09,
            "the tone replaces the stack: {probe_peak}"
        );

        // Events: with no event there is no stack audio either.
        e.set(session, "listen_mode", "events").unwrap();
        let events = take_runs(e, s, 0.3, 2400);
        assert!(
            events.iter().all(|(ch, _)| *ch == 2),
            "events play two channels, not the stack: {:?}",
            events.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(
            peak(&events) < 1e-6,
            "no stack audio under events: {}",
            peak(&events)
        );

        // Off again: the stack's audio returns.
        e.set(session, "listen_mode", "off").unwrap();
        let back = take_runs(e, s, 0.3, 4800);
        assert!(
            back.iter().all(|(ch, _)| *ch == 1),
            "the stack's audio returns on one channel: {:?}",
            back.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(peak(&back) > 0.2, "the stack's audio returns: {}", peak(&back));
    });
}

#[test]
fn listen_mode_replaces_the_stack_audio_at_host_out() {
    host_out_session(|e, s| {
        let session = OwnerRef::Session(s);
        // Off: the stack's audio reaches the host on one channel, near 0.4 (the 2 kHz tone of the FM discriminator).
        let off = take_runs(e, s, 0.2, 4800);
        assert!(
            off.iter().all(|(ch, _)| *ch == 1),
            "the stack writes one channel: {:?}",
            off.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(peak(&off) > 0.2, "the sound of the stack is {}", peak(&off));

        // Probe: the tone takes the place of the stack, on two channels at 0.08.
        e.set(session, "listen_mode", "probe").unwrap();
        let probe = take_runs(e, s, 0.8, 4800);
        assert!(
            probe.iter().all(|(ch, _)| *ch == 2),
            "the probe plays two channels, not the stack: {:?}",
            probe.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        let probe_peak = peak(&probe);
        assert!(
            probe_peak > 0.05 && probe_peak <= 0.09,
            "the tone replaces the stack: {probe_peak}"
        );

        // Events: with no event there is no stack audio either.
        e.set(session, "listen_mode", "events").unwrap();
        let events = take_runs(e, s, 0.3, 2400);
        assert!(
            events.iter().all(|(ch, _)| *ch == 2),
            "events play two channels, not the stack: {:?}",
            events.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(
            peak(&events) < 1e-6,
            "no stack audio under events: {}",
            peak(&events)
        );

        // Off again: the stack's audio returns.
        e.set(session, "listen_mode", "off").unwrap();
        let back = take_runs(e, s, 0.3, 4800);
        assert!(
            back.iter().all(|(ch, _)| *ch == 1),
            "the stack's audio returns on one channel: {:?}",
            back.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(peak(&back) > 0.2, "the stack's audio returns: {}", peak(&back));
    });
}

#[test]
fn switching_off_fades_before_the_stack_audio_returns() {
    audio_session(|e, s| {
        let session = OwnerRef::Session(s);
        // The probe tone plays at full level.
        e.set(session, "listen_mode", "probe").unwrap();
        let tone = take_runs(e, s, 0.8, 4800);
        assert!(tone.iter().all(|(ch, _)| *ch == 2));
        assert!(peak(&tone) > 0.07, "the probe tone plays: {}", peak(&tone));

        // Switching off mid-tone: the fade to silence comes first, and the stack's audio only after it.
        let mut runs: Vec<AudioRun> = Vec::new();
        e.set(session, "listen_mode", "off").unwrap();
        let got = wait_for(T, || {
            drain_runs(e, s, &mut runs);
            runs.iter()
                .any(|(ch, samples)| *ch == 1 && samples.iter().any(|x| x.abs() > 0.2))
                .then_some(())
        });
        assert!(got.is_some(), "the stack's audio returns");
        let first_stack = runs
            .iter()
            .position(|(ch, samples)| *ch == 1 && samples.iter().any(|x| x.abs() > 0.2))
            .unwrap();
        assert!(
            runs[..first_stack].iter().all(|(ch, _)| *ch == 2),
            "the fade comes before the stack's audio: {:?}",
            runs.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        assert!(
            runs[first_stack + 1..].iter().all(|(ch, _)| *ch == 1),
            "the tone does not come back after the stack: {:?}",
            runs.iter().map(|(ch, _)| *ch).collect::<Vec<_>>()
        );
        // The stereo frames before the stack include the whole 10 ms fade, and end in silence.
        let stereo: usize = runs[..first_stack]
            .iter()
            .map(|(_, samples)| samples.len() / 2)
            .sum();
        assert!(stereo >= 480, "the fade has 480 frames: {stereo}");
        let (_, samples) = &runs[first_stack - 1];
        let last = samples.len();
        assert!(
            samples[last - 2].abs() < 1e-3 && samples[last - 1].abs() < 1e-3,
            "the fade ends in silence: {:?}",
            &samples[last - 2..]
        );
    });
}

#[test]
fn shutting_down_during_the_off_fade_writes_no_stack_audio() {
    for host_out in [false, true] {
        audio_session_with(host_out, |e, s| {
            let session = OwnerRef::Session(s);
            // The probe tone plays at full level.
            e.set(session, "listen_mode", "probe").unwrap();
            let tone = take_runs(e, s, 0.8, 4800);
            assert!(tone.iter().all(|(ch, _)| *ch == 2));
            assert!(peak(&tone) > 0.07, "the probe tone plays: {}", peak(&tone));
            // Drop what waits already, switch off and end the session at once: the off-fade has not run.
            let mut before = Vec::new();
            drain_runs(e, s, &mut before);
            e.set(session, "listen_mode", "off").unwrap();
            e.stop_session(s).unwrap();
            // Let the session thread finish its drain: the fade to silence, and the stack only after it.
            let mut after = Vec::new();
            let got = wait_for(T, || {
                drain_runs(e, s, &mut after);
                let stereo: usize = after
                    .iter()
                    .filter(|(ch, _)| *ch == 2)
                    .map(|(_, samples)| samples.len() / 2)
                    .sum();
                (stereo >= 480).then_some(())
            });
            assert!(
                got.is_some(),
                "host_out {host_out}: the 10 ms fade ends: runs {:?}",
                after
                    .iter()
                    .map(|(ch, samples)| (*ch, samples.len()))
                    .collect::<Vec<_>>()
            );
            let mut stereo_frames = 0usize;
            let mut stereo = Vec::new();
            let mut saw_stack = false;
            for (ch, samples) in &after {
                if *ch == 2 {
                    if !saw_stack {
                        stereo_frames += samples.len() / 2;
                        stereo.extend_from_slice(samples);
                    }
                } else {
                    saw_stack = true;
                }
            }
            assert!(
                stereo_frames >= 480,
                "host_out {host_out}: the whole 10 ms fade is written before the stack: {stereo_frames} stereo frames, runs {:?}",
                after.iter().map(|(ch, samples)| (*ch, samples.len())).collect::<Vec<_>>()
            );
            let frames = stereo.len() / 2;
            let tail = &stereo[2 * (frames - 240)..];
            let tail_peak = tail.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(
                tail_peak < 0.05,
                "host_out {host_out}: the fade ends quiet: tail peak {tail_peak} over {frames} stereo frames"
            );
        });
    }
}

#[test]
fn listen_pitch_endpoints_must_keep_low_below_high() {
    let (e, s) = tone_session();
    let session = OwnerRef::Session(s);
    let value = |key: &str| -> Value {
        let id = e.owner(session, |o| o.schema().id(key)).unwrap().unwrap();
        e.owner(session, |o| o.values().and_then(|v| v.value(id)).cloned())
            .unwrap()
            .unwrap()
    };
    // The defaults are 200 / 2000 Hz. A high end at or below the low end is refused and leaves the value as it was.
    for attempt in [100.0, 200.0] {
        let err = e
            .set(session, "listen_high_hz", Value::Hz(attempt))
            .unwrap_err();
        assert!(err.to_string().contains("does not agree"), "{err}");
        assert!(
            matches!(value("listen_high_hz"), Value::Hz(x) if (x - 2000.0).abs() < 1e-9),
            "the high end stayed at 2000 Hz"
        );
    }
    let err = e
        .set(session, "listen_low_hz", Value::Hz(3000.0))
        .unwrap_err();
    assert!(err.to_string().contains("does not agree"), "{err}");
    assert!(
        matches!(value("listen_low_hz"), Value::Hz(x) if (x - 200.0).abs() < 1e-9),
        "the low end stayed at 200 Hz"
    );
    // A valid move of the low end, then the high end, is accepted.
    e.set(session, "listen_low_hz", Value::Hz(1000.0)).unwrap();
    e.set(session, "listen_high_hz", Value::Hz(8000.0)).unwrap();
    assert!(matches!(value("listen_low_hz"), Value::Hz(x) if (x - 1000.0).abs() < 1e-9));
    assert!(matches!(value("listen_high_hz"), Value::Hz(x) if (x - 8000.0).abs() < 1e-9));
}
