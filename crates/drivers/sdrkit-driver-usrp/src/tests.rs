//! Tests without hardware: the settings schema, capabilities, layout, the receive worker on a fake board, live
//! changes, restarts and the readings.

use crate::link::{Board, Facts, RxConfig, RxRead};
use crate::{
    UsrpDriver, UsrpSetting, ANTENNA, DC_REMOVAL, GAIN2, GAIN_MODE, GAIN_MODE2, IMAGES, READINGS,
    RECEIVERS,
};
use sdrkit_core::{Complex32, Owner, SettingSet, Value, Values};
use sdrkit_driver_core::form;
use sdrkit_driver_core::sample;
use sdrkit_driver_core::{
    own_id, ring, DriverError, DriverKind, Link, RadioSetting, Retuned, RingReader, Source,
    SourceDriver, StreamLayout,
};
use sdrkit_driver_usb::{FakeUsb, Speed, UsbBus, UsbError};
use sdrkit_graph::stream::SampleType;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use usrp_b2xx::{Channel, Direction, Error as DeviceError, GainMode as ChipGainMode, Identity, Product, RxBuffer, RxPort, RxStats};

use crate::link::{
    product_name, MAX_GAIN_DB, MAX_RATE_1CH_HZ, MAX_RATE_2CH_HZ, MIN_BW_HZ, MAX_BW_HZ, MIN_FREQ_HZ,
    MAX_FREQ_HZ, MIN_RATE_HZ,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn schema() -> Arc<sdrkit_core::Schema> {
    UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb))
        .descriptor()
        .decl()
        .schema()
        .clone()
}

fn values(set: &[(&str, Value)]) -> Values {
    let s = schema();
    let mut v = Values::defaults(&s);
    for (k, x) in set {
        let id = s.id(k).unwrap();
        v.set(id, x).unwrap();
    }
    v
}

fn fake_bus(product: Product, serial: &str) -> FakeUsb {
    let (vid, pid, name) = match product {
        Product::B210 => (0x3923, 0x7814, "B210"),
        Product::B200 => (0x2500, 0x0020, "B200"),
        Product::B200Mini => (0x2500, 0x0021, "B200mini"),
        Product::B205Mini => (0x2500, 0x0022, "B205mini"),
        Product::B206Mini => (0x2500, 0x0023, "B206mini"),
    };
    FakeUsb::from_text(&format!(
        "sdrkit-usb 1\ndevice 1 {vid:04x}:{pid:04x} bus=\"1\" ports=1 manufacturer=\"Ettus Research LLC\" product=\"USRP {name}\" serial=\"{serial}\" speed=super\n"
    ))
    .unwrap()
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Rate(f64),
    Freq(Channel, f64),
    Gain(Channel, f64),
    Mode(Channel, ChipGainMode),
    Bandwidth(Channel, f64),
    Port(Channel, RxPort),
    StartRx(Vec<Channel>),
}

enum Item {
    Buffer(RxBuffer),
    Overflow,
    Unplug,
}

struct FakeRxState {
    items: VecDeque<Item>,
    stats: RxStats,
}

struct FakeRx {
    state: Mutex<FakeRxState>,
    cv: Condvar,
}

