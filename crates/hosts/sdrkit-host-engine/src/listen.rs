//! Listening by ear: the setting [`LISTEN_MODE`] and what its modes play.
//!
//! `Probe` plays a tone for the power that the newest spectrum frame of the session has at the frequency where the
//! session listens: the pitch rises with the power. `Events` plays a short note for every event of the session: each
//! kind of event has its own pitch. While a mode is on the session sends what it plays in place of the sound of its
//! stack, and the mode `Probe` asks the input for a spectrum as it does with `spectrum` on.

use crate::feed::Frame;
use crate::streams::Streams;
use sdrkit_core::publish::field;
use sdrkit_core::{Choice, Setting};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Instant;

sdrkit_core::choice_enum! {
    /// How a session sounds to the ear ([`LISTEN_MODE`]).
    pub enum ListenMode {
        /// The sound of the stack.
        Off = ("off", "Off"),
        /// A tone for the power at the frequency where the session listens.
        Probe = ("probe", "Probe"),
        /// A note for every event of the session.
        Events = ("events", "Events"),
    }
}

/// How the session sounds to the ear: `off` is the sound of the stack, `probe` a tone for the power at the frequency
/// where the session listens, `events` a note for every event of the session.
pub const LISTEN_MODE: Setting<field::Choice<ListenMode>> =
    Setting::choice("listen_mode", "Listen", ListenMode::Off).help(
        "`probe` plays a tone in place of the sound of the stack: the pitch follows the power that the input spectrum of the session has at the frequency where the session listens, from `listen_low_hz` at `listen_floor_db` to `listen_high_hz` at 0 dBFS. `events` plays a short note for every event of the session: the pitch is the kind of the event, from `listen_low_hz`, `listen_note_ms` long with the decay `listen_decay_ms`. `probe` asks the input for a spectrum, also with `spectrum` off. The session's volume and mute act on what the mode plays.",
    );

/// The lowest pitch of the mode `probe`, at [`LISTEN_FLOOR_DB`] dBFS, and the base of the notes of the mode `events`.
pub const LISTEN_LOW_HZ: Setting<field::Hz> = Setting::new("listen_low_hz", "Listen low", "Hz", 200.0)
    .range(40.0, 4000.0, 1.0)
    .help("The pitch of the mode `probe` at `listen_floor_db` dBFS, and the base of the notes of the mode `events`, whose scale reaches three octaves above it.");
/// The pitch of the mode `probe` at 0 dBFS.
pub const LISTEN_HIGH_HZ: Setting<field::Hz> =
    Setting::new("listen_high_hz", "Listen high", "Hz", 2000.0)
        .range(100.0, 12000.0, 1.0)
        .help("The pitch of the mode `probe` at 0 dBFS. Between this pitch and `listen_low_hz` the pitch rises logarithmically with the power.");
/// The power in dBFS at which the mode `probe` plays [`LISTEN_LOW_HZ`].
pub const LISTEN_FLOOR_DB: Setting<field::F64> =
    Setting::new("listen_floor_db", "Listen floor", "dBFS", -100.0)
        .range(-140.0, -20.0, 1.0)
        .help("The power at the frequency where the session listens at which the mode `probe` plays `listen_low_hz`: quieter power keeps that pitch.");
/// The length of a note of the mode `events`.
pub const LISTEN_NOTE_MS: Setting<field::F64> =
    Setting::new("listen_note_ms", "Note length", "ms", 400.0)
        .range(50.0, 2000.0, 1.0)
        .help("The length of a note that the mode `events` plays for an event.");
/// The decay of a note of the mode `events`.
pub const LISTEN_DECAY_MS: Setting<field::F64> =
    Setting::new("listen_decay_ms", "Note decay", "ms", 60.0)
        .range(10.0, 500.0, 1.0)
        .help("The time constant of the fall of a note that the mode `events` plays. A shorter decay is a sharper knock.");

/// The rate of what the modes play: the audio rate that the stacks give.
const RATE_HZ: f64 = 48e3;

/// The peak amplitude of the tone and of a note.
const AMPLITUDE: f32 = 0.08;
/// The ceiling of the sum that the mode `Events` makes: notes that sound together are scaled by one over the square
/// root of their count, and the sum stops here, so that the session's volume can raise it without clipping.
const MIX_LIMIT: f32 = 0.5;
/// The time the tone takes to rise from and fall to silence, in seconds.
const FADE_S: f64 = 0.01;
/// The time constant of the pitch as the power changes, in seconds.
const TAU_S: f64 = 0.05;
/// The most audio that one step makes, in seconds: a step after a stall does not fill the stream.
const STEP_MAX_S: f64 = 0.1;
/// The bins on either side of the probed bin that count: within the main lobe of the window.
const REACH: usize = 2;

