//! Tests on a real USRP B2xx board, env-gated and ignored so that `cargo test` needs no hardware.
//!
//! Every test is `#[ignore]` and opens the board named by `SDRKIT_USRP_RADIO` (default `usrp:`), with the images
//! folder `SDRKIT_USRP_IMAGES` (default `/Users/tom/src/uhd/tmp/uhd-images` when it exists, else the driver's own
//! search). Optional knobs: `SDRKIT_USRP_SERIAL` (the serial the board must report), `SDRKIT_USRP_RATE` and
//! `SDRKIT_USRP_CENTRE` for the one-channel receive test.
//!
//! Two tests transmit and are gated separately: `SDRKIT_USRP_TX=1` allows a timed burst into whatever is on the
//! transmit port; `SDRKIT_USRP_LOOPBACK=1` additionally requires an attenuator from the transmit port (TX/RX) to the
//! receive port (RX2) at 100 MHz, which the loopback test uses to find its tone among the received samples.
//!
//! ```text
//! SDRKIT_USRP_IMAGES=/Users/tom/src/uhd/tmp/uhd-images \
//!   cargo test -p sdrkit-driver-usrp --test hw -- --ignored --nocapture
//! ```
//!
//! Each test prints `PASS <test>: <measurements>` when it runs.

use sdrkit_core::{Complex32, Owner, Value, Values};
use sdrkit_driver_core::{
    ring, DriverKind, OpenRadio, RingReader, TxState, CENTRE_GIVEN, RADIO_LOST,
    RATE_GIVEN, RING_CAPACITY,
};
use sdrkit_driver_usrp::{
    UsrpDriver, DEVICE_OVERFLOWS, FIRMWARE, FPGA, LOST_PACKETS, LO_LOCKED, PRODUCT, QUEUE_DROPS,
    REVISION, RX_ALIGNMENT, SERIAL, USB_SPEED,
};
use sdrkit_graph::stream::SampleType;
use std::time::{Duration, Instant};

/// The bench images folder (UHD 4.11 firmware and the LibreSDR custom bitstream) when the environment does not
/// name one. Do not replace the custom bitstream with a stock one.
const BENCH_IMAGES: &str = "/Users/tom/src/uhd/tmp/uhd-images";

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

fn enabled(key: &str) -> bool {
    matches!(env(key).as_deref(), Some("1" | "true" | "yes"))
}

fn address() -> String {
    env("SDRKIT_USRP_RADIO").unwrap_or_else(|| "usrp:".into())
}

fn images_flag() -> String {
    env("SDRKIT_USRP_IMAGES")
        .or_else(|| {
            std::path::Path::new(BENCH_IMAGES)
                .is_dir()
                .then(|| BENCH_IMAGES.to_owned())
        })
        .unwrap_or_default()
}

fn kind() -> DriverKind {
    DriverKind::new(Box::new(UsrpDriver::platform()))
}

/// Opens the board with the images folder and `set` on top of the defaults.
fn open_rx(kind: &DriverKind, set: &[(&str, Value)]) -> OpenRadio {
    let schema = kind.schema().clone();
    let mut v = Values::defaults(&schema);
    v.set(schema.id("images").unwrap(), &Value::Text(images_flag()))
        .unwrap();
    for (k, x) in set {
        v.set(schema.id(k).expect("a setting of the driver"), x)
            .expect("a valid value");
    }
    kind.open(&address(), &v).expect("the board opens")
}

/// What one capture of `Cs16` samples measured.
#[derive(Default)]
struct Capture {
    samples: u64,
    sum_i: f64,
    sum_q: f64,
    power: f64,
    peak: f64,
    /// The samples scaled to full scale (-1 to 1), for the loopback tone search.
    iq: Vec<Complex32>,
}

impl Capture {
    fn rms(&self) -> f64 {
        (self.power / self.samples.max(1) as f64).sqrt()
    }