impl FakeRx {
    fn new() -> Self {
        FakeRx {
            state: Mutex::new(FakeRxState {
                items: VecDeque::new(),
                stats: RxStats::default(),
            }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, item: Item) {
        lock(&self.state).items.push_back(item);
        self.cv.notify_all();
    }

    fn push_buffer(&self, channel: Channel, timestamp: Option<u64>, samples: Vec<Complex32>) {
        self.push(Item::Buffer(RxBuffer {
            channel,
            timestamp,
            samples,
        }));
    }

    fn push_overflow(&self) {
        lock(&self.state).stats.device_overflows += 1;
        self.push(Item::Overflow);
    }

    fn push_lost_packet(&self) {
        lock(&self.state).stats.lost_packets += 1;
        self.push(Item::Overflow);
    }

    fn set_queue_drops(&self, n: u64) {
        lock(&self.state).stats.queue_drops = n;
    }

    fn reset_stats(&self) {
        lock(&self.state).stats = RxStats::default();
    }

    fn stats(&self) -> RxStats {
        lock(&self.state).stats
    }
}

struct FakeReader {
    rx: Arc<FakeRx>,
    stopped: bool,
}

impl RxRead for FakeReader {
    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<RxBuffer>, DeviceError> {
        if self.stopped {
            return Err(DeviceError::StreamClosed);
        }
        let deadline = Instant::now() + timeout;
        let mut st = lock(&self.rx.state);
        loop {
            if self.stopped {
                return Err(DeviceError::StreamClosed);
            }
            if let Some(item) = st.items.pop_front() {
                return match item {
                    Item::Buffer(b) => Ok(Some(b)),
                    Item::Overflow => Err(DeviceError::Overflow),
                    Item::Unplug => Err(DeviceError::Usb(UsbError::Unplugged)),
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            st = self
                .rx
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn stats(&self) -> RxStats {
        self.rx.stats()
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

#[derive(Clone)]
struct FakeBoard {
    facts: Facts,
    state: Arc<Mutex<FakeState>>,
    rx: Arc<FakeRx>,
}

struct FakeState {
    calls: Vec<Call>,
    lo_locked: Option<bool>,
    alignment: Option<[(usize, u8); 2]>,
    ticks_per_sample: u32,
}

impl FakeBoard {
    fn new(product: Product, channels: usize, serial: &str) -> Self {
        FakeBoard {
            facts: Facts {
                identity: Identity {
                    product,
                    revision: 7,
                    serial: serial.into(),
                    name: "bench".into(),
                },
                fpga_version: (1, 2),
                firmware_version: (1, 0),
                speed: Speed::Super,
                channels,
            },
            state: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                lo_locked: Some(true),
                alignment: Some([(85, 0), (86, 1)]),
                ticks_per_sample: 1,
            })),
            rx: Arc::new(FakeRx::new()),
        }
    }

    fn b210() -> Self {
        Self::new(Product::B210, 2, "BADC10E")
    }

    fn b200() -> Self {
        Self::new(Product::B200, 1, "BADC10E")
    }

    fn calls(&self) -> Vec<Call> {
        lock(&self.state).calls.clone()
    }

    fn record(&self, call: Call) {
        lock(&self.state).calls.push(call);
    }

    fn rx(&self) -> Arc<FakeRx> {
        self.rx.clone()
    }

    fn with_lo_locked(self, locked: Option<bool>) -> Self {
        lock(&self.state).lo_locked = locked;
        self
    }
}

impl Board for FakeBoard {
    fn facts(&self) -> Facts {
        self.facts.clone()
    }

    fn set_sample_rate(&self, sps: f64) -> Result<(), DeviceError> {
        self.record(Call::Rate(sps));
        Ok(())
    }

    fn set_rx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.record(Call::Freq(ch, hz));
        Ok(())
    }

    fn set_rx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError> {
        self.record(Call::Gain(ch, db));
        Ok(())
    }

    fn set_rx_gain_mode(&self, ch: Channel, mode: ChipGainMode) -> Result<(), DeviceError> {
        self.record(Call::Mode(ch, mode));
        Ok(())
    }

    fn set_rx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.record(Call::Bandwidth(ch, hz));
        Ok(())
    }

    fn set_rx_port(&self, ch: Channel, port: RxPort) -> Result<(), DeviceError> {
        self.record(Call::Port(ch, port));
        Ok(())
    }

    fn lo_locked(&self, _direction: Direction) -> Result<bool, DeviceError> {
        match lock(&self.state).lo_locked {
            Some(v) => Ok(v),
            None => Err(DeviceError::Timeout("lo lock")),
        }
    }

    fn rx_alignment(&self) -> Option<[(usize, u8); 2]> {
        lock(&self.state).alignment
    }

    fn ticks_per_sample(&self) -> u32 {
        lock(&self.state).ticks_per_sample
    }

    fn start_rx(&self, ch: &[Channel]) -> Result<Box<dyn RxRead>, DeviceError> {
        self.record(Call::StartRx(ch.to_vec()));
        self.rx.reset_stats();
        Ok(Box::new(FakeReader {
            rx: self.rx.clone(),
            stopped: false,
        }))
    }
}

fn opener(board: FakeBoard) -> crate::BoardOpener {
    Arc::new(move |_, _| Ok(Arc::new(board.clone()) as Arc<dyn Board>))
}

fn open_source(bus: FakeUsb, board: FakeBoard, values: &Values) -> Box<dyn Source> {
    UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board))
        .open("usrp:", values)
        .unwrap()
}

fn read_bytes(r: &mut RingReader, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let end = Instant::now() + Duration::from_secs(5);
    while out.len() < n {
        assert!(
            Instant::now() < end,
            "only {} of {n} bytes arrived",
            out.len()
        );
        let want = (n - out.len()).div_ceil(4);
        if r.read_with(want, |b| out.extend_from_slice(b)) == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    out
}


fn read_iq(r: &mut RingReader, n: usize) -> Vec<Complex32> {
    let mut out = vec![Complex32::default(); n];
    let mut got = 0;
    let end = Instant::now() + Duration::from_secs(5);
    while got < n {
        assert!(Instant::now() < end, "only {got} of {n} samples arrived");
        let k = r.read_iq(&mut out[got..]);
        if k == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
        got += k;
    }
    out
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn cs16(samples: &[Complex32]) -> Vec<u8> {
    let mut out = Vec::new();
    sample::from_iq(SampleType::Cs16, samples, &mut out);
    out
}

#[test]
fn the_settings_schema_has_the_expected_keys_defaults_and_choices() {
    let s = schema();
    for key in [
        "centre_hz", "gain", "agc", "rate", "bandwidth", "rate_exact", "bias_tee", "images",
        "receivers", "antenna", "gainmode", "gain2", "gainmode2", "dc_removal",
    ] {
        assert!(s.id(key).is_ok(), "missing setting {key}");
    }
    let d = |key: &str| s.setting(s.id(key).unwrap()).unwrap().clone();
    let choices = |key: &str| -> Vec<String> {
        d(key)
            .field
            .choices
            .iter()
            .map(|c| c.key.to_string())
            .collect()
    };
    assert_eq!(d("images").default, Value::Text(String::new()));
    assert_eq!(d("receivers").default, Value::Choice(0));
    assert_eq!(choices("receivers"), ["one", "both", "interleaved"]);
    assert_eq!(d("antenna").default, Value::Choice(0));
    assert_eq!(choices("antenna"), ["rx2", "tx_rx"]);
    assert_eq!(d("gainmode").default, Value::Choice(0));
    assert_eq!(
        choices("gainmode"),
        ["manual", "slow_attack", "fast_attack", "hybrid"]
    );
    assert_eq!(d("gain2").default, Value::F64(-1.0));
    assert_eq!(d("gain2").field.key.as_ref(), "gain2");
    assert_eq!(d("gain2").field.unit.as_ref(), "dB");
    assert_eq!(d("gainmode2").default, Value::Choice(0));
    assert_eq!(
        choices("gainmode2"),
        ["follow", "manual", "slow_attack", "fast_attack", "hybrid"]
    );
    assert_eq!(d("dc_removal").default, Value::Bool(true));
    assert_eq!(d("dc_removal").field.key.as_ref(), "dc_removal");
    // The selections have their sections in the standard order.
    let problems = form::check(&s);
    assert!(problems.is_empty(), "{problems:?}");
    // The descriptor lists the addresses, streams and readings.
    let driver = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb));
    let desc = driver.descriptor();
    assert_eq!(desc.key, "usrp");
    assert_eq!(desc.opens, sdrkit_driver_core::Opens::Once);
    assert!(desc.addresses.iter().any(|a| a.starts_with("usrp:")));
    assert!(desc.addresses.iter().any(|a| a.starts_with("usb:usrp:")));
    assert_eq!(desc.produces[0].sample, SampleType::Cs16);
    assert_eq!(desc.accepts[0].sample, SampleType::Cf32);
    assert!(READINGS.iter().any(|f| f.key() == "rx_alignment"));
    assert_eq!(UsrpSetting::SETTINGS.len(), 7);
}

#[test]
fn capabilities_follow_the_open_board_and_layout_follows_the_receivers() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    let kind = DriverKind::new(Box::new(driver));
    let v = values(&[("receivers", Value::Choice(0))]);
    let mut radio = kind.open("usrp:", &v).unwrap();
    let caps = radio.capabilities().clone();
    assert!(caps.name.contains("B210"), "{}", caps.name);
    assert_eq!(caps.min_freq_hz, MIN_FREQ_HZ);
    assert_eq!(caps.max_freq_hz, MAX_FREQ_HZ);
    assert_eq!(caps.rates.min_hz, MIN_RATE_HZ);
    assert_eq!(caps.rates.max_hz, MAX_RATE_1CH_HZ);
    assert_eq!(caps.gain_db, Some((0.0, MAX_GAIN_DB, 1.0)));
    assert_eq!(caps.bandwidth_hz, Some((MIN_BW_HZ, MAX_BW_HZ)));
    assert!(caps.has_agc && !caps.has_bias_tee && caps.realtime);
    assert!(caps.transmit.is_none());
    assert_eq!(radio.sample_type(), SampleType::Cs16);
    assert_eq!(radio.layout(), StreamLayout::Single);
    radio.stop();

