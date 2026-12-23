//! A receive-only check of a real USRP B2xx: prints what the board is (product, revision, serial, FPGA and firmware
//! versions, USB speed, LO lock and sample alignment), receives for a few seconds at a centre frequency and rate, and
//! prints the samples received, their level and the loss counters. It never transmits.
//!
//! ```text
//! cargo run -p sdrkit-driver-usrp --example usrp_probe [-- <address> [<centre MHz> [<rate MS/s>]]]
//! ```
//!
//! `SDRKIT_USRP_IMAGES` names the folder with the firmware and bitstream (default
//! `/Users/tom/src/uhd/tmp/uhd-images` when it exists; otherwise the driver searches `$UHD_IMAGES_DIR` and the usual
//! UHD image folders). `SDRKIT_USRP_RECORD=<file>` saves the recorded USB exchange there.

use sdrkit_core::{Owner, Value, Values};
use sdrkit_driver_core::{ring, DriverKind, RING_CAPACITY};
use sdrkit_driver_usrp::{
    UsrpDriver, DEVICE_OVERFLOWS, FIRMWARE, FPGA, LOST_PACKETS, LO_LOCKED, PRODUCT,
    QUEUE_DROPS, REVISION, RX_ALIGNMENT, SERIAL, USB_SPEED,
};
use sdrkit_driver_usb::{platform_bus, RecordOptions, RecordingUsb};
use sdrkit_graph::stream::SampleType;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The bench images folder when the environment does not name one.
const BENCH_IMAGES: &str = "/Users/tom/src/uhd/tmp/uhd-images";

/// A sample rate of 5.76 MS/s and a centre of 100 MHz: a plain bench capture.
const CENTRE_HZ: f64 = 100e6;
const RATE_HZ: f64 = 5.76e6;
const SECONDS: f64 = 2.0;

fn main() {
    let address = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("SDRKIT_USRP_RADIO").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "usrp:".into());
    let centre = std::env::args()
        .nth(2)
        .and_then(|m| m.parse::<f64>().ok())
        .map_or(CENTRE_HZ, |m| m * 1e6);
    let rate = std::env::args()
        .nth(3)
        .and_then(|r| r.parse::<f64>().ok())
        .map_or(RATE_HZ, |r| r * 1e6);
    let rec = RecordingUsb::new(
        platform_bus(),
        RecordOptions {
            keep: 64,
            timing: true,
        },
    );
    let kind = DriverKind::new(Box::new(UsrpDriver::new(Arc::new(rec.clone()))));
    let schema = kind.schema().clone();
    let mut v = Values::defaults(&schema);
    for (key, value) in [
        ("images", Value::Text(images())),
        ("centre_hz", Value::Hz(centre)),
        ("rate", Value::Hz(rate)),
    ] {
        v.set(schema.id(key).expect("a setting of the driver"), &value)
            .expect("a valid value");
    }
    let code = match receive(&kind, &address, &v, centre, rate) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("usrp_probe: {e}");
            1
        }
    };
    match std::env::var("SDRKIT_USRP_RECORD").ok().filter(|s| !s.is_empty()) {
        Some(path) => match rec.save(std::path::Path::new(&path)) {
            Ok(()) => println!("recorded: {path}"),
            Err(e) => eprintln!("usrp_probe: {path}: {e}"),
        },
        None => println!("recorded: not saved (set SDRKIT_USRP_RECORD=<file>)"),
    }
    std::process::exit(code);
}

/// The images folder the probe uses: `SDRKIT_USRP_IMAGES`, else the bench folder when it exists, else empty for the
/// driver's own search.
fn images() -> String {
    std::env::var("SDRKIT_USRP_IMAGES")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::path::Path::new(BENCH_IMAGES)
                .is_dir()
                .then(|| BENCH_IMAGES.to_owned())
        })
        .unwrap_or_default()
}

/// Opens the radio at `address`, prints what it is, receives for [`SECONDS`] and prints the figures.
fn receive(kind: &DriverKind, address: &str, v: &Values, centre: f64, rate: f64) -> Result<(), String> {
    let mut radio = kind.open(address, v).map_err(|e| e.to_string())?;
    radio.poll(0.0, &mut Vec::new());
    print_fields(&radio);
    let (w, mut r) = ring(RING_CAPACITY, SampleType::Cs16);
    radio.start(w).map_err(|e| e.to_string())?;
    let t = Instant::now();
    let (mut bytes, mut sum_i, mut sum_q, mut power, mut peak) = (0u64, 0f64, 0f64, 0f64, 0f64);
    while t.elapsed().as_secs_f64() < SECONDS {
        r.wait(1, Duration::from_millis(50));
        r.read_with(1 << 16, |b| {
            bytes += b.len() as u64;
            for p in b.as_chunks::<4>().0 {
                let i = f64::from(i16::from_le_bytes([p[0], p[1]]));
                let q = f64::from(i16::from_le_bytes([p[2], p[3]]));
                sum_i += i;
                sum_q += q;
                power += i * i + q * q;
                peak = peak.max(i.abs()).max(q.abs());
            }
        });
    }
    let elapsed = t.elapsed().as_secs_f64();
    radio.poll(0.0, &mut Vec::new());
    print_fields(&radio);
    radio.stop();
    let n = (bytes / 4).max(1) as f64;
    let expected = elapsed * rate * 4.0;
    println!(
        "centre:   {:.3} MHz, asked {:.3} MS/s",
        centre / 1e6,
        rate / 1e6
    );
    println!(
        "samples:  {:.0} in {elapsed:.2} s ({:.1} % of the asked rate)",
        bytes as f64 / 4.0,
        bytes as f64 / expected.max(1.0) * 100.0
    );
    println!(
        "mean:     I {:+.1}, Q {:+.1} (of full scale 32768)",
        sum_i / n,
        sum_q / n
    );
    println!(
        "RMS:      {:.1} ({:.1} dBFS), peak {}",
        (power / n).sqrt(),
        10.0 * (power / n / (32768.0 * 32768.0)).max(1e-12).log10(),
        peak as i64
    );
    Ok(())
}

/// Prints the fields of the radio whose name is one of the driver's readings.
fn print_fields(radio: &sdrkit_driver_core::OpenRadio) {
    let r = radio.results();
    let f = r.fields();
    println!("product:  {}", f.get(&PRODUCT).unwrap_or(""));
    println!("revision: {}", f.get(&REVISION).unwrap_or(0));
    println!("serial:   {}", f.get(&SERIAL).unwrap_or(""));
    println!(
        "firmware: {} (FPGA {})",
        f.get(&FIRMWARE).unwrap_or(""),
        f.get(&FPGA).unwrap_or("")
    );
    println!("usb:      {}", f.get(&USB_SPEED).unwrap_or(""));
    println!("LO lock:  {:?}", f.get(&LO_LOCKED));
    if let Some(a) = f.get(&RX_ALIGNMENT) {
        println!("align:    {a}");
    }
    println!(
        "counters: overflows {}, lost packets {}, queue drops {}",
        f.get(&DEVICE_OVERFLOWS).unwrap_or(0),
        f.get(&LOST_PACKETS).unwrap_or(0),
        f.get(&QUEUE_DROPS).unwrap_or(0),
    );
}