    fn dbfs(&self) -> f64 {
        20.0 * (self.rms() / 32768.0).max(1e-9).log10()
    }

    /// The largest magnitude of the tone at `hz` (of `rate`) in any block of `block` samples, relative to the RMS
    /// of the block: about 1 when the tone dominates the block.
    fn tone_ratio(&self, hz: f64, rate: f64, block: usize) -> f64 {
        if self.iq.len() < block || block == 0 {
            return 0.0;
        }
        let step = -2.0 * std::f64::consts::PI * hz / rate;
        let mut best: f64 = 0.0;
        for chunk in self.iq.chunks_exact(block) {
            let (mut re, mut im, mut power) = (0.0f64, 0.0f64, 0.0f64);
            for (n, x) in chunk.iter().enumerate() {
                let phi = step * n as f64;
                let (s, c) = phi.sin_cos();
                let (xi, xq) = (f64::from(x.re), f64::from(x.im));
                re += xi * c - xq * s;
                im += xi * s + xq * c;
                power += xi * xi + xq * xq;
            }
            let tone = (re * re + im * im).sqrt() / block as f64;
            let rms = (power / block as f64).sqrt();
            if rms > 0.0 {
                best = best.max(tone / rms);
            }
        }
        best
    }
}

/// Reads `seconds` of samples from `reader` and measures them.
fn capture(reader: &mut RingReader, seconds: f64, keep: bool) -> Capture {
    let mut c = Capture::default();
    let t = Instant::now();
    while t.elapsed().as_secs_f64() < seconds {
        reader.wait(1, Duration::from_millis(50));
        reader.read_with(1 << 16, |b| {
            c.samples += (b.len() / 4) as u64;
            for p in b.as_chunks::<4>().0 {
                let i = f64::from(i16::from_le_bytes([p[0], p[1]]));
                let q = f64::from(i16::from_le_bytes([p[2], p[3]]));
                c.sum_i += i;
                c.sum_q += q;
                c.power += i * i + q * q;
                c.peak = c.peak.max(i.abs()).max(q.abs());
                if keep {
                    c.iq.push(Complex32::new(
                        (i / 32768.0) as f32,
                        (q / 32768.0) as f32,
                    ));
                }
            }
        });
    }
    c
}

#[test]
#[ignore = "hardware: opens a real USRP B2xx"]
fn enumerate_and_read_facts() {
    let kind = kind();
    let mut radio = open_rx(&kind, &[]);
    radio.poll(0.0, &mut Vec::new());
    let f = radio.results().fields();
    let product = f.get(&PRODUCT).unwrap_or("").to_owned();
    let serial = f.get(&SERIAL).unwrap_or("").to_owned();
    let revision = f.get(&REVISION).unwrap_or(0);
    let firmware = f.get(&FIRMWARE).unwrap_or("").to_owned();
    let fpga = f.get(&FPGA).unwrap_or("").to_owned();
    let usb = f.get(&USB_SPEED).unwrap_or("").to_owned();
    let locked = f.get(&LO_LOCKED);
    println!(
        "PASS enumerate: product {product} revision {revision} serial {serial}, firmware {firmware}, FPGA {fpga}, USB {usb}, LO locked {locked:?}"
    );
    assert!(!product.is_empty(), "the product is reported");
    assert!(!serial.is_empty(), "the serial is reported");
    assert!(!firmware.is_empty(), "the firmware version is reported");
    assert!(!fpga.is_empty(), "the FPGA version is reported");
    assert!(!usb.is_empty(), "the USB speed is reported");
    assert_eq!(locked, Some(true), "the receive LO locks");
    if let Some(want) = env("SDRKIT_USRP_SERIAL") {
        assert_eq!(serial.to_ascii_lowercase(), want.to_ascii_lowercase());
    }
}