    // Both receivers give two rings and halve the top rate.
    let board = FakeBoard::b210();
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    let kind = DriverKind::new(Box::new(driver));
    let v = values(&[("receivers", Value::Choice(1))]);
    let radio = kind.open("usrp:", &v).unwrap();
    assert_eq!(radio.layout(), StreamLayout::Separate(2));
    assert_eq!(radio.capabilities().rates.max_hz, MAX_RATE_2CH_HZ);
    drop(radio);

    // Interleaved is one ring of both receivers.
    let board = FakeBoard::b210();
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    let kind = DriverKind::new(Box::new(driver));
    let v = values(&[("receivers", Value::Choice(2))]);
    let radio = kind.open("usrp:", &v).unwrap();
    assert_eq!(radio.layout(), StreamLayout::Interleaved(2));
    drop(radio);

    // A one-channel board refuses a two-channel layout.
    let board = FakeBoard::b200();
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    let kind = DriverKind::new(Box::new(driver));
    for choice in [1u16, 2] {
        let v = values(&[("receivers", Value::Choice(choice))]);
        let e = kind.open("usrp:", &v).err().unwrap();
        assert!(
            matches!(e, DriverError::Refused { id } if id == own_id(UsrpSetting::Receivers)),
            "{e:?}"
        );
    }
}