/// The notes of the events: a pentatonic scale over [`EVENT_OCTAVES`] octaves from [`Tune::low_hz`]. The hash of the
/// kind of an event picks its note.
const EVENT_DEGREES: [u32; 5] = [0, 2, 4, 7, 9];
const EVENT_OCTAVES: u32 = 3;
/// The time a note takes to rise, in seconds.
const EVENT_ATTACK_S: f64 = 0.002;
/// The shortest time between two notes of the same kind, in seconds.
const EVENT_COOLDOWN_S: f64 = 0.025;
/// The most notes that sound at once: the oldest makes room for a new one.
const EVENT_VOICES: usize = 8;
/// The highest pitch of a note of the mode `events`: below the Nyquist frequency of the stream, so that a note at the
/// top of the scale does not fold back as it renders.
const EVENT_TOP_HZ: f64 = RATE_HZ * 0.45;

/// The tuning of the listening modes: the settings [`LISTEN_LOW_HZ`], [`LISTEN_HIGH_HZ`], [`LISTEN_FLOOR_DB`],
/// [`LISTEN_NOTE_MS`] and [`LISTEN_DECAY_MS`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Tune {
    /// The pitch at [`Tune::floor_db`], and the base of the notes of the mode `events`.
    pub(crate) low_hz: f64,
    /// The pitch at 0 dBFS.
    pub(crate) high_hz: f64,
    /// The power in dBFS that plays [`Tune::low_hz`].
    pub(crate) floor_db: f64,
    /// The length of a note of the mode `events`, in seconds.
    pub(crate) note_s: f64,
    /// The time constant of the fall of a note of the mode `events`, in seconds.
    pub(crate) decay_s: f64,
}

impl Default for Tune {
    /// The defaults of the settings.
    fn default() -> Self {
        Tune {
            low_hz: LISTEN_LOW_HZ.default,
            high_hz: LISTEN_HIGH_HZ.default,
            floor_db: LISTEN_FLOOR_DB.default,
            note_s: LISTEN_NOTE_MS.default / 1000.0,
            decay_s: LISTEN_DECAY_MS.default / 1000.0,
        }
    }
}

/// The listening mode and tuning of a session, which its control thread writes and the session thread reads.
#[derive(Debug)]
pub(crate) struct Listening {
    mode: AtomicU8,
    /// The tuning, each stored as the bits of an `f64`.
    low_hz: AtomicU64,
    high_hz: AtomicU64,
    floor_db: AtomicU64,
    note_s: AtomicU64,
    decay_s: AtomicU64,
}

impl Default for Listening {
    fn default() -> Self {
        let t = Tune::default();
        Listening {
            mode: AtomicU8::new(0),
            low_hz: AtomicU64::new(t.low_hz.to_bits()),
            high_hz: AtomicU64::new(t.high_hz.to_bits()),
            floor_db: AtomicU64::new(t.floor_db.to_bits()),
            note_s: AtomicU64::new(t.note_s.to_bits()),
            decay_s: AtomicU64::new(t.decay_s.to_bits()),
        }
    }
}

impl Listening {
    pub(crate) fn set(&self, mode: ListenMode) {
        self.mode.store(mode as u8, Ordering::Relaxed);
    }

    pub(crate) fn mode(&self) -> ListenMode {
        ListenMode::from_index(u16::from(self.mode.load(Ordering::Relaxed))).unwrap_or(ListenMode::Off)
    }

    /// Sets the tuning of the listening modes.
    pub(crate) fn set_tuning(&self, tune: Tune) {
        self.low_hz.store(tune.low_hz.to_bits(), Ordering::Relaxed);
        self.high_hz.store(tune.high_hz.to_bits(), Ordering::Relaxed);
        self.floor_db.store(tune.floor_db.to_bits(), Ordering::Relaxed);
        self.note_s.store(tune.note_s.to_bits(), Ordering::Relaxed);
        self.decay_s.store(tune.decay_s.to_bits(), Ordering::Relaxed);
    }

    /// The tuning of the listening modes.
    pub(crate) fn tune(&self) -> Tune {
        Tune {
            low_hz: f64::from_bits(self.low_hz.load(Ordering::Relaxed)),
            high_hz: f64::from_bits(self.high_hz.load(Ordering::Relaxed)),
            floor_db: f64::from_bits(self.floor_db.load(Ordering::Relaxed)),
            note_s: f64::from_bits(self.note_s.load(Ordering::Relaxed)),
            decay_s: f64::from_bits(self.decay_s.load(Ordering::Relaxed)),
        }
    }
}

/// One note of the mode `Events`: its sample clock advances one sample per frame that the mode renders, so the note
/// runs without a step of the session thread showing in its waveform.
struct Note {
    /// The pitch of the note.
    hz: f64,
    /// The phase of the note, in turns.
    phase: f64,
    /// The seconds since the note started.
    age: f64,
}