#[test]
#[ignore = "hardware: receives from a real USRP B2xx"]
fn rx_one_channel_receives_at_the_asked_rate() {
    let kind = kind();
    let rate = env("SDRKIT_USRP_RATE")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(5.76e6);
    let centre = env("SDRKIT_USRP_CENTRE")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(100e6);
    let mut radio = open_rx(
        &kind,
        &[
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(centre)),
            ("gain", Value::F64(40.0)),
            ("agc", Value::Bool(false)),
        ],
    );
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    let started = radio.start(w).expect("start");
    let seconds = 2.0;
    let c = capture(&mut r, seconds, false);
    radio.poll(0.0, &mut Vec::new());
    let f = radio.results().fields();
    let given = f.get(&RATE_GIVEN).unwrap_or(0.0);
    let overflows = f.get(&DEVICE_OVERFLOWS).unwrap_or(0);
    let lost = f.get(&LOST_PACKETS).unwrap_or(0);
    let drops = f.get(&QUEUE_DROPS).unwrap_or(0);
    let radio_lost = f.get(&RADIO_LOST).unwrap_or(0);
    let asked = seconds * rate;
    println!(
        "PASS rx 1ch: asked {:.3} MS/s at {:.3} MHz, device {:.3} MS/s, {} samples ({:.1} % of asked), {:.1} dBFS, peak {}",
        rate / 1e6,
        centre / 1e6,
        given / 1e6,
        c.samples,
        c.samples as f64 / asked * 100.0,
        c.dbfs(),
        c.peak as i64
    );
    println!(
        "  mean I {:+.1} Q {:+.1}, counters: device overflows {overflows}, lost packets {lost}, queue drops {drops}, radio lost {radio_lost}",
        c.sum_i / c.samples.max(1) as f64,
        c.sum_q / c.samples.max(1) as f64
    );
    assert!(started.rate_hz > 0.0);
    assert!(
        c.samples as f64 >= 0.9 * asked,
        "received {} samples of {asked:.0} asked at {:.3} MS/s",
        c.samples,
        rate / 1e6
    );
    assert_eq!(radio_lost, 0, "the radio reported lost samples");
    assert_eq!(lost, 0, "packets were lost in sequence gaps");
    radio.stop();
}

/// Starts two-channel receive in both layouts: `both` gives each receiver its own ring, `interleaved` one ring with
/// the two receivers per sample. On the BADC10E LibreSDR B220mini the crate's sample-alignment calibration currently
/// fails on radio 1 (see `README.md`, open finding); the test asserts a clean start and fails there until that is
/// resolved, while `OpenOptions { align_channels: false }` shows both channels receive at the full rate.
#[test]
#[ignore = "hardware: two-channel receive on a real USRP B2xx"]
fn rx_two_channels_are_aligned() {
    let kind = kind();
    let rate = env("SDRKIT_USRP_RATE")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(2e6);
    let centre = env("SDRKIT_USRP_CENTRE")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(940e6);
    let mut radio = open_rx(
        &kind,
        &[
            ("receivers", Value::Choice(1)),
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(centre)),
            ("gain", Value::F64(40.0)),
            ("agc", Value::Bool(false)),
        ],
    );
    // Both receivers, each in its own ring.
    let (wa, mut ra) = ring(RING_CAPACITY, SampleType::Cs16);
    let (wb, mut rb) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start_streams(vec![wa, wb]).expect("start both");
    let (ca, cb) = std::thread::scope(|s| {
        let ta = s.spawn(|| capture(&mut ra, 1.0, false));
        let tb = s.spawn(|| capture(&mut rb, 1.0, false));
        (ta.join().expect("ring A"), tb.join().expect("ring B"))
    });
    radio.poll(0.0, &mut Vec::new());
    let f = radio.results().fields();
    let alignment = f.get(&RX_ALIGNMENT).unwrap_or("").to_owned();
    let drops = f.get(&QUEUE_DROPS).unwrap_or(0);
    println!(
        "PASS rx 2ch both: A {} samples ({:.1} dBFS), B {} samples ({:.1} dBFS) in 1 s at {:.1} MS/s, alignment [{alignment}], queue drops {drops}",
        ca.samples,
        ca.dbfs(),
        cb.samples,
        cb.dbfs(),
        rate / 1e6
    );
    assert!(
        ca.samples as f64 >= 0.9 * rate,
        "receiver A got {} samples",
        ca.samples
    );
    assert!(
        cb.samples as f64 >= 0.9 * rate,
        "receiver B got {} samples",
        cb.samples
    );
    let ratio = ca.samples as f64 / cb.samples.max(1) as f64;
    assert!(
        (0.95..=1.05).contains(&ratio),
        "the rings differ in samples: A {} B {}",
        ca.samples,
        cb.samples
    );

    // Interleaved: one ring, A and B per sample, so twice the samples of one receiver.
    let id = radio.schema().id("receivers").unwrap();
    Owner::apply(&mut radio, id, &Value::Choice(2)).expect("select interleaved");
    let mut events = Vec::new();
    radio.poll(0.0, &mut events);
    radio.stop();
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio
        .start_streams(vec![w])
        .expect("start interleaved");
    let c = capture(&mut r, 1.0, false);
    radio.poll(0.0, &mut Vec::new());
    let f = radio.results().fields();
    let drops = f.get(&QUEUE_DROPS).unwrap_or(0);
    println!(
        "PASS rx 2ch interleaved: {} samples ({:.1} % of {:.0} = 2 x {:.1} MS/s), queue drops {drops}",
        c.samples,
        c.samples as f64 / (2.0 * rate) * 100.0,
        2.0 * rate,
        rate / 1e6
    );
    assert!(
        c.samples as f64 >= 1.8 * rate,
        "interleaved ring got {} samples, expected about {:.0}",
        c.samples,
        2.0 * rate
    );
    radio.stop();
}

