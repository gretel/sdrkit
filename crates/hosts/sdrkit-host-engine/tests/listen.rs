//! The listening mode `probe`: a tone for the power at the frequency where the session listens, in place of the sound
//! of the stack.

mod common;

use common::*;
use sdrkit_core::{Complex32, Value};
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
    let (e, s) = tone_session();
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
    // The noise at the centre of the input: the pitch is at the low end of the default range.
    let (left, _, rate) = listen(&e, s, 0.8);
    let quiet = tone_hz(&left[2400..], rate);
    assert!(quiet < 600.0, "the noise at the centre gives {quiet} Hz");
    // The same noise with both pitches raised by five times gives five times the pitch.
    e.set(session, "listen_low_hz", Value::Hz(1000.0)).unwrap();
    e.set(session, "listen_high_hz", Value::Hz(8000.0)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let lifted = tone_hz(&left[2400..], rate);
    assert!(
        (lifted / quiet - 5.0).abs() / 5.0 < 0.1,
        "{lifted} Hz for {quiet} Hz"
    );
    // A floor at -30 dBFS is above the noise, so the probe plays the low pitch, and the note settings are accepted.
    e.set(session, "listen_floor_db", Value::F64(-30.0)).unwrap();
    e.set(session, "listen_note_ms", Value::F64(100.0)).unwrap();
    e.set(session, "listen_decay_ms", Value::F64(15.0)).unwrap();
    let (left, _, rate) = listen(&e, s, 0.8);
    let floored = tone_hz(&left[2400..], rate);
    assert!(
        (floored - 1000.0).abs() / 1000.0 < 0.05,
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