/// What the listening modes play, made on the session thread.
pub(crate) struct Player {
    /// The instant of the last step while a mode plays.
    last: Option<Instant>,
    /// The frames that wait to be made.
    pending: f64,
    /// The gain of the rise and the fall, from 0 to 1.
    gain: f32,
    /// The phase of the probe tone, in turns.
    phase: f64,
    /// The pitch of the probe tone now.
    pitch_hz: f64,
    /// The pitch that the newest spectrum frame gives.
    target_hz: f64,
    /// The probe tone plays, through the fall after the mode leaves `Probe`.
    tone: bool,
    /// The notes that sound.
    notes: Vec<Note>,
    /// The kind of each note that started within [`EVENT_COOLDOWN_S`]: the hash of the kind and the instant.
    played: Vec<(u32, Instant)>,
    /// The tuning of the modes at the last step, the base of the notes of the mode `Events`.
    tune: Tune,
    /// One step of interleaved stereo samples.
    samples: Vec<f32>,
}

impl Default for Player {
    fn default() -> Self {
        let tune = Tune::default();
        Player {
            last: None,
            pending: 0.0,
            gain: 0.0,
            phase: 0.0,
            pitch_hz: tune.low_hz,
            target_hz: tune.low_hz,
            tune,
            tone: false,
            notes: Vec::new(),
            played: Vec::new(),
            samples: Vec::new(),
        }
    }
}

impl Player {
    /// True while the player still has gain left: a mode plays, or the fall after a mode left has sound to write. The
    /// sound of the stack waits until this is false.
    pub(crate) fn active(&self) -> bool {
        self.gain > 0.0
    }

    /// Plays a note for an event of `kind` at `now`, unless a note of the same kind started within
    /// [`EVENT_COOLDOWN_S`].
    pub(crate) fn event(&mut self, now: Instant, kind: &str) {
        let hash = hash_of(kind);
        let held = self.played.iter().any(|(h, t)| {
            *h == hash && now.saturating_duration_since(*t).as_secs_f64() < EVENT_COOLDOWN_S
        });
        if held {
            return;
        }
        self.played
            .retain(|(_, t)| now.saturating_duration_since(*t).as_secs_f64() < EVENT_COOLDOWN_S);
        self.played.push((hash, now));
        if self.notes.len() == EVENT_VOICES {
            self.notes.remove(0);
        }
        self.notes.push(Note {
            hz: event_hz(hash, self.tune.low_hz),
            phase: 0.0,
            age: 0.0,
        });
    }

    /// Writes the audio that is due at `now` to `streams`: the tone of the mode `Probe` with the pitch of the power at
    /// the frequency where the session listens, in the newest frame of `frame`, or the notes of the mode `Events`, from
    /// the mode and tuning of `listening`. Silence when the mode is `Off` and the fall has ended.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        listening: &Listening,
        frame: &Mutex<Frame>,
        tuned_hz: f64,
        offset_hz: f64,
        streams: &Streams,
    ) {
        let mode = listening.mode();
        let tune = listening.tune();
        self.tune = tune;
        let on = mode != ListenMode::Off;
        if !on && self.gain <= 0.0 {
            // Silent: the next time a mode plays counts from its own instant.
            self.last = None;
            self.pending = 0.0;
            self.tone = false;
            self.notes.clear();
            self.played.clear();
            return;
        }
        match mode {
            ListenMode::Probe => {
                if !self.tone {
                    // The tone takes over from the notes at silence, not at their level.
                    self.gain = 0.0;
                }
                self.tone = true;
                self.notes.clear();
                self.played.clear();
            }
            ListenMode::Events => {
                if self.tone {
                    // The notes take over from the tone at silence, not at its level.
                    self.gain = 0.0;
                }
                self.tone = false;
            }
            ListenMode::Off => {}
        }
        let dt = self
            .last
            .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
        self.last = Some(now);
        if dt > 0.0 {
            self.pending += dt * RATE_HZ;
            if mode == ListenMode::Probe {
                if let Some(target) = power_hz(frame, tuned_hz, offset_hz, tune) {
                    self.target_hz = target;
                }
                self.pitch_hz += (self.target_hz - self.pitch_hz) * (1.0 - (-dt / TAU_S).exp());
            }
        }
        let mut n = self.pending as usize;
        let max = (STEP_MAX_S * RATE_HZ) as usize;
        if n >= max {
            n = max;
            self.pending = 0.0;
        } else {
            self.pending -= n as f64;
        }
        if n == 0 {
            return;
        }
        let fade = if on { 1.0 } else { -1.0 } / (FADE_S * RATE_HZ) as f32;
        self.samples.clear();
        self.samples.reserve(2 * n);
        if self.tone {
            let step = self.pitch_hz / RATE_HZ;
            for _ in 0..n {
                self.gain = (self.gain + fade).clamp(0.0, 1.0);
                self.phase = (self.phase + step).fract();
                let s = AMPLITUDE * self.gain * (std::f64::consts::TAU * self.phase).sin() as f32;
                self.samples.extend_from_slice(&[s, s]);
            }
        } else {
            let len = tune.note_s;
            let sounding = self.notes.iter().filter(|n| n.age < len).count().max(1) as f64;
            let scale = 1.0 / sounding.sqrt();
            for _ in 0..n {
                self.gain = (self.gain + fade).clamp(0.0, 1.0);
                let mut sum = 0.0f64;
                for note in &mut self.notes {
                    if note.age < len {
                        let env =
                            (note.age / EVENT_ATTACK_S).min(1.0) * (-note.age / tune.decay_s).exp();
                        sum += env * (std::f64::consts::TAU * note.phase).sin();
                        note.phase = (note.phase + note.hz / RATE_HZ).fract();
                        note.age += 1.0 / RATE_HZ;
                    }
                }
                let s = (f64::from(AMPLITUDE) * f64::from(self.gain) * sum * scale)
                    .clamp(-f64::from(MIX_LIMIT), f64::from(MIX_LIMIT)) as f32;
                self.samples.extend_from_slice(&[s, s]);
            }
            self.notes.retain(|n| n.age < len);
        }
        streams.write_audio(&self.samples, RATE_HZ, 2);
    }
}