#[test]
#[ignore = "hardware: tunes, sets the rate and changes the gain of a real USRP B2xx"]
fn tuner_rate_and_gain_read_back() {
    let kind = kind();
    let rate = 2e6;
    let mut radio = open_rx(
        &kind,
        &[
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(940e6)),
            ("gain", Value::F64(20.0)),
            ("agc", Value::Bool(false)),
        ],
    );
    let schema = radio.schema().clone();
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start(w).expect("start");
    let quiet = capture(&mut r, 0.5, false);
    radio.poll(0.0, &mut Vec::new());
    {
        let f = radio.results().fields();
        let centre = f.get(&CENTRE_GIVEN).unwrap_or(0.0);
        let given = f.get(&RATE_GIVEN).unwrap_or(0.0);
        let locked = f.get(&LO_LOCKED);
        println!(
            "tuned: asked 940.000 MHz / {:.3} MS/s, device reports {:.3} MHz / {:.3} MS/s, LO locked {locked:?}",
            rate / 1e6,
            centre / 1e6,
            given / 1e6
        );
        assert!((centre - 940e6).abs() < 1.0, "centre read back as {centre}");
        assert!((given - rate).abs() < 1.0, "rate read back as {given}");
        assert_eq!(locked, Some(true), "the receive LO locks after tuning");
    }

    // A live retune to another frequency.
    let centre_id = schema.id("centre_hz").unwrap();
    Owner::apply(&mut radio, centre_id, &Value::Hz(915e6)).expect("retune");
    let moved = capture(&mut r, 0.3, false);
    radio.poll(0.0, &mut Vec::new());
    {
        let f = radio.results().fields();
        let centre = f.get(&CENTRE_GIVEN).unwrap_or(0.0);
        let locked = f.get(&LO_LOCKED);
        println!(
            "retuned: device reports {:.3} MHz, LO locked {locked:?}, {} samples after the retune",
            centre / 1e6,
            moved.samples
        );
        assert!((centre - 915e6).abs() < 1.0, "centre read back as {centre}");
        assert_eq!(locked, Some(true), "the receive LO locks after retuning");
    }

    // The gain: 50 dB more gain must lift the noise floor or the signal by tens of dB.
    let gain_id = schema.id("gain").unwrap();
    Owner::apply(&mut radio, gain_id, &Value::F64(70.0)).expect("raise the gain");
    let loud = capture(&mut r, 0.5, false);
    println!(
        "gain: 20 dB gives {:.1} dBFS, 70 dB gives {:.1} dBFS, difference {:.1} dB",
        quiet.dbfs(),
        loud.dbfs(),
        loud.dbfs() - quiet.dbfs()
    );
    assert!(
        loud.dbfs() - quiet.dbfs() > 20.0,
        "the gain change did not change the level: {:.1} dBFS at 20 dB, {:.1} dBFS at 70 dB",
        quiet.dbfs(),
        loud.dbfs()
    );

    // A rate change restarts the stream and the device reports the new rate.
    let rate_id = schema.id("rate").unwrap();
    Owner::apply(&mut radio, rate_id, &Value::Hz(5.76e6)).expect("change the rate");
    radio.poll(0.0, &mut Vec::new());
    radio.stop();
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start(w).expect("start at the new rate");
    let faster = capture(&mut r, 0.5, false);
    radio.poll(0.0, &mut Vec::new());
    {
        let f = radio.results().fields();
        let given = f.get(&RATE_GIVEN).unwrap_or(0.0);
        println!(
            "rate: device reports {:.3} MS/s after the change, {} samples in 0.5 s",
            given / 1e6,
            faster.samples
        );
        assert!((given - 5.76e6).abs() < 1.0, "rate read back as {given}");
        assert!(
            faster.samples as f64 >= 0.8 * 0.5 * 5.76e6,
            "only {} samples after the rate change",
            faster.samples
        );
    }
    radio.stop();
}