#[test]
fn single_receive_writes_cs16_converted_samples() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let samples: Vec<Complex32> = vec![
        Complex32::new(0.0, 0.0),
        Complex32::new(0.5, -0.5),
        Complex32::new(1.0, -1.0),
        Complex32::new(2.0, -2.0),
        Complex32::new(-0.5, 0.25),
        Complex32::new(-1.5, 1.5),
    ];
    rx.push_buffer(Channel::A, Some(100), samples.clone());
    let v = values(&[
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(433.92e6)),
        ("gain", Value::F64(35.0)),
        ("bandwidth", Value::Hz(500e3)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    assert_eq!(src.layout(), StreamLayout::Single);
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    let started = src.start(w).unwrap();
    assert_eq!(started.rate_hz, 1e6);
    assert_eq!(started.centre_hz, 433.92e6);
    let want = cs16(&samples);
    assert_eq!(read_bytes(&mut r, want.len()), want);
    let calls = board.calls();
    assert!(calls.contains(&Call::Rate(1e6)), "{calls:?}");
    assert!(calls.contains(&Call::Freq(Channel::A, 433.92e6)), "{calls:?}");
    assert!(calls.contains(&Call::Bandwidth(Channel::A, 500e3)), "{calls:?}");
    assert!(calls.contains(&Call::Port(Channel::A, RxPort::Rx2)), "{calls:?}");
    assert!(calls.contains(&Call::Mode(Channel::A, ChipGainMode::Manual)), "{calls:?}");
    assert!(calls.contains(&Call::Gain(Channel::A, 35.0)), "{calls:?}");
    assert!(calls.contains(&Call::StartRx(vec![Channel::A])), "{calls:?}");
    assert!(!calls.iter().any(|c| matches!(c, Call::Gain(Channel::B, _) | Call::Mode(Channel::B, _) | Call::StartRx(_) if matches!(c, Call::StartRx(ch) if ch.contains(&Channel::B)))), "{calls:?}");
    src.stop();
    assert_eq!(src.link(), Link::Stopped);
}

#[test]
fn separate_layout_writes_each_channel_to_its_own_ring() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let a: Vec<Complex32> = (0..8).map(|k| Complex32::new(k as f32 / 8.0, -0.25)).collect();
    let b: Vec<Complex32> = (0..8).map(|k| Complex32::new(-0.5, k as f32 / 16.0)).collect();
    rx.push_buffer(Channel::A, Some(0), a.clone());
    rx.push_buffer(Channel::B, Some(0), b.clone());
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(915e6)),
        ("gain", Value::F64(30.0)),
        ("gain2", Value::F64(42.0)),
        ("gainmode", Value::Choice(2)),
        ("gainmode2", Value::Choice(2)),
        ("antenna", Value::Choice(1)),
        ("bandwidth", Value::Hz(0.0)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    assert_eq!(src.layout(), StreamLayout::Separate(2));
    let calls = board.calls();
    assert!(calls.contains(&Call::Mode(Channel::A, ChipGainMode::FastAgc)), "{calls:?}");
    assert!(calls.contains(&Call::Mode(Channel::B, ChipGainMode::SlowAgc)), "{calls:?}");
    assert!(calls.contains(&Call::Gain(Channel::A, 30.0)), "{calls:?}");
    assert!(calls.contains(&Call::Gain(Channel::B, 42.0)), "{calls:?}");
    assert!(calls.contains(&Call::Port(Channel::A, RxPort::TxRx)), "{calls:?}");
    // A zero bandwidth setting uses the rate as the filter width.
    assert!(calls.contains(&Call::Bandwidth(Channel::A, 2e6)), "{calls:?}");
    let (w1, mut r1) = ring(1 << 22, SampleType::Cs16);
    let (w2, mut r2) = ring(1 << 22, SampleType::Cs16);
    assert!(src.start_streams(vec![]).is_err());
    let too_many = vec![
        ring(16, SampleType::Cs16).0,
        ring(16, SampleType::Cs16).0,
        ring(16, SampleType::Cs16).0,
    ];
    assert!(src.start_streams(too_many).is_err());
    let started = src.start_streams(vec![w1, w2]).unwrap();
    assert_eq!(started.rate_hz, 2e6);
    assert_eq!(read_bytes(&mut r1, cs16(&a).len()), cs16(&a));
    assert_eq!(read_bytes(&mut r2, cs16(&b).len()), cs16(&b));
    assert!(board.calls().contains(&Call::StartRx(vec![Channel::A, Channel::B])));
    src.stop();
}