/// The pitch of a note of the kind with hash `hash`: the hash picks a note of the scale over [`EVENT_OCTAVES`]
/// octaves from `low_hz`, capped at [`EVENT_TOP_HZ`] below the Nyquist frequency of the stream.
fn event_hz(hash: u32, low_hz: f64) -> f64 {
    let degrees = EVENT_DEGREES.len() as u32;
    let i = hash % (degrees * EVENT_OCTAVES);
    let semitones = 12 * (i / degrees) + EVENT_DEGREES[(i % degrees) as usize];
    (low_hz * 2.0_f64.powf(f64::from(semitones) / 12.0)).min(EVENT_TOP_HZ)
}

/// True when `low_hz` and `high_hz` make a pitch range of the mode `probe`: the low end below the high end.
pub(crate) fn pitch_range_valid(low_hz: f64, high_hz: f64) -> bool {
    low_hz < high_hz
}

/// FNV-1a of the key of an event kind.
fn hash_of(key: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in key.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The pitch for the power at the frequency where the session listens, in the newest frame of `frame`, or `None`
/// while no frame with bins is there. The bins within [`REACH`] of the frequency count, the strongest of them.
fn power_hz(frame: &Mutex<Frame>, tuned_hz: f64, offset_hz: f64, tune: Tune) -> Option<f64> {
    let f = frame.try_lock().ok()?;
    let n = f.values.len();
    if n == 0 || !f.span_hz.is_finite() || f.span_hz <= 0.0 {
        return None;
    }
    let listened_hz = sdrkit_core::listened_hz(tuned_hz, f.centre_hz, offset_hz);
    let pos = ((listened_hz - f.centre_hz) / f.span_hz + 0.5).clamp(0.0, 1.0);
    let bin = (pos * n as f64 - 0.5)
        .round()
        .clamp(0.0, n as f64 - 1.0) as usize;
    let lo = bin.saturating_sub(REACH);
    let hi = (bin + REACH).min(n - 1);
    let db = f.values[lo..=hi]
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);
    let t = f64::from(db) - tune.floor_db;
    let t = t / (0.0 - tune.floor_db);
    let t = t.clamp(0.0, 1.0);
    Some(tune.low_hz * (tune.high_hz / tune.low_hz).powf(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::{Run, RUNS};
    use std::time::Duration;

    /// A frame of `bins` dB over `span_hz` centred on 100 MHz, with `db` in the bin of `offset_hz`.
    fn frame_of(bins: usize, span_hz: f64, offset_hz: f64, db: f32) -> Mutex<Frame> {
        let mut values = vec![f32::NEG_INFINITY; bins];
        let k = ((offset_hz / span_hz + 0.5) * bins as f64 - 0.5).round() as usize;
        values[k] = db;
        Mutex::new(Frame {
            values,
            span_hz,
            centre_hz: 100e6,
            ..Frame::default()
        })
    }

    /// The reader of the streams of a test.
    #[derive(Default)]
    struct Ear {
        at: u64,
        runs: [Run; RUNS],
    }

    /// Takes every sample that `streams` holds for `ear`.
    fn read(ear: &mut Ear, streams: &Streams) -> Vec<f32> {
        let mut buf = vec![0.0f32; 1 << 16];
        let mut out = Vec::new();
        while let Some(r) = streams.read_audio(&mut ear.at, &mut ear.runs, &mut buf) {
            assert_eq!((r.rate_hz, r.channels), (RATE_HZ, 2));
            out.extend_from_slice(&buf[..2 * r.frames]);
        }
        out
    }

    /// The frequency of the tone of `samples`, from its upward crossings of zero.
    fn tone_hz(samples: &[f32]) -> f64 {
        let mut up = Vec::new();
        for i in 0..samples.len() - 1 {
            let (a, b) = (samples[i], samples[i + 1]);
            if a <= 0.0 && b > 0.0 {
                up.push(i as f64 + f64::from(a / (a - b)));
            }
        }
        assert!(up.len() >= 2, "a tone of {} crossings", up.len());
        RATE_HZ * (up.len() - 1) as f64 / (up[up.len() - 1] - up[0])
    }

    #[test]
    fn the_pitch_rises_with_the_power_at_the_tuned_frequency() {
        let span = 250e3;
        let tune = Tune::default();
        // A tone at 50 kHz of -20 dBFS is strong, the same tone at -100 dBFS is at the lowest pitch, and no tone at
        // the centre is at the lowest pitch too.
        let f = frame_of(1024, span, 50e3, -20.0);
        let strong = power_hz(&f, 100e6 + 50e3, 0.0, tune).unwrap();
        let f = frame_of(1024, span, 50e3, -100.0);
        let weak = power_hz(&f, 100e6 + 50e3, 0.0, tune).unwrap();
        let centre = power_hz(&f, 0.0, 0.0, tune).unwrap();
        assert_eq!((weak, centre), (tune.low_hz, tune.low_hz));
        assert!(strong > 1000.0 && strong <= tune.high_hz, "{strong}");
        // The power halfway in dB gives the geometric pitch halfway between the two tones.
        let f = frame_of(1024, span, 50e3, -50.0);
        let half = power_hz(&f, 100e6 + 50e3, 0.0, tune).unwrap();
        assert!(
            (half - (tune.low_hz * tune.high_hz).sqrt()).abs() < 1e-6,
            "{half}"
        );
    }

    #[test]
    fn the_tuning_changes_the_pitches_of_probe_and_events() {
        // The settings `listen_low_hz`, `listen_high_hz` and `listen_floor_db` move the tone of the mode `probe`, and
        // `listen_low_hz` the base of the notes of the mode `events`.
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let tuned = 100e6 + 50e3;
        let base = Tune::default();
        let p0 = power_hz(&f, tuned, 0.0, base).unwrap();
        let twice = Tune {
            low_hz: base.low_hz * 2.0,
            high_hz: base.high_hz * 2.0,
            ..base
        };
        let p1 = power_hz(&f, tuned, 0.0, twice).unwrap();
        assert!((p1 / p0 - 2.0).abs() < 1e-9, "{p0} Hz to {p1} Hz");
        let narrower = Tune {
            high_hz: base.high_hz / 2.0,
            ..base
        };
        let p2 = power_hz(&f, tuned, 0.0, narrower).unwrap();
        assert!(p2 < p0, "a lower top pitch gives {p2} Hz for {p0} Hz");
        let nearer_floor = Tune {
            floor_db: -50.0,
            ..base
        };
        let p3 = power_hz(&f, tuned, 0.0, nearer_floor).unwrap();
        assert!(p3 < p0, "a floor nearer the power lowers the pitch: {p3} Hz for {p0} Hz");

        // The note of an event rises with `listen_low_hz`.
        let streams = Streams::new(1 << 16, 1);
        let listening = Listening::default();
        let mut player = Player::default();
        let t0 = Instant::now();
        listening.set(ListenMode::Events);
        player.step(t0, &listening, &f, tuned, 0.0, &streams);
        let low = event_hz(hash_of("mc.packet"), listening.tune().low_hz);
        listening.set_tuning(Tune {
            low_hz: base.low_hz * 3.0,
            ..base
        });
        player.step(t0 + Duration::from_millis(20), &listening, &f, tuned, 0.0, &streams);
        player.event(t0 + Duration::from_millis(20), "mc.packet");
        assert_eq!(player.notes.len(), 1);
        assert!((player.notes[0].hz - low * 3.0).abs() < 1e-9, "{} Hz for {low} Hz", player.notes[0].hz);
    }

    #[test]
    fn probe_plays_a_tone_at_the_pitch_of_the_power_and_off_fades_it_to_silence() {
        let streams = Streams::new(1 << 16, 1);
        let mut ear = Ear::default();
        let listening = Listening::default();
        let mut player = Player::default();
        let t0 = Instant::now();
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let tuned = 100e6 + 50e3;
        // Off: no audio.
        player.step(t0, &listening, &f, tuned, 0.0, &streams);
        player.step(t0 + Duration::from_millis(20), &listening, &f, tuned, 0.0, &streams);
        assert!(read(&mut ear, &streams).is_empty());
        // On: the frames of the time that passes, at the pitch the frame gives, in stereo.
        listening.set(ListenMode::Probe);
        for k in 1..=30u32 {
            player.step(
                t0 + Duration::from_millis(20) * k,
                &listening,
                &f,
                tuned,
                0.0,
                &streams,
            );
        }
        let played = read(&mut ear, &streams);
        // The step that turns the tone on counts from its own instant: the 29 steps after it play.
        assert_eq!(played.len(), 2 * 29 * 960, "20 ms at 48 kHz for each step");
        assert!(played.iter().all(|s| s.is_finite()));
        let left: Vec<f32> = played.iter().step_by(2).copied().collect();
        let right: Vec<f32> = played.iter().skip(1).step_by(2).copied().collect();
        assert_eq!(left, right, "the same tone on both channels");
        // The pitch settles from the low tone to the one of the frame.
        let want = power_hz(&f, tuned, 0.0, Tune::default()).unwrap();
        let got = tone_hz(&left[9600..]);
        assert!((got - want).abs() / want < 0.02, "{got} for {want} Hz");
        let peak = left.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((peak - AMPLITUDE).abs() < 0.01, "{peak}");
        // Off: the tone has played 20 ms more and is silent from then on.
        listening.set(ListenMode::Off);
        for k in 31..=34u32 {
            player.step(
                t0 + Duration::from_millis(20) * k,
                &listening,
                &f,
                tuned,
                0.0,
                &streams,
            );
        }
        let fall = read(&mut ear, &streams);
        assert!(!fall.is_empty() && fall.len() <= 2 * 2 * 960, "{} samples", fall.len());
        assert!(fall.iter().all(|s| s.abs() <= AMPLITUDE));
        let after: Vec<f32> = fall[fall.len() - 960..].to_vec();
        assert!(after.iter().all(|s| *s == 0.0), "silence at the end of the fall");
        // Nothing more is written.
        player.step(t0 + Duration::from_secs(1), &listening, &f, tuned, 0.0, &streams);
        assert!(read(&mut ear, &streams).is_empty());
    }

    #[test]
    fn event_kinds_pick_notes_of_a_pentatonic_scale() {
        let base = Tune::default().low_hz;
        let top = base * 2.0_f64.powf(33.0 / 12.0);
        let a = event_hz(hash_of("mc.packet"), base);
        let b = event_hz(hash_of("adsb.aircraft"), base);
        assert_eq!(a, event_hz(hash_of("mc.packet"), base), "the same kind, the same note");
        assert_ne!(a, b);
        for hz in [a, b] {
            assert!((base..=top).contains(&hz), "{hz}");
        }
        let mut notes: Vec<(i64, i64)> = (0..64)
            .map(|k| {
                let hz = event_hz(hash_of(&format!("kind.{k}")), base);
                let semitones = (12.0 * (hz / base).log2()).round() as i64;
                (semitones / 12, semitones % 12)
            })
            .collect();
        notes.sort_unstable();
        notes.dedup();
        for (octave, degree) in notes {
            assert!((0..EVENT_OCTAVES as i64).contains(&octave), "{octave}");
            assert!(EVENT_DEGREES.contains(&(degree as u32)), "{degree}");
        }
    }

    #[test]
    fn events_play_a_note_for_each_kind_within_its_cooldown() {
        let streams = Streams::new(1 << 16, 1);
        let mut ear = Ear::default();
        let mut player = Player::default();
        let listening = Listening::default();
        listening.set(ListenMode::Events);
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let t0 = Instant::now();
        // No event: silence.
        for k in 0..3u32 {
            player.step(t0 + Duration::from_millis(20) * k, &listening, &f, 0.0, 0.0, &streams);
        }
        let quiet = read(&mut ear, &streams);
        assert!(quiet.iter().all(|s| *s == 0.0), "{} samples", quiet.len());
        // One event: a note at its pitch, which falls and ends after its length.
        let t1 = t0 + Duration::from_millis(60);
        player.event(t1, "mc.packet");
        // The same kind within the cooldown plays nothing, another kind does.
        player.event(t1 + Duration::from_millis(10), "mc.packet");
        assert_eq!(player.notes.len(), 1);
        for k in 1..=25u32 {
            player.step(t1 + Duration::from_millis(20) * k, &listening, &f, 0.0, 0.0, &streams);
        }
        let played = read(&mut ear, &streams);
        // 40 ms from the step before the event to the first one after it, then 24 steps of 20 ms.
        assert_eq!(played.len(), 2 * (1920 + 24 * 960));
        assert!(played.iter().all(|s| s.is_finite() && s.abs() <= AMPLITUDE));
        let left: Vec<f32> = played.iter().step_by(2).copied().collect();
        let right: Vec<f32> = played.iter().skip(1).step_by(2).copied().collect();
        assert_eq!(left, right, "the same note on both channels");
        let want = event_hz(hash_of("mc.packet"), Tune::default().low_hz);
        let got = tone_hz(&left[480..9600]);
        assert!((got - want).abs() / want < 0.02, "{got} for {want} Hz");
        let peak = left.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.03 && peak <= AMPLITUDE + 1e-6, "{peak}");
        // The note lasts 0.4 s: from then on, silence.
        let after: Vec<f32> = left[20 * 960..].to_vec();
        assert!(after.iter().all(|s| s.abs() < 1e-6), "{} samples after the note", after.len());
        // Another kind starts a note of its own once the first has ended.
        let t2 = t1 + Duration::from_millis(620);
        player.event(t2, "adsb.aircraft");
        assert_eq!(player.notes.len(), 1);
        assert!(
            (player.notes[0].hz - event_hz(hash_of("adsb.aircraft"), Tune::default().low_hz)).abs()
                < 1e-6
        );
        // Off: the note falls within 10 ms and the mode writes nothing.
        listening.set(ListenMode::Off);
        for k in 1..=12u32 {
            player.step(t2 + Duration::from_millis(20) * k, &listening, &f, 0.0, 0.0, &streams);
        }
        let fall = read(&mut ear, &streams);
        assert!(!fall.is_empty(), "the note played while it fell");
        let end: Vec<f32> = fall[fall.len() - 960..].to_vec();
        assert!(end.iter().all(|s| *s == 0.0), "silence at the end of the fall");
    }

    #[test]
    fn a_note_made_in_steps_is_the_same_samples_as_in_one() {
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let t0 = Instant::now();
        let listening = Listening::default();
        listening.set(ListenMode::Events);
        // The same note over 100 ms, in one step and in steps of uneven length.
        let one = {
            let streams = Streams::new(1 << 16, 1);
            let mut one = Player::default();
            one.step(t0, &listening, &f, 0.0, 0.0, &streams);
            one.event(t0, "mc.packet");
            one.step(t0 + Duration::from_millis(100), &listening, &f, 0.0, 0.0, &streams);
            read(&mut Ear::default(), &streams)
        };
        let mut ear = Ear::default();
        let streams = Streams::new(1 << 16, 1);
        let mut stepped = Player::default();
        stepped.step(t0, &listening, &f, 0.0, 0.0, &streams);
        stepped.event(t0, "mc.packet");
        let mut now = t0;
        for ms in [13u64, 23, 7, 29, 11, 17] {
            now += Duration::from_millis(ms);
            stepped.step(now, &listening, &f, 0.0, 0.0, &streams);
        }
        let stepped = read(&mut ear, &streams);
        assert_eq!(one.len(), 2 * 4800);
        assert_eq!(stepped.len(), one.len());
        assert_eq!(stepped, one, "no jump where two steps meet");
    }

    #[test]
    fn notes_that_sound_together_are_not_cut_at_one_amplitude() {
        let streams = Streams::new(1 << 16, 1);
        let mut ear = Ear::default();
        let mut player = Player::default();
        let listening = Listening::default();
        listening.set(ListenMode::Events);
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let t0 = Instant::now();
        player.step(t0, &listening, &f, 0.0, 0.0, &streams);
        // The two events of a channel message start together.
        player.event(t0, "lora.packet");
        player.event(t0, "mesh.text");
        assert_eq!(player.notes.len(), 2);
        player.step(t0 + Duration::from_millis(100), &listening, &f, 0.0, 0.0, &streams);
        let played = read(&mut ear, &streams);
        let peak = played.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > AMPLITUDE, "two notes sound louder than one: {peak}");
        assert!(peak <= AMPLITUDE * std::f32::consts::SQRT_2 + 1e-6, "{peak}");
    }

    #[test]
    fn pitch_endpoints_must_have_low_below_high() {
        assert!(pitch_range_valid(200.0, 2000.0));
        assert!(pitch_range_valid(40.0, 100.0));
        assert!(!pitch_range_valid(200.0, 100.0));
        assert!(!pitch_range_valid(200.0, 200.0));
        assert!(!pitch_range_valid(4000.0, 2000.0));
    }

    #[test]
    fn notes_at_the_top_of_the_low_range_stay_below_nyquist() {
        // One kind for each of the 15 notes of the event scale.
        let slots = EVENT_DEGREES.len() as u32 * EVENT_OCTAVES;
        let mut by_slot: Vec<Option<String>> = vec![None; slots as usize];
        for k in 0..1000u32 {
            let kind = format!("kind.{k}");
            let slot = hash_of(&kind) % slots;
            if by_slot[slot as usize].is_none() {
                by_slot[slot as usize] = Some(kind);
            }
        }
        let kinds: Vec<String> = by_slot
            .into_iter()
            .map(|k| k.expect("a kind for every note of the scale"))
            .collect();
        // At `listen_low_hz` = 4000 the unclamped top of the scale is over the 24 kHz Nyquist.
        let low = 4000.0;
        let unclamped = low * 2.0_f64.powf(33.0 / 12.0);
        assert!(unclamped > RATE_HZ / 2.0, "{unclamped}");
        let streams = Streams::new(1 << 16, 1);
        let listening = Listening::default();
        listening.set_tuning(Tune {
            low_hz: low,
            high_hz: 12000.0,
            ..Tune::default()
        });
        listening.set(ListenMode::Events);
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let t0 = Instant::now();
        let mut top = 0.0f64;
        for kind in &kinds {
            let mut player = Player::default();
            player.step(t0, &listening, &f, 0.0, 0.0, &streams);
            player.event(t0, kind);
            assert_eq!(player.notes.len(), 1);
            let hz = player.notes[0].hz;
            assert!(hz >= low && hz < RATE_HZ / 2.0, "{kind}: {hz} Hz");
            top = top.max(hz);
        }
        assert!((top - EVENT_TOP_HZ).abs() < 1e-9, "{top}");
    }

    #[test]
    fn nine_event_kinds_keep_eight_voices_and_drop_the_oldest() {
        let streams = Streams::new(1 << 16, 1);
        let mut ear = Ear::default();
        let listening = Listening::default();
        listening.set(ListenMode::Events);
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let t0 = Instant::now();
        let mut player = Player::default();
        player.step(t0, &listening, &f, 0.0, 0.0, &streams);
        // Nine distinct kinds with nine distinct notes of the scale.
        let slots = EVENT_DEGREES.len() as u32 * EVENT_OCTAVES;
        let mut kinds = Vec::new();
        let mut seen = 0u32;
        for k in 0..1000u32 {
            let kind = format!("kind.{k}");
            let slot = hash_of(&kind) % slots;
            if seen & (1 << slot) == 0 {
                seen |= 1 << slot;
                kinds.push(kind);
                if kinds.len() == EVENT_VOICES + 1 {
                    break;
                }
            }
        }
        assert_eq!(kinds.len(), EVENT_VOICES + 1);
        let first_hz = event_hz(hash_of(&kinds[0]), Tune::default().low_hz);
        let second_hz = event_hz(hash_of(&kinds[1]), Tune::default().low_hz);
        for kind in &kinds {
            player.event(t0, kind);
        }
        assert_eq!(player.notes.len(), EVENT_VOICES);
        assert!(
            !player.notes.iter().any(|n| (n.hz - first_hz).abs() < 1e-9),
            "the oldest note was dropped"
        );
        assert!(
            (player.notes[0].hz - second_hz).abs() < 1e-9,
            "the second note is the oldest now: {} for {second_hz}",
            player.notes[0].hz
        );
        player.step(t0 + Duration::from_millis(50), &listening, &f, 0.0, 0.0, &streams);
        let played = read(&mut ear, &streams);
        assert_eq!(played.len(), 2 * 2400);
        let peak = played.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let bound = AMPLITUDE * 8.0f32.sqrt();
        assert!(peak > 0.0 && peak <= bound + 1e-6, "{peak} for {bound}");
    }

    #[test]
    fn switching_between_probe_and_events_fades_in_from_silence() {
        let streams = Streams::new(1 << 16, 1);
        let mut ear = Ear::default();
        let listening = Listening::default();
        let mut player = Player::default();
        let f = frame_of(1024, 250e3, 50e3, -20.0);
        let mut now = Instant::now();
        let fade_samples = (FADE_S * RATE_HZ) as f32;
        // Probe rises to full gain.
        listening.set(ListenMode::Probe);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        now += Duration::from_millis(20);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        assert_eq!(player.gain, 1.0);
        let _ = read(&mut ear, &streams);
        // Probe -> Events: the gain starts at 0 and rises over the fade.
        listening.set(ListenMode::Events);
        now += Duration::from_millis(1);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        assert!(
            (player.gain - 48.0 / fade_samples).abs() < 1e-4,
            "gain after 1 ms of probe -> events: {}",
            player.gain
        );
        now += Duration::from_millis(20);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        assert_eq!(player.gain, 1.0);
        let _ = read(&mut ear, &streams);
        // Events -> Probe: the same, starting at 0 before the tone rises.
        player.event(now, "mc.packet");
        listening.set(ListenMode::Probe);
        now += Duration::from_millis(1);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        assert!(
            (player.gain - 48.0 / fade_samples).abs() < 1e-4,
            "gain after 1 ms of events -> probe: {}",
            player.gain
        );
        now += Duration::from_millis(20);
        player.step(now, &listening, &f, 0.0, 0.0, &streams);
        assert_eq!(player.gain, 1.0);
        let _ = read(&mut ear, &streams);
    }
}