#[test]
#[ignore = "hardware: streams at the rates of the cell and meshcore stacks on a real USRP B2xx"]
fn rate_planning_at_5_76_msps_and_62_5_ksps() {
    for rate in [5.76e6, 62.5e3] {
        let kind = kind();
        let mut radio = open_rx(
            &kind,
            &[
                ("rate", Value::Hz(rate)),
                ("centre_hz", Value::Hz(869.618e6)),
                ("gain", Value::F64(40.0)),
                ("agc", Value::Bool(false)),
            ],
        );
        let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
        radio.start(w).expect("start");
        let seconds = 1.0;
        let c = capture(&mut r, seconds, false);
        radio.poll(0.0, &mut Vec::new());
        let f = radio.results().fields();
        let given = f.get(&RATE_GIVEN).unwrap_or(0.0);
        let locked = f.get(&LO_LOCKED);
        let slow = c.dbfs();
        println!(
            "PASS rate: asked {:.1} kS/s at 869.618 MHz, device {:.1} kS/s, {} samples ({:.1} % of asked) in 1 s, {:.1} dBFS, LO locked {locked:?}",
            rate / 1e3,
            given / 1e3,
            c.samples,
            c.samples as f64 / rate * 100.0,
            slow
        );
        assert!(
            (given - rate).abs() <= rate * 0.01,
            "rate read back as {given} for asked {rate}"
        );
        assert!(
            c.samples as f64 >= 0.9 * rate,
            "received {} samples of {rate:.0} asked",
            c.samples
        );
        assert_eq!(locked, Some(true), "the receive LO locks at {rate} S/s");
        radio.stop();
    }
}