#[test]
fn two_channel_gains_and_modes_follow_channel_one_by_default() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("gain", Value::F64(45.0)),
        ("gainmode", Value::Choice(1)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let calls = board.calls();
    assert!(calls.contains(&Call::Gain(Channel::A, 45.0)), "{calls:?}");
    assert!(calls.contains(&Call::Gain(Channel::B, 45.0)), "{calls:?}");
    assert!(calls.contains(&Call::Mode(Channel::A, ChipGainMode::SlowAgc)), "{calls:?}");
    assert!(calls.contains(&Call::Mode(Channel::B, ChipGainMode::SlowAgc)), "{calls:?}");
    let (w1, _r1) = ring(64, SampleType::Cs16);
    let (w2, _r2) = ring(64, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    src.stop();
}

#[test]
fn interleaved_layout_pairs_channel_buffers_in_order() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let a = vec![Complex32::new(0.25, -0.25), Complex32::new(0.5, -0.5)];
    let b = vec![Complex32::new(-0.25, 0.25), Complex32::new(-0.5, 0.5)];
    // B arrives first, A second, both at the same device time.
    rx.push_buffer(Channel::B, Some(100), b.clone());
    rx.push_buffer(Channel::A, Some(100), a.clone());
    let v = values(&[
        ("receivers", Value::Choice(2)),
        ("rate", Value::Hz(2e6)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    assert_eq!(src.layout(), StreamLayout::Interleaved(2));
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    let started = src.start(w).unwrap();
    // The ring carries both receivers: twice the rate of each.
    assert_eq!(started.rate_hz, 4e6);
    let pairs = vec![a[0], b[0], a[1], b[1]];
    let want = cs16(&pairs);
    assert_eq!(read_bytes(&mut r, want.len()), want);
    assert!(board.calls().contains(&Call::StartRx(vec![Channel::A, Channel::B])));
    src.stop();
}

#[test]
fn live_apply_retunes_gain_bandwidth_antenna_and_dc_without_restart() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let base = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
        ("gain2", Value::F64(40.0)),
        ("gainmode", Value::Choice(0)),
        ("gainmode2", Value::Choice(0)),
        ("antenna", Value::Choice(0)),
        ("bandwidth", Value::Hz(1e6)),
        ("dc_removal", Value::Bool(true)),
    ]);
    let mut src = open_source(bus, board.clone(), &base);
    let (w1, _r1) = ring(64, SampleType::Cs16);
    let (w2, _r2) = ring(64, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    let before = board.calls().len();
    let next = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(915e6)),
        ("gain", Value::F64(55.0)),
        ("gain2", Value::F64(60.0)),
        ("gainmode", Value::Choice(1)),
        ("gainmode2", Value::Choice(3)),
        ("antenna", Value::Choice(1)),
        ("bandwidth", Value::Hz(2e6)),
        ("dc_removal", Value::Bool(false)),
    ]);
    let r = src.apply(&next).unwrap();
    match r {
        Retuned::Live(s) => {
            assert_eq!(s.rate_hz, 1e6);
            assert_eq!(s.centre_hz, 915e6);
        }
        other => panic!("expected live retune, got {other:?}"),
    }
    let new_calls = &board.calls()[before..];
    assert!(new_calls.contains(&Call::Freq(Channel::A, 915e6)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Bandwidth(Channel::A, 2e6)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Port(Channel::A, RxPort::TxRx)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Mode(Channel::A, ChipGainMode::SlowAgc)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Gain(Channel::A, 55.0)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Mode(Channel::B, ChipGainMode::FastAgc)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Gain(Channel::B, 60.0)), "{new_calls:?}");
    assert!(!new_calls.iter().any(|c| matches!(c, Call::Rate(_))), "{new_calls:?}");
    // A one-receiver layout ignores channel B settings on a live change.
    let singles = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
    ]);
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let mut src = open_source(bus, board.clone(), &singles);
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    let before = board.calls().len();
    let updated = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
        ("gain2", Value::F64(12.0)),
        ("gainmode2", Value::Choice(2)),
    ]);
    assert!(matches!(src.apply(&updated), Ok(Retuned::Live(_))));
    let new_calls = &board.calls()[before..];
    assert!(!new_calls.iter().any(|c| matches!(c, Call::Gain(Channel::B, _) | Call::Mode(Channel::B, _))), "{new_calls:?}");
    src.stop();
}

#[test]
fn rate_receivers_and_images_changes_need_a_restart() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let base = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
    ]);
    let driver = UsrpDriver::with_opener(
        Arc::new(bus) as Arc<dyn UsbBus>,
        opener(board.clone()),
    );
    let mut src = driver.open("usrp:", &base).unwrap();
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();

    // A rate change asks for a restart and sends nothing yet.
    let faster = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
    ]);
    assert_eq!(src.apply(&faster).unwrap(), Retuned::NeedsRestart);
    assert!(!board.calls().iter().any(|c| matches!(c, Call::Rate(r) if (*r - 2e6).abs() < 1.0)));

    // Stopping and starting again opens with the new rate.
    src.stop();
    let opens_before = board.calls().iter().filter(|c| matches!(c, Call::StartRx(_))).count();
    let (w, _r) = ring(64, SampleType::Cs16);
    let started = src.start(w).unwrap();
    assert_eq!(started.rate_hz, 2e6);
    assert!(board.calls().contains(&Call::Rate(2e6)), "{:?}", board.calls());
    assert_eq!(board.calls().iter().filter(|c| matches!(c, Call::StartRx(_))).count(), opens_before + 1);
    // A later live change is live again, not a restart caused by the old rate.
    let before = board.calls().len();
    let live = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(40.0)),
    ]);
    assert!(matches!(src.apply(&live), Ok(Retuned::Live(_))));
    assert_eq!(board.calls()[before..], [Call::Gain(Channel::A, 40.0)]);

    // A receivers change needs a restart and updates the layout for the next start.
    let both = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(40.0)),
    ]);
    assert_eq!(src.apply(&both).unwrap(), Retuned::NeedsRestart);
    assert_eq!(src.layout(), StreamLayout::Separate(2));
    src.stop();
    let (w1, _r1) = ring(64, SampleType::Cs16);
    let (w2, _r2) = ring(64, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    assert!(board.calls().contains(&Call::StartRx(vec![Channel::A, Channel::B])));

    // An images change needs a restart too.
    let new_images = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(40.0)),
        ("images", Value::Text("/tmp/usrp-images".into())),
    ]);
    assert_eq!(src.apply(&new_images).unwrap(), Retuned::NeedsRestart);
    src.stop();
}

#[test]
fn poll_publishes_device_facts_and_counters_and_state() {
    let board = FakeBoard::b210();
    let board = board.with_lo_locked(Some(true));
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board.clone()));
    let kind = DriverKind::new(Box::new(driver));
    let v = values(&[("rate", Value::Hz(1e6)), ("centre_hz", Value::Hz(100e6))]);
    let mut radio = kind.open("usrp:", &v).unwrap();
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    radio.start(w).unwrap();
    rx.push_overflow();
    rx.push_lost_packet();
    rx.set_queue_drops(3);
    let samples = vec![Complex32::new(0.125, -0.125)];
    rx.push_buffer(Channel::A, Some(100), samples.clone());
    rx.push_buffer(Channel::A, None, vec![Complex32::new(0.25, 0.25)]);
    // Wait until both buffers reached the ring.
    let _ = read_bytes(&mut r, 2 * cs16(&samples).len());
    let mut events = Vec::new();
    radio.poll(10.0, &mut events);
    let f = radio.results().fields();
    assert_eq!(f.get(&crate::PRODUCT), Some(product_name(Product::B210)));
    assert_eq!(f.get(&crate::REVISION), Some(7));
    assert_eq!(f.get(&crate::SERIAL), Some("BADC10E"));
    assert_eq!(f.get(&crate::FPGA), Some("1.2"));
    assert_eq!(f.get(&crate::FIRMWARE), Some("1.0"));
    assert_eq!(f.get(&crate::USB_SPEED), Some(crate::link::speed_text(Speed::Super)));
    assert_eq!(f.get(&crate::LO_LOCKED), Some(true));
    let align = f.get(&crate::RX_ALIGNMENT).unwrap_or_default();
    assert!(align.contains("85") && align.contains("86") && align.contains("delay"), "{align}");
    assert_eq!(f.get(&crate::DEVICE_OVERFLOWS), Some(1));
    assert_eq!(f.get(&crate::LOST_PACKETS), Some(1));
    assert_eq!(f.get(&crate::QUEUE_DROPS), Some(3));
    assert_eq!(
        f.get(&sdrkit_driver_core::STATE),
        Some(Link::Up),
        "{:?}",
        f.get(&sdrkit_driver_core::STATE)
    );
    // A missing lock report leaves the reading empty rather than failing.
    assert!(radio.capabilities().transmit.is_none());
    radio.stop();
}