#[test]
#[ignore = "hardware: reads the loss and counter fields of a real USRP B2xx"]
fn loss_counters_are_reported() {
    let kind = kind();
    let rate = 5.76e6;
    let mut radio = open_rx(
        &kind,
        &[
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(100e6)),
            ("gain", Value::F64(40.0)),
            ("agc", Value::Bool(false)),
        ],
    );
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start(w).expect("start");
    let seconds = 2.0;
    let c = capture(&mut r, seconds, false);
    radio.poll(0.0, &mut Vec::new());
    let first = {
        let f = radio.results().fields();
        (
            f.get(&DEVICE_OVERFLOWS).unwrap_or(0),
            f.get(&LOST_PACKETS).unwrap_or(0),
            f.get(&QUEUE_DROPS).unwrap_or(0),
            f.get(&RADIO_LOST).unwrap_or(0),
        )
    };
    // A second poll keeps the counters where they were when nothing was lost.
    radio.poll(0.0, &mut Vec::new());
    let second = {
        let f = radio.results().fields();
        (
            f.get(&DEVICE_OVERFLOWS).unwrap_or(0),
            f.get(&LOST_PACKETS).unwrap_or(0),
            f.get(&QUEUE_DROPS).unwrap_or(0),
            f.get(&RADIO_LOST).unwrap_or(0),
        )
    };
    let asked = seconds * rate;
    println!(
        "PASS loss counters: {} of {asked:.0} samples ({:.1} %), device overflows {}, lost packets {}, queue drops {}, radio lost {} (steady across polls: {})",
        c.samples,
        c.samples as f64 / asked * 100.0,
        first.0,
        first.1,
        first.2,
        first.3,
        first == second
    );
    assert_eq!(first, second, "the counters changed without a stream change");
    assert_eq!(first.3, 0, "the radio reported lost samples");
    assert!(first.1 == 0, "packets were lost in sequence gaps");
    assert_eq!(first.2, 0, "the host dropped receive buffers");
    assert!(
        c.samples as f64 >= 0.9 * asked,
        "received {} samples of {asked:.0} asked",
        c.samples
    );
    radio.stop();
}

/// Builds a complex tone at `hz` (of `rate`) of `seconds` with amplitude `amplitude`.
fn tone(hz: f64, rate: f64, seconds: f64, amplitude: f32) -> Vec<Complex32> {
    let n = (seconds * rate).round() as usize;
    (0..n)
        .map(|i| {
            let phi = 2.0 * std::f64::consts::PI * hz * i as f64 / rate;
            let (s, c) = phi.sin_cos();
            Complex32::new(amplitude * c as f32, amplitude * s as f32)
        })
        .collect()
}

/// Opens a radio, opens its transmitter at `centre` and `rate`, arms it and pushes `iq`, ending the burst.
fn transmit(radio: &mut OpenRadio, centre: f64, rate: f64, power_db: f64, iq: &[Complex32]) {
    let mut tx = radio.transmitter().expect("a transmitter");
    radio
        .tx_tune(centre, Some(rate))
        .expect("the transmit frequency fits");
    let power = radio.schema().id("tx_power").unwrap();
    Owner::apply(radio, power, &Value::F64(power_db)).expect("the transmit power fits");
    let values = radio.tx_values().expect("the transmit settings");
    tx.configure(&values).expect("configure the transmitter");
    let latency = tx.start_latency();
    assert!(
        latency >= Duration::from_millis(50),
        "the timed start lead is {latency:?}"
    );
    tx.arm().expect("arm the transmitter");
    assert_eq!(tx.state(), TxState::Armed);
    let mut pushed = 0usize;
    while pushed < iq.len() {
        let n = tx
            .push(&iq[pushed..], Duration::from_millis(500))
            .expect("push samples");
        assert!(n > 0, "the transmitter took no samples");
        pushed += n;
    }
    tx.flush().expect("end the burst");
    let t = Instant::now();
    assert!(tx.drain(Duration::from_secs(3)), "the burst did not drain");
    let took = t.elapsed();
    let stats = tx.stats();
    println!(
        "  transmit: pushed {pushed} samples at {:.1} MS/s, power {power_db} dB, lead {latency:?}, drained in {:?}, sent {}, buffers {}, padded {}, underruns {}",
        rate / 1e6,
        took,
        stats.sent,
        stats.buffers,
        stats.padded,
        stats.underruns
    );
    assert!(
        stats.sent >= pushed as u64,
        "the device was sent {} samples of {pushed} pushed",
        stats.sent
    );
    assert_eq!(stats.underruns, 0, "the burst underran");
    tx.disarm();
    assert_eq!(tx.state(), TxState::Disarmed);
}