#[test]
fn bad_settings_are_refused_without_panics() {
    let bus = fake_bus(Product::B210, "BADC10E");
    let cases: Vec<(Vec<(&str, Value)>, SettingExpect)> = vec![
        (vec![("centre_hz", Value::Hz(10e6))], SettingExpect::Standard(RadioSetting::Centre)),
        (vec![("centre_hz", Value::Hz(7e9))], SettingExpect::Standard(RadioSetting::Centre)),
        (vec![("rate", Value::Hz(1000.0))], SettingExpect::Standard(RadioSetting::Rate)),
        (
            vec![("receivers", Value::Choice(1)), ("rate", Value::Hz(40e6))],
            SettingExpect::Standard(RadioSetting::Rate),
        ),
        (vec![("gain", Value::F64(-5.0))], SettingExpect::Standard(RadioSetting::Gain)),
        (vec![("gain", Value::F64(80.0))], SettingExpect::Standard(RadioSetting::Gain)),
        (vec![("bandwidth", Value::Hz(100e3))], SettingExpect::Standard(RadioSetting::Bandwidth)),
        (vec![("bandwidth", Value::Hz(60e6))], SettingExpect::Standard(RadioSetting::Bandwidth)),
    ];
    for (set, expect) in cases {
        let board = FakeBoard::b210();
        let driver = UsrpDriver::with_opener(
            Arc::new(bus.clone()) as Arc<dyn UsbBus>,
            opener(board),
        );
        let v = values(&set);
        let e = driver.open("usrp:", &v).err().expect("refused setting");
        match (e, expect) {
            (DriverError::Refused { id }, SettingExpect::Standard(s)) => {
                assert_eq!(id, s.id(), "case {set:?}");
            }            (e, _) => panic!("unexpected error {e:?} for {set:?}"),
        }
    }
    // One-channel board refusing two receivers.
    let board = FakeBoard::b200();
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    let v = values(&[("receivers", Value::Choice(1))]);
    let e = driver.open("usrp:", &v).err().unwrap();
    assert!(matches!(e, DriverError::Refused { id } if id == own_id(UsrpSetting::Receivers)), "{e:?}");
    // An address that is not ours.
    let board = FakeBoard::b210();
    let driver = UsrpDriver::with_opener(Arc::new(bus.clone()) as Arc<dyn UsbBus>, opener(board));
    assert_eq!(driver.open("bad address", &values(&[])).err(), Some(DriverError::Address));
    // A serial that is not attached.
    let board = FakeBoard::b210();
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board));
    let e = driver.open("usrp:NOPE", &values(&[])).err().unwrap();
    assert!(matches!(
        e,
        DriverError::Unavailable { why: sdrkit_driver_core::Unavailable::NotFound }
    ), "{e:?}");
}

enum SettingExpect {
    Standard(RadioSetting),
}

#[test]
fn an_unplug_takes_the_link_away() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[("rate", Value::Hz(1e6))]);
    let mut src = open_source(bus, board, &v);
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    assert_eq!(src.link(), Link::Up);
    rx.push(Item::Unplug);
    wait_for("the link to go away", || src.link() == Link::Away);
    src.stop();
}

#[test]
fn hybrid_gain_mode_maps_to_the_crate() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[("gainmode", Value::Choice(3))]);
    let mut src = open_source(bus, board.clone(), &v);
    assert!(board.calls().contains(&Call::Mode(Channel::A, ChipGainMode::Hybrid)));
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    src.stop();
}

#[test]
fn dc_removal_is_in_the_schema_and_the_open_schema_keeps_standard_form() {
    let s = schema();
    let id = s.id("dc_removal").unwrap();
    assert_eq!(id, own_id(UsrpSetting::DcRemoval));
    let v = values(&[("dc_removal", Value::Bool(false))]);
    assert!(!v.get(&DC_REMOVAL));
    assert_eq!(v.get(&GAIN_MODE), crate::GainMode::Manual);
    assert_eq!(v.get(&GAIN2), -1.0);
    assert_eq!(v.get(&GAIN_MODE2), crate::GainMode2::Follow);
    assert_eq!(v.get(&RECEIVERS), crate::Receivers::One);
    assert_eq!(v.get(&ANTENNA), crate::Antenna::Rx2);
    assert_eq!(v.get(&IMAGES), "");
    // The receiver setting is declared restart; the images setting too.
    assert!(s.setting(s.id("receivers").unwrap()).unwrap().restart);
    assert!(s.setting(s.id("images").unwrap()).unwrap().restart);
}

#[test]
fn rx_config_refuses_invalid_values_directly() {
    let facts = Facts {
        identity: Identity {
            product: Product::B210,
            revision: 1,
            serial: "BADC10E".into(),
            name: String::new(),
        },
        fpga_version: (1, 0),
        firmware_version: (1, 0),
        speed: Speed::Super,
        channels: 2,
    };
    let v = values(&[("rate", Value::Hz(5e6))]);
    let cfg = RxConfig::from_values(&v, &facts).unwrap();
    assert_eq!(cfg.rate, 5e6);
    assert_eq!(cfg.bandwidth, 5e6);
    // The default auto rate is 1 MS/s when rate is 0.
    let v = values(&[]);
    let cfg = RxConfig::from_values(&v, &facts).unwrap();
    assert_eq!(cfg.rate, 1e6);
    assert_eq!(cfg.gain, 30.0);
    assert_eq!(cfg.gain2, 30.0);
    assert_eq!(cfg.receivers, crate::Receivers::One);
}

#[test]
fn a_gap_after_an_overflow_is_marked_and_counted_as_radio_loss() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[("rate", Value::Hz(1e6))]);
    let mut src = open_source(bus, board, &v);
    let (w, mut r) = ring(1 << 20, SampleType::Cs16);
    src.start(w).unwrap();
    let first = vec![Complex32::new(0.25, 0.25); 4];
    let after = vec![Complex32::new(-0.25, -0.25); 4];
    rx.push_buffer(Channel::A, Some(100), first.clone());
    rx.push_overflow();
    // 14 ticks after the first buffer (4 samples at one tick each): 10 samples missing.
    rx.push_buffer(Channel::A, Some(114), after.clone());
    let want = [cs16(&first), cs16(&after)].concat();
    wait_for("both buffers", || r.available() >= 8);
    let gaps = r.take_gaps(8);
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].lost, 10, "{gaps:?}");
    assert_eq!(gaps[0].at, 4, "{gaps:?}");
    assert_eq!(read_bytes(&mut r, want.len()), want);
    let loss = src.loss().unwrap();
    assert_eq!(loss.radio_lost, 10, "{loss:?}");
    assert!(loss.radio_events >= 1, "{loss:?}");
    src.stop();
}

#[test]
fn a_gap_is_marked_in_both_separate_rings_and_counted_once() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
    ]);
    let mut src = open_source(bus, board, &v);
    let (w1, mut r1) = ring(1 << 20, SampleType::Cs16);
    let (w2, mut r2) = ring(1 << 20, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    let a1 = vec![Complex32::new(0.25, 0.25); 4];
    let b1 = vec![Complex32::new(-0.25, 0.25); 4];
    let a2 = vec![Complex32::new(0.125, 0.125); 4];
    let b2 = vec![Complex32::new(-0.125, 0.125); 4];
    rx.push_buffer(Channel::A, Some(200), a1.clone());
    rx.push_buffer(Channel::B, Some(200), b1.clone());
    rx.push_overflow();
    rx.push_buffer(Channel::A, Some(214), a2.clone());
    rx.push_buffer(Channel::B, Some(214), b2.clone());
    wait_for("both buffers in both rings", || r1.available() >= 8 && r2.available() >= 8);
    let g1 = r1.take_gaps(8);
    let g2 = r2.take_gaps(8);
    assert_eq!(g1.len(), 1, "{g1:?}");
    assert_eq!(g2.len(), 1, "{g2:?}");
    assert_eq!(g1[0].lost, 10, "{g1:?}");
    assert_eq!(g2[0].lost, 10, "{g2:?}");
    assert_eq!(g1[0].at, 4, "{g1:?}");
    assert_eq!(g2[0].at, 4, "{g2:?}");
    assert_eq!(read_bytes(&mut r1, 32), [cs16(&a1), cs16(&a2)].concat());
    assert_eq!(read_bytes(&mut r2, 32), [cs16(&b1), cs16(&b2)].concat());
    assert_eq!(src.loss().unwrap().radio_lost, 10);
    src.stop();
}

#[test]
fn live_dc_removal_toggles_the_ring_reader() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let off = values(&[
        ("rate", Value::Hz(1e6)),
        ("dc_removal", Value::Bool(false)),
    ]);
    let mut src = open_source(bus, board, &off);
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    src.start(w).unwrap();
    let level = vec![Complex32::new(0.25, -0.125); 4096];
    rx.push_buffer(Channel::A, Some(0), level.clone());
    let out = read_iq(&mut r, level.len());
    for x in &out {
        assert!((x.re - 0.25).abs() < 1e-4 && (x.im + 0.125).abs() < 1e-4, "{x}");
    }
    // Turn DC removal on while streaming: the next block sets the estimate and loses the offset.
    let on = values(&[
        ("rate", Value::Hz(1e6)),
        ("dc_removal", Value::Bool(true)),
    ]);
    assert!(matches!(src.apply(&on), Ok(Retuned::Live(_))));
    rx.push_buffer(Channel::A, Some(4096), level.clone());
    let out = read_iq(&mut r, level.len());
    for x in &out {
        assert!(x.norm() < 1e-3, "{x}");
    }
    src.stop();
}

#[test]
fn both_separate_rings_remove_dc_by_default() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
    ]);
    let mut src = open_source(bus, board, &v);
    let (w1, mut r1) = ring(1 << 22, SampleType::Cs16);
    let (w2, mut r2) = ring(1 << 22, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    let a = vec![Complex32::new(0.25, -0.125); 4096];
    let b = vec![Complex32::new(-0.25, 0.125); 4096];
    rx.push_buffer(Channel::A, Some(0), a);
    rx.push_buffer(Channel::B, Some(0), b);
    let out_a = read_iq(&mut r1, 4096);
    let out_b = read_iq(&mut r2, 4096);
    for x in out_a.iter().chain(out_b.iter()) {
        assert!(x.norm() < 1e-3, "{x}");
    }
    src.stop();
}