#[test]
#[ignore = "hardware: transmits a timed burst from a real USRP B2xx (set SDRKIT_USRP_TX=1)"]
fn timed_tx_burst_is_acknowledged() {
    if !enabled("SDRKIT_USRP_TX") {
        println!("SKIP timed tx: set SDRKIT_USRP_TX=1 to transmit");
        return;
    }
    let kind = kind();
    let rate = 1e6;
    let centre = 100e6;
    let mut radio = open_rx(
        &kind,
        &[
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(centre)),
            ("gain", Value::F64(30.0)),
            ("agc", Value::Bool(false)),
        ],
    );
    let (w, _r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start(w).expect("start the receiver");
    let iq = tone(50e3, rate, 0.02, 0.5);
    transmit(&mut radio, centre, rate, -30.0, &iq);
    radio.poll(0.0, &mut Vec::new());
    let problem = radio.results().fields().get(&sdrkit_driver_core::PROBLEM).map(str::to_owned);
    println!("PASS timed tx: burst acknowledged, problem {problem:?}");
    assert!(
        problem.is_none(),
        "the transmitter reported a problem: {problem:?}"
    );
    radio.stop();
}

#[test]
#[ignore = "hardware: 100 MHz TX/RX loopback through an attenuator on a real USRP B2xx (set SDRKIT_USRP_TX=1 and SDRKIT_USRP_LOOPBACK=1)"]
fn tx_burst_loopback_at_100_mhz() {
    if !enabled("SDRKIT_USRP_TX") {
        println!("SKIP loopback: set SDRKIT_USRP_TX=1 and SDRKIT_USRP_LOOPBACK=1 with an attenuator from TX/RX to RX2");
        return;
    }
    if !enabled("SDRKIT_USRP_LOOPBACK") {
        println!("SKIP loopback: set SDRKIT_USRP_LOOPBACK=1 with an attenuator from TX/RX to RX2");
        return;
    }
    let kind = kind();
    let rate = 1e6;
    let centre = 100e6;
    let offset = 50e3;
    // The receive input RX2, which the attenuator feeds from the transmit port TX/RX. Both receivers stream so that the
    // transmitter runs full duplex (two receivers plus two transmit channels); with one receiver the board is half
    // duplex and pauses the receive stream while the burst plays.
    let mut radio = open_rx(
        &kind,
        &[
            ("receivers", Value::Choice(1)),
            ("rate", Value::Hz(rate)),
            ("centre_hz", Value::Hz(centre)),
            ("gain", Value::F64(30.0)),
            ("agc", Value::Bool(false)),
            ("antenna", Value::Choice(0)),
        ],
    );
    let (wa, mut ra) = ring(RING_CAPACITY, SampleType::Cs16);
    let (wb, _rb) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start_streams(vec![wa, wb]).expect("start the receivers");
    // Let the receiver settle before the burst.
    let _ = capture(&mut ra, 0.2, false);
    let iq = tone(offset, rate, 0.05, 0.5);
    transmit(&mut radio, centre, rate, -30.0, &iq);
    let c = capture(&mut ra, 0.5, true);
    radio.poll(0.0, &mut Vec::new());
    let ratio = c.tone_ratio(offset, rate, 500);
    let snr_db = 20.0 * ratio.max(1e-9).log10();
    println!(
        "PASS loopback: tone at {:.0} kHz found in {} received samples, {:.1} dBFS, tone {:.1} dB over the block RMS",
        offset / 1e3,
        c.iq.len(),
        c.dbfs(),
        snr_db
    );
    assert!(
        ratio > 0.1,
        "no tone at {:.0} kHz in the received samples ({snr_db:.1} dB over RMS); check the attenuator from TX/RX to RX2",
        offset / 1e3
    );
    radio.stop();
}
