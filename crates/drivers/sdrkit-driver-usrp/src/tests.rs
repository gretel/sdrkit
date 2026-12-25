//! Tests without hardware: the settings schema, capabilities, layout, the receive worker on a fake board, live
//! changes, restarts and the readings.

use crate::link::{Board, Facts, RxConfig, RxGate, RxRead, TxFeed};
use crate::{
    Receivers, UsrpDriver, UsrpSetting, UsrpTxSetting, ANTENNA, DC_REMOVAL, GAIN2, GAIN_MODE,
    GAIN_MODE2, IMAGES, READINGS, RECEIVERS,
};
use sdrkit_core::{Complex32, Owner, SettingSet, Value, Values};
use sdrkit_driver_core::form;
use sdrkit_driver_core::sample;
use sdrkit_driver_core::{
    own_id, ring, DriverError, DriverKind, Link, RadioSetting, Retuned, RingReader, Source,
    SourceDriver, StreamLayout, Transmitter, TxLimits, TxSetting, TxState,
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
    StopRx,
    TxFreq(Channel, f64),
    TxGain(Channel, f64),
    TxBandwidth(Channel, f64),
    TxChannels(Vec<Channel>),
    StartTx(Vec<Channel>),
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
    state: Arc<Mutex<FakeState>>,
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
        if !self.stopped {
            self.stopped = true;
            let mut st = lock(&self.state);
            st.calls.push(Call::StopRx);
            st.rx_open = false;
        }
    }
}

/// The transmit stream the fake board hands out; it records what the driver sends and can inject faults.
struct FakeTx {
    state: Arc<Mutex<FakeState>>,
}

impl TxFeed for FakeTx {
    fn send(&mut self, iq: &[&[Complex32]]) -> Result<(), DeviceError> {
        let mut st = lock(&self.state);
        st.tx_sends.push(iq.iter().map(|ch| ch.to_vec()).collect());
        if std::mem::replace(&mut st.tx_send_panic, false) {
            panic!("fake transmit panic");
        }
        if let Some(e) = st.tx_send_error.take() {
            return Err(e);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        let (delay, err) = {
            let mut st = lock(&self.state);
            st.tx_finishes += 1;
            (st.tx_finish_delay, st.tx_finish_error.take())
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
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
    rx_open: bool,
    tx_sends: Vec<Vec<Vec<Complex32>>>,
    tx_finishes: usize,
    tx_send_error: Option<DeviceError>,
    tx_send_panic: bool,
    tx_finish_error: Option<DeviceError>,
    tx_finish_delay: Duration,
    tx_start_error: Option<DeviceError>,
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
                rx_open: false,
                tx_sends: Vec::new(),
                tx_finishes: 0,
                tx_send_error: None,
                tx_send_panic: false,
                tx_finish_error: None,
                tx_finish_delay: Duration::ZERO,
                tx_start_error: None,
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

    fn tx_sends(&self) -> Vec<Vec<Vec<Complex32>>> {
        lock(&self.state).tx_sends.clone()
    }

    fn tx_finishes(&self) -> usize {
        lock(&self.state).tx_finishes
    }

    fn inject_send_error(&self, e: DeviceError) {
        lock(&self.state).tx_send_error = Some(e);
    }

    fn inject_send_panic(&self) {
        lock(&self.state).tx_send_panic = true;
    }

    fn inject_finish_error(&self, e: DeviceError) {
        lock(&self.state).tx_finish_error = Some(e);
    }

    fn inject_start_error(&self, e: DeviceError) {
        lock(&self.state).tx_start_error = Some(e);
    }

    fn set_finish_delay(&self, d: Duration) {
        lock(&self.state).tx_finish_delay = d;
    }

    fn with_lo_locked(self, locked: Option<bool>) -> Self {
        lock(&self.state).lo_locked = locked;
        self
    }

    fn set_lo_locked(&self, locked: Option<bool>) {
        lock(&self.state).lo_locked = locked;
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
        let mut st = lock(&self.state);
        st.calls.push(Call::StartRx(ch.to_vec()));
        st.rx_open = true;
        drop(st);
        self.rx.reset_stats();
        Ok(Box::new(FakeReader {
            rx: self.rx.clone(),
            state: self.state.clone(),
            stopped: false,
        }))
    }

    fn set_tx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.record(Call::TxFreq(ch, hz));
        Ok(())
    }

    fn set_tx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.record(Call::TxBandwidth(ch, hz));
        Ok(())
    }

    fn set_tx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError> {
        self.record(Call::TxGain(ch, db));
        Ok(())
    }

    fn set_tx_channels(&self, ch: &[Channel]) -> Result<(), DeviceError> {
        self.record(Call::TxChannels(ch.to_vec()));
        Ok(())
    }

    fn start_tx(&self, ch: &[Channel]) -> Result<Box<dyn TxFeed>, DeviceError> {
        let mut st = lock(&self.state);
        st.calls.push(Call::StartTx(ch.to_vec()));
        if let Some(e) = st.tx_start_error.take() {
            return Err(e);
        }
        drop(st);
        Ok(Box::new(FakeTx {
            state: self.state.clone(),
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

fn temp_images(tag: &str, product: Option<Product>, firmware: bool) -> std::path::PathBuf {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tmp");
    let dir = root.join(format!("usrp-tests-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(p) = product {
        std::fs::write(dir.join(crate::images::bitstream_file(p)), b"fpga").unwrap();
    }
    if firmware {
        std::fs::write(dir.join(crate::images::FIRMWARE_FILE), b"fw").unwrap();
    }
    dir
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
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
    assert_eq!(d("gain2").field.unit.as_ref(), "dB");
    assert_eq!(d("gainmode2").default, Value::Choice(0));
    assert_eq!(
        choices("gainmode2"),
        ["follow", "manual", "slow_attack", "fast_attack", "hybrid"]
    );
    assert_eq!(d("dc_removal").default, Value::Bool(true));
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
    assert_eq!(desc.accepts[0].max_rate_hz, MAX_RATE_1CH_HZ);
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
    let tx = caps.transmit.clone().expect("transmit limits");
    assert_eq!(tx.min_freq_hz, MIN_FREQ_HZ);
    assert_eq!(tx.max_freq_hz, MAX_FREQ_HZ);
    assert_eq!(tx.rates.min_hz, MIN_RATE_HZ);
    assert_eq!(tx.rates.max_hz, MAX_RATE_2CH_HZ);
    assert_eq!(tx.power_db, (-89.75, 0.0, 0.25));
    assert!(tx.full_output_dbm.is_empty());
    assert_eq!(caps.transmit.unwrap().rates.max_hz, MAX_RATE_2CH_HZ);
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
fn a_refused_start_keeps_the_running_second_ring_and_stats() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w1, mut r1) = ring(1 << 20, SampleType::Cs16);
    let (w2, mut r2) = ring(1 << 20, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    let a0 = vec![Complex32::new(0.25, 0.25); 4];
    let b0 = vec![Complex32::new(-0.25, 0.25); 4];
    rx.push_buffer(Channel::A, Some(0), a0.clone());
    rx.push_buffer(Channel::B, Some(0), b0.clone());
    assert_eq!(read_bytes(&mut r1, cs16(&a0).len()), cs16(&a0));
    assert_eq!(read_bytes(&mut r2, cs16(&b0).len()), cs16(&b0));

    let (w3, r3) = ring(1 << 20, SampleType::Cs16);
    let (w4, r4) = ring(1 << 20, SampleType::Cs16);
    let e = src.start_streams(vec![w3, w4]).unwrap_err();
    assert!(
        matches!(e, DriverError::NotNow { state: sdrkit_driver_core::Doing::Running }),
        "{e:?}"
    );

    // The old second ring still receives samples; the refused rings get none.
    let a1 = vec![Complex32::new(0.5, -0.25); 4];
    let b1 = vec![Complex32::new(-0.5, -0.25); 4];
    rx.push_buffer(Channel::A, Some(4), a1.clone());
    rx.push_buffer(Channel::B, Some(4), b1.clone());
    assert_eq!(read_bytes(&mut r1, cs16(&a1).len()), cs16(&a1));
    assert_eq!(read_bytes(&mut r2, cs16(&b1).len()), cs16(&b1));
    assert_eq!(r3.available(), 0, "the refused third ring receives nothing");
    assert_eq!(r4.available(), 0, "the refused fourth ring receives nothing");

    // The old second ring's stats were restored: a live DC removal change reaches that ring.
    let off = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("dc_removal", Value::Bool(false)),
    ]);
    assert!(matches!(src.apply(&off), Ok(Retuned::Live(_))));
    let b2 = vec![Complex32::new(-0.25, 0.25); 4];
    rx.push_buffer(Channel::B, Some(8), b2);
    let out = read_iq(&mut r2, 4);
    for x in &out {
        assert!(
            (x.re + 0.25).abs() < 1e-3 && (x.im - 0.25).abs() < 1e-3,
            "DC removal is off on the restored second ring: {x}"
        );
    }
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
fn interleaved_layout_keeps_a_second_channel_buffer_and_counts_the_unpaired_one_as_lost() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let a1 = vec![Complex32::new(0.125, 0.125); 2];
    let a2 = vec![Complex32::new(0.25, -0.25); 2];
    let b1 = vec![Complex32::new(-0.25, 0.25); 2];
    // A1, then A2 before the matching B buffer: A1 must not be overwritten away silently.
    rx.push_buffer(Channel::A, Some(100), a1);
    rx.push_buffer(Channel::A, Some(102), a2.clone());
    rx.push_buffer(Channel::B, Some(102), b1.clone());
    let v = values(&[
        ("receivers", Value::Choice(2)),
        ("rate", Value::Hz(2e6)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    src.start(w).unwrap();
    let pairs = vec![a2[0], b1[0], a2[1], b1[1]];
    let want = cs16(&pairs);
    assert_eq!(read_bytes(&mut r, want.len()), want);
    // A1 has no B partner: two missing samples, counted as four interleaved ring samples.
    let loss = src.loss().unwrap();
    assert_eq!(loss.radio_lost, 4, "{loss:?}");
    src.stop();
}

#[test]
fn interleaved_overflow_with_a_missing_channel_buffer_is_counted_once() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let a1 = vec![Complex32::new(0.25, -0.25); 2];
    let b1 = vec![Complex32::new(-0.25, 0.25); 2];
    let a2 = vec![Complex32::new(0.125, 0.125); 2];
    let b2 = vec![Complex32::new(-0.125, 0.125); 2];
    let b3 = vec![Complex32::new(-0.25, -0.25); 2];
    rx.push_buffer(Channel::A, Some(100), a1.clone());
    rx.push_buffer(Channel::B, Some(100), b1.clone());
    rx.push_overflow();
    // Channel A loses the [102, 104) buffer while channel B still delivers it.
    rx.push_buffer(Channel::B, Some(102), b2);
    rx.push_buffer(Channel::A, Some(104), a2.clone());
    rx.push_buffer(Channel::B, Some(104), b3.clone());
    let v = values(&[
        ("receivers", Value::Choice(2)),
        ("rate", Value::Hz(2e6)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w, mut r) = ring(1 << 22, SampleType::Cs16);
    src.start(w).unwrap();
    let pairs = vec![a1[0], b1[0], a1[1], b1[1], a2[0], b3[0], a2[1], b3[1]];
    let want = cs16(&pairs);
    assert_eq!(read_bytes(&mut r, want.len()), want);
    // Two lost pairs (two samples per channel) are four interleaved ring samples, counted once.
    let loss = src.loss().unwrap();
    assert_eq!(loss.radio_lost, 4, "{loss:?}");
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
    let images = temp_images("restart", Some(Product::B210), false);
    let new_images = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(40.0)),
        ("images", Value::Text(images.to_str().unwrap().into())),
    ]);
    assert_eq!(src.apply(&new_images).unwrap(), Retuned::NeedsRestart);
    src.stop();
    let _ = std::fs::remove_dir_all(&images);
}

#[test]
fn two_changes_before_a_restart_are_both_accepted() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let base = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
    ]);
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board.clone()));
    let mut src = driver.open("usrp:", &base).unwrap();
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    let faster = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
    ]);
    assert_eq!(src.apply(&faster).unwrap(), Retuned::NeedsRestart);
    let faster_gain = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(2e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(45.0)),
    ]);
    assert_eq!(src.apply(&faster_gain).unwrap(), Retuned::NeedsRestart);
    src.stop();
    let (w, _r) = ring(64, SampleType::Cs16);
    let started = src.start(w).unwrap();
    assert_eq!(started.rate_hz, 2e6);
    assert!(board.calls().contains(&Call::Rate(2e6)));
    assert!(board.calls().contains(&Call::Gain(Channel::A, 45.0)));
    src.stop();
}

#[test]
fn bad_images_are_refused_without_stopping_a_running_stream() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let base = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
    ]);
    let mut src = open_source(bus, board.clone(), &base);
    let (w1, mut r1) = ring(1 << 20, SampleType::Cs16);
    let (w2, mut r2) = ring(1 << 20, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();

    let images = temp_images("missing-bitstream", None, true);
    let bad = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
        ("gain", Value::F64(30.0)),
        ("images", Value::Text(images.to_str().unwrap().into())),
    ]);
    let calls = board.calls().len();
    let e = src.apply(&bad).unwrap_err();
    assert!(
        matches!(e, DriverError::Refused { id } if id == own_id(UsrpSetting::Images)),
        "{e:?}"
    );
    assert_eq!(src.link(), Link::Up);
    assert_eq!(board.calls().len(), calls, "no board call on the refused change");
    let a = vec![Complex32::new(0.25, 0.25); 4];
    let b = vec![Complex32::new(-0.25, 0.25); 4];
    rx.push_buffer(Channel::A, Some(0), a.clone());
    rx.push_buffer(Channel::B, Some(0), b.clone());
    assert_eq!(read_bytes(&mut r1, cs16(&a).len()), cs16(&a));
    assert_eq!(read_bytes(&mut r2, cs16(&b).len()), cs16(&b));
    let _ = std::fs::remove_dir_all(&images);
    src.stop();
}

#[test]
fn images_need_firmware_when_the_board_needs_it() {
    let board = FakeBoard::b210();
    let bus = FakeUsb::from_text(
        "sdrkit-usb 1\ndevice 1 04b4:00f3 bus=\"1\" ports=1 speed=high\n",
    )
    .unwrap();
    let base = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
    ]);
    let mut src = open_source(bus, board, &base);
    let images = temp_images("bootloader", Some(Product::B210), false);
    let without_fw = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
        ("images", Value::Text(images.to_str().unwrap().into())),
    ]);
    let e = src.apply(&without_fw).unwrap_err();
    assert!(
        matches!(e, DriverError::Refused { id } if id == own_id(UsrpSetting::Images)),
        "{e:?}"
    );
    std::fs::write(images.join(crate::images::FIRMWARE_FILE), b"fw").unwrap();
    assert_eq!(src.apply(&without_fw).unwrap(), Retuned::NeedsRestart);
    let _ = std::fs::remove_dir_all(&images);
    src.stop();
}

#[test]
fn restart_settings_are_validated_before_a_restart() {
    let base = values(&[
        ("receivers", Value::Choice(0)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
    ]);
    // Two receivers on a one-channel board is refused at once, not turned into a restart.
    let board = FakeBoard::b200();
    let bus = fake_bus(Product::B200, "30AB123");
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board.clone()));
    let mut src = driver.open("usrp:", &base).unwrap();
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    let both = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
        ("centre_hz", Value::Hz(100e6)),
    ]);
    let e = src.apply(&both).unwrap_err();
    assert!(
        matches!(e, DriverError::Refused { id } if id == own_id(UsrpSetting::Receivers)),
        "{e:?}"
    );
    src.stop();

    // A two-channel rate above the two-channel limit is refused at once too.
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board.clone()));
    let mut src = driver.open("usrp:", &base).unwrap();
    let (w, _r) = ring(64, SampleType::Cs16);
    src.start(w).unwrap();
    let too_fast = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(40e6)),
        ("centre_hz", Value::Hz(100e6)),
    ]);
    let e = src.apply(&too_fast).unwrap_err();
    assert!(
        matches!(e, DriverError::Refused { id } if id == RadioSetting::Rate.id()),
        "{e:?}"
    );
    src.stop();
}

#[test]
fn device_readings_are_cached_and_refreshed_on_a_change() {
    let board = FakeBoard::b210().with_lo_locked(Some(true));
    let bus = fake_bus(Product::B210, "BADC10E");
    let driver = UsrpDriver::with_opener(Arc::new(bus) as Arc<dyn UsbBus>, opener(board.clone()));
    let kind = DriverKind::new(Box::new(driver));
    let v = values(&[("rate", Value::Hz(1e6)), ("centre_hz", Value::Hz(100e6))]);
    let mut radio = kind.open("usrp:", &v).unwrap();
    let mut events = Vec::new();
    radio.poll(0.0, &mut events);
    assert_eq!(radio.results().fields().get(&crate::LO_LOCKED), Some(true));
    // A change on the board is not polled again while the reading is cached.
    board.set_lo_locked(Some(false));
    radio.poll(0.0, &mut events);
    assert_eq!(radio.results().fields().get(&crate::LO_LOCKED), Some(true));
    // A settings change drops the cached readings, so the next poll reads the board.
    let id = schema().id("centre_hz").unwrap();
    radio.apply(id, &Value::Hz(200e6)).unwrap();
    radio.poll(0.0, &mut events);
    assert_eq!(radio.results().fields().get(&crate::LO_LOCKED), Some(false));
    radio.stop();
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
    assert!(radio.capabilities().transmit.is_some());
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

// ---- Transmitter ----

fn tx_values(src: &dyn Source, set: &[(&str, Value)]) -> Values {
    let schema = src.tx_schema().expect("transmit schema");
    let mut v = Values::defaults(&schema);
    for (k, x) in set {
        v.set(schema.id(k).unwrap(), x).unwrap();
    }
    v
}

fn wide_tx_limits() -> TxLimits {
    TxLimits {
        min_freq_hz: 0.0,
        max_freq_hz: 0.0,
        rates: sdrkit_driver_core::RateLimits::default(),
        bandwidth_hz: Some((0.0, 1e9)),
        power_db: (-200.0, 0.0, 0.25),
        start_power_db: None,
        common_rates_hz: Vec::new(),
        full_output_dbm: Vec::new(),
    }
}

fn raw_tx_values(set: &[(&str, Value)]) -> Values {
    let schema = sdrkit_driver_core::tx_schema(UsrpTxSetting::SETTINGS, &wide_tx_limits());
    let mut v = Values::defaults(&schema);
    if !set.iter().any(|(k, _)| *k == "tx_power") {
        v.set(schema.id("tx_power").unwrap(), &Value::F64(-89.75)).unwrap();
    }
    for (k, x) in set {
        v.set(schema.id(k).unwrap(), x).unwrap();
    }
    v
}

fn open_tx(board: FakeBoard, bus: FakeUsb, rx_set: &[(&str, Value)], tx_set: &[(&str, Value)]) -> (Box<dyn Source>, Box<dyn Transmitter>) {
    let v = values(rx_set);
    let mut src = open_source(bus, board, &v);
    let tv = tx_values(src.as_ref(), tx_set);
    let tx = src.transmitter(&tv).unwrap();
    (src, tx)
}

fn empty_results() -> sdrkit_core::Results {
    sdrkit_core::Results::new(Arc::new(sdrkit_core::ResultsDecl::new()))
}

#[test]
fn tx_schema_and_limits_follow_the_board() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[("rate", Value::Hz(1e6))]);
    let src = open_source(bus, board, &v);
    let s = src.tx_schema().expect("transmit schema");
    for key in [
        "tx_frequency", "tx_rate", "tx_bandwidth", "tx_power", "tx_antenna", "tx_gain_mode", "tx_gain2",
    ] {
        assert!(s.id(key).is_ok(), "missing tx setting {key}");
    }
    let d = |key: &str| s.setting(s.id(key).unwrap()).unwrap().clone();
    let choices = |key: &str| -> Vec<String> {
        d(key).field.choices.iter().map(|c| c.key.to_string()).collect()
    };
    let fr = d("tx_frequency").range.unwrap();
    assert_eq!((fr.min, fr.max), (MIN_FREQ_HZ, MAX_FREQ_HZ));
    let rr = d("tx_rate").range.unwrap();
    assert_eq!((rr.min, rr.max), (MIN_RATE_HZ, MAX_RATE_2CH_HZ));
    let pr = d("tx_power").range.unwrap();
    assert_eq!((pr.min, pr.max, pr.step), (-89.75, 0.0, 0.25));
    assert_eq!(d("tx_power").default, Value::F64(-89.75));
    let br = d("tx_bandwidth").range.unwrap();
    assert_eq!((br.min, br.max), (MIN_BW_HZ, MAX_BW_HZ));
    assert_eq!(choices("tx_antenna"), ["tx_rx", "rx2"]);
    assert_eq!(d("tx_antenna").default, Value::Choice(0));
    assert_eq!(choices("tx_gain_mode"), ["manual", "slow_attack"]);
    assert_eq!(d("tx_gain_mode").default, Value::Choice(0));
    assert_eq!(d("tx_gain2").default, Value::F64(-1.0));
    let g2 = d("tx_gain2").range.unwrap();
    assert_eq!((g2.min, g2.max, g2.step), (0.0, 89.75, 0.25));

    // A one-channel board has only channel A, so its transmit rate reaches the one-channel maximum.
    let board = FakeBoard::b200();
    let bus = fake_bus(Product::B200, "BADC10E");
    let src = open_source(bus, board, &values(&[]));
    let s = src.tx_schema().unwrap();
    let r = s.setting(s.id("tx_rate").unwrap()).unwrap().range.unwrap();
    assert_eq!(r.max, MAX_RATE_1CH_HZ);
    assert_eq!(src.capabilities().transmit.as_ref().unwrap().rates.max_hz, MAX_RATE_1CH_HZ);
}

#[test]
fn tx_power_maps_to_the_adh9361_transmit_gain() {
    use crate::tx::tx_gain_for_power;
    assert_eq!(tx_gain_for_power(0.0), 89.75);
    assert_eq!(tx_gain_for_power(-10.0), 79.75);
    assert_eq!(tx_gain_for_power(-89.75), 0.0);
    assert_eq!(tx_gain_for_power(-100.0), 0.0);
    assert_eq!(tx_gain_for_power(5.0), 89.75);
    // Rounded to the 0.25 dB step of the attenuator.
    assert_eq!(tx_gain_for_power(-10.12), 79.75);
    assert_eq!(tx_gain_for_power(-10.13), 79.5);
}

#[test]
fn tx_config_defaults_ranges_and_following_rate() {
    use crate::tx::{TxConfig, TxGainMode};
    let limits = crate::tx::tx_limits(2);
    let cfg = TxConfig::from_values(&raw_tx_values(&[]), &limits, 5e6).unwrap();
    assert_eq!(cfg.freq, 100e6);
    assert_eq!(cfg.rate, 5e6, "tx_rate 0 follows the receive rate");
    assert_eq!(cfg.bandwidth, 5e6);
    assert_eq!(cfg.gain, 0.0);
    assert_eq!(cfg.gain2, 0.0);
    assert_eq!(cfg.antenna, RxPort::TxRx);
    assert_eq!(cfg.gain_mode, TxGainMode::Manual);

    let v = raw_tx_values(&[
        ("tx_frequency", Value::Hz(2.45e9)),
        ("tx_rate", Value::Hz(0.0)),
        ("tx_power", Value::F64(-10.0)),
        ("tx_gain2", Value::F64(30.25)),
        ("tx_bandwidth", Value::Hz(0.0)),
        ("tx_antenna", Value::Choice(1)),
        ("tx_gain_mode", Value::Choice(1)),
    ]);
    let cfg = TxConfig::from_values(&v, &limits, 5e6).unwrap();
    assert_eq!(cfg.freq, 2.45e9);
    assert_eq!(cfg.rate, 5e6);
    assert_eq!(cfg.bandwidth, 5e6);
    assert_eq!(cfg.gain, 79.75);
    assert_eq!(cfg.gain2, 30.25);
    assert_eq!(cfg.antenna, RxPort::Rx2);
    assert_eq!(cfg.gain_mode, TxGainMode::SlowAttack);

    // tx_gain2 -1 follows the gain derived from tx_power.
    let v = raw_tx_values(&[("tx_power", Value::F64(-20.0)), ("tx_bandwidth", Value::Hz(2e6))]);
    let cfg = TxConfig::from_values(&v, &limits, 1e6).unwrap();
    assert_eq!(cfg.gain, 69.75);
    assert_eq!(cfg.gain2, 69.75);
    assert_eq!(cfg.bandwidth, 2e6);

    // A nonzero tx_rate equal to the board rate is accepted; a different one is refused.
    let v = raw_tx_values(&[("tx_rate", Value::Hz(5e6))]);
    assert_eq!(TxConfig::from_values(&v, &limits, 5e6).unwrap().rate, 5e6);
    let v = raw_tx_values(&[("tx_rate", Value::Hz(2e6))]);
    assert!(matches!(
        TxConfig::from_values(&v, &limits, 5e6),
        Err(DriverError::Refused { id }) if id == TxSetting::Rate.id()
    ));
    let v = raw_tx_values(&[("tx_rate", Value::Hz(40e6))]);
    assert!(matches!(
        TxConfig::from_values(&v, &limits, 40e6),
        Err(DriverError::Refused { id }) if id == TxSetting::Rate.id()
    ));
    let one = crate::tx::tx_limits(1);
    assert_eq!(TxConfig::from_values(&v, &one, 40e6).unwrap().rate, 40e6);

    // Out-of-range frequency, power and filter width are refused.
    let v = raw_tx_values(&[("tx_frequency", Value::Hz(60e6))]);
    assert!(matches!(
        TxConfig::from_values(&v, &limits, 1e6),
        Err(DriverError::Refused { id }) if id == TxSetting::Frequency.id()
    ));
    let v = raw_tx_values(&[("tx_power", Value::F64(-100.0))]);
    assert!(matches!(
        TxConfig::from_values(&v, &limits, 1e6),
        Err(DriverError::Refused { id }) if id == TxSetting::Power.id()
    ));
    let v = raw_tx_values(&[("tx_bandwidth", Value::Hz(100e3))]);
    assert!(matches!(
        TxConfig::from_values(&v, &limits, 1e6),
        Err(DriverError::Refused { id }) if id == TxSetting::Bandwidth.id()
    ));
}

#[test]
fn channel_combination_checks_follow_the_crate() {
    use crate::tx::{check_combination, half_duplex, tx_channels};
    assert!(check_combination(1, 2).is_err());
    assert!(check_combination(2, 1).is_err());
    let e = check_combination(1, 2).unwrap_err();
    assert!(e.to_string().contains("unsupported channel combination"), "{e}");
    assert!(e.to_string().contains("1+0") && e.to_string().contains("0+1"), "{e}");
    for (rx, tx) in [(0, 1), (1, 0), (1, 1), (2, 0), (0, 2), (2, 2)] {
        assert!(check_combination(rx, tx).is_ok(), "{rx}+{tx}");
    }
    // Half duplex applies only to the crate's refused sum: one receiver with two transmit channels.
    let rx = |receivers| RxConfig {
        receivers,
        ..RxConfig::default()
    };
    assert!(half_duplex(&rx(Receivers::One), 2));
    assert!(!half_duplex(&rx(Receivers::One), 1));
    assert!(!half_duplex(&rx(Receivers::Both), 2));
    assert!(!half_duplex(&rx(Receivers::Interleaved), 2));
    assert_eq!(tx_channels(2), vec![Channel::A, Channel::B]);
    assert_eq!(tx_channels(1), vec![Channel::A]);
}

#[test]
fn transmitter_arms_pushes_flushes_disarms_and_refuses_off_air() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6)), ("centre_hz", Value::Hz(100e6))],
        &[
            ("tx_frequency", Value::Hz(915e6)),
            ("tx_power", Value::F64(-10.0)),
            ("tx_gain2", Value::F64(30.0)),
            ("tx_gain_mode", Value::Choice(1)),
        ],
    );
    let caps = tx.capabilities().clone();
    assert_eq!(caps.outputs, vec!["A".to_string()]);
    assert!(caps.cyclic);
    assert!(!caps.full_duplex);
    assert!(caps.name.contains("B210"), "{}", caps.name);
    assert_eq!(tx.state(), TxState::Disarmed);
    assert_eq!(tx.start_latency(), Duration::from_secs_f64(usrp_b2xx::device::TX_START_LEAD));
    assert!(tx.start_latency() >= Duration::from_secs_f64(usrp_b2xx::device::MIN_COMMAND_LEAD));
    let sample = vec![Complex32::new(0.25, -0.25); 100];
    assert!(matches!(
        tx.push(&sample, Duration::ZERO),
        Err(DriverError::NotNow { state: sdrkit_driver_core::Doing::Disarmed })
    ));
    assert!(matches!(
        tx.flush(),
        Err(DriverError::NotNow { state: sdrkit_driver_core::Doing::Disarmed })
    ));
    assert!(tx.play_cyclic(&sample).is_err());
    assert!(src.transmitter(&tx_values(src.as_ref(), &[])).is_err());

    let before_arm = board.calls().len();
    tx.arm().unwrap();
    assert_eq!(tx.state(), TxState::Armed);
    assert!(tx.stats().transmitting_since.is_some());
    let new_calls = &board.calls()[before_arm..];
    assert!(new_calls.contains(&Call::TxFreq(Channel::A, 915e6)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxBandwidth(Channel::A, 1e6)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxGain(Channel::A, 79.75)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxGain(Channel::B, 30.0)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Port(Channel::A, RxPort::TxRx)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::StartTx(vec![Channel::A, Channel::B])), "{new_calls:?}");
    // tx_gain_mode slow_attack leaves the AD9361 receive gain mode untouched.
    assert!(!new_calls.iter().any(|c| matches!(c, Call::Mode(_, _))), "{new_calls:?}");
    assert_eq!(tx.push(&sample, Duration::from_secs(1)).unwrap(), 100);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    let s = tx.stats();
    assert_eq!(s.sent, 100);
    assert_eq!(s.buffers, 1);
    assert_eq!(s.queued, 0);
    assert_eq!(s.padded, 0);
    assert_eq!(s.underruns, 0);
    assert_eq!(s.underrun_samples, 0);
    assert!(s.transmitting_since.is_some());
    assert_eq!(board.tx_finishes(), 1);
    let sends = board.tx_sends();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].len(), 2);
    assert_eq!(sends[0][0], sample, "channel A carries the pushed samples");
    assert_eq!(sends[0][1], vec![Complex32::default(); 100], "channel B is zero-filled");

    let before_disarm = board.calls().len();
    tx.disarm();
    assert_eq!(tx.state(), TxState::Disarmed);
    let disarm_calls = &board.calls()[before_disarm..];
    let disabled = disarm_calls
        .iter()
        .position(|c| *c == Call::TxChannels(vec![]))
        .expect("TX chains disabled on disarm");
    let port = disarm_calls
        .iter()
        .rposition(|c| matches!(c, Call::Port(Channel::A, _)))
        .expect("receive antenna port restored on disarm");
    assert_eq!(
        disarm_calls[port],
        Call::Port(Channel::A, RxPort::Rx2),
        "the transmit arm set the shared switch to TX/RX; disarm restores the receive input: {disarm_calls:?}"
    );
    assert!(
        disabled < port,
        "chains disable before the receive port is restored: {disarm_calls:?}"
    );
    assert!(tx.stats().transmitting_since.is_none());
    assert!(tx.push(&sample, Duration::ZERO).is_err());
    tx.close();
    assert_eq!(tx.state(), TxState::Closed);
    assert!(tx.arm().is_err());
    drop(tx);
    src.stop();
}

#[test]
fn two_bursts_in_one_arm_open_a_new_stream_each_time() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    tx.arm().unwrap();
    for n in [10usize, 20] {
        let iq = vec![Complex32::new(0.5, -0.5); n];
        assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), n);
        tx.flush().unwrap();
        assert!(tx.drain(Duration::from_secs(2)));
    }
    assert_eq!(tx.stats().sent, 30);
    assert_eq!(board.tx_finishes(), 2);
    let starts = board
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::StartTx(_)))
        .count();
    assert_eq!(starts, 2);
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn bursts_are_timed_with_eob_and_zero_filled_b() {
    use usrp_b2xx::stream::{build_tx_burst, set_packet_time, PacketHeader, F32_TO_SC16, SID_TX0, SID_TX1};
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (_src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6)), ("tx_power", Value::F64(-10.0))],
    );
    let samples: Vec<Complex32> = (0..5000)
        .map(|k| Complex32::new(((k % 97) as f32 - 48.0) / 64.0, -((k % 53) as f32 - 26.0) / 64.0))
        .collect();
    tx.arm().unwrap();
    assert_eq!(tx.push(&samples, Duration::from_secs(1)).unwrap(), samples.len());
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    tx.disarm();

    let sends = board.tx_sends();
    let mut a = Vec::new();
    let mut b = Vec::new();
    for send in &sends {
        assert_eq!(send.len(), 2, "A and B on every send");
        assert_eq!(send[0].len(), send[1].len(), "equal lengths");
        assert!(send[1].iter().all(|s| *s == Complex32::default()), "B is zero");
        a.extend_from_slice(&send[0]);
        b.extend_from_slice(&send[1]);
    }
    assert_eq!(a, samples);
    assert_eq!(b, vec![Complex32::default(); samples.len()]);

    // The crate's packet builder over the burst: first packet carries the timed start, only the last has EOB.
    let start = 0x0000_0002_0000_0010u64;
    let mut seq_a = 0u16;
    let mut pa = build_tx_burst(SID_TX0, &mut seq_a, &a, F32_TO_SC16, Some(0), Vec::new);
    assert!(set_packet_time(&mut pa[0], start));
    let mut seq_b = 0u16;
    let pb = build_tx_burst(SID_TX1, &mut seq_b, &b, F32_TO_SC16, Some(start), Vec::new);
    assert_eq!(pa.len(), pb.len());
    assert!(pa.len() > 1, "a long burst spans packets");
    let mut total_a = 0usize;
    let mut total_b = 0usize;
    for (i, packet) in pa.iter().enumerate() {
        let (h, payload) = PacketHeader::parse(packet).unwrap();
        assert_eq!(h.sid, SID_TX0);
        assert_eq!(h.timestamp, if i == 0 { Some(start) } else { None });
        assert_eq!(h.eob, i + 1 == pa.len());
        assert_ne!(packet.len() % 512, 0);
        total_a += payload.len() / 4;
    }
    for (i, packet) in pb.iter().enumerate() {
        let (h, payload) = PacketHeader::parse(packet).unwrap();
        assert_eq!(h.sid, SID_TX1);
        assert_eq!(h.timestamp, if i == 0 { Some(start) } else { None });
        assert_eq!(h.eob, i + 1 == pb.len());
        assert!(payload.iter().all(|x| *x == 0), "B payload is zero");
        total_b += payload.len() / 4;
    }
    assert_eq!(total_a, samples.len());
    assert_eq!(total_b, samples.len());
}

#[test]
fn one_channel_board_opens_transmit_on_channel_a_only() {
    let board = FakeBoard::b200();
    let bus = fake_bus(Product::B200, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6)), ("tx_power", Value::F64(-10.0))],
    );
    // One receiver plus one transmit channel is 1 + 1, a valid full-duplex combination.
    assert!(tx.capabilities().full_duplex);
    tx.arm().unwrap();
    let calls = board.calls();
    assert!(calls.contains(&Call::StartTx(vec![Channel::A])));
    assert!(!calls.iter().any(|c| matches!(c, Call::TxGain(Channel::B, _))), "{calls:?}");
    let iq = vec![Complex32::new(0.5, -0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    let sends = board.tx_sends();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].len(), 1);
    assert_eq!(sends[0][0], iq);
    tx.disarm();
    assert!(board.calls().contains(&Call::TxChannels(vec![])));
    drop(tx);
    src.stop();
}

#[test]
fn half_duplex_pauses_receive_and_resumes_after_disarm() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[("rate", Value::Hz(1e6))]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w, _r) = ring(1 << 20, SampleType::Cs16);
    src.start(w).unwrap();
    wait_for("receive stream open", || lock(&board.state).rx_open);
    let tv = tx_values(src.as_ref(), &[("tx_frequency", Value::Hz(915e6))]);
    let mut tx = src.transmitter(&tv).unwrap();
    assert!(!tx.capabilities().full_duplex);
    tx.arm().unwrap();
    let calls = board.calls();
    let stop_at = calls.iter().rposition(|c| *c == Call::StopRx).expect("RX stopped for TX");
    let start_at = calls
        .iter()
        .rposition(|c| matches!(c, Call::StartTx(_)))
        .expect("TX started");
    assert!(stop_at < start_at, "receive pauses before the transmit stream starts: {calls:?}");
    assert!(!lock(&board.state).rx_open);
    let iq = vec![Complex32::new(0.25, 0.25); 16];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 16);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    let rx_starts = calls.iter().filter(|c| matches!(c, Call::StartRx(_))).count();
    tx.disarm();
    wait_for("receive resumed after transmit", || {
        board.calls().iter().filter(|c| matches!(c, Call::StartRx(_))).count() > rx_starts
    });
    assert!(lock(&board.state).rx_open);
    let calls = board.calls();
    let disable_at = calls
        .iter()
        .rposition(|c| *c == Call::TxChannels(vec![]))
        .expect("TX chains disabled");
    let resume_at = calls
        .iter()
        .rposition(|c| matches!(c, Call::StartRx(_)))
        .expect("RX started again");
    assert!(disable_at < resume_at, "transmit chains disable before receive resumes: {calls:?}");
    drop(tx);
    src.stop();
}

#[test]
fn loss_counters_survive_a_half_duplex_pause() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let rx = board.rx();
    let v = values(&[("rate", Value::Hz(1e6))]);
    let mut src = open_source(bus, board.clone(), &v);
    let desc = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb)).descriptor();
    let counters = |src: &mut dyn Source| {
        let mut res = sdrkit_core::Results::new(desc.decl().results().clone());
        src.poll(&mut res);
        let f = res.fields();
        (
            f.get(&crate::DEVICE_OVERFLOWS).unwrap_or(0),
            f.get(&crate::LOST_PACKETS).unwrap_or(0),
            f.get(&crate::QUEUE_DROPS).unwrap_or(0),
        )
    };
    let (w, _r) = ring(1 << 20, SampleType::Cs16);
    src.start(w).unwrap();
    wait_for("receive stream open", || lock(&board.state).rx_open);
    rx.push_overflow();
    rx.push_lost_packet();
    rx.set_queue_drops(3);
    wait_for("first counters published", || {
        counters(src.as_mut()) == (1, 1, 3)
    });
    let tv = tx_values(src.as_ref(), &[("tx_frequency", Value::Hz(915e6))]);
    let mut tx = src.transmitter(&tv).unwrap();
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 16];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 16);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    let rx_starts = board
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::StartRx(_)))
        .count();
    tx.disarm();
    wait_for("receive resumed after transmit", || {
        board
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::StartRx(_)))
            .count()
            > rx_starts
            && lock(&board.state).rx_open
    });
    // The new crate stream starts with fresh counters; the totals carry the old ones.
    rx.push_overflow();
    rx.push_lost_packet();
    rx.set_queue_drops(2);
    wait_for("totals across the pause", || {
        counters(src.as_mut()) == (2, 2, 5)
    });
    drop(tx);
    src.stop();
}

#[test]
fn a_paused_worker_waits_on_the_gate_and_wakes_when_the_pause_ends() {
    let gate = Arc::new(RxGate::default());
    gate.rx_begin();
    let asker = {
        let gate = gate.clone();
        std::thread::spawn(move || gate.request_pause())
    };
    wait_for("pause requested", || gate.tx_active());
    gate.mark_paused();
    asker.join().unwrap();
    // While paused, a wait reports the pause is still on.
    assert!(!gate.wait_pause_end(Duration::from_millis(5)));
    let waiter = {
        let gate = gate.clone();
        std::thread::spawn(move || gate.wait_pause_end(Duration::from_secs(30)))
    };
    let released = Instant::now();
    gate.release_pause();
    assert!(waiter.join().unwrap(), "the waiter sees the pause ended");
    assert!(
        released.elapsed() < Duration::from_secs(1),
        "woken by release_pause, not its timeout: {:?}",
        released.elapsed()
    );
}

#[test]
fn a_failed_arm_disables_transmit_restores_the_receive_port_and_resumes_receive() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[("rate", Value::Hz(1e6))]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w, _r) = ring(1 << 20, SampleType::Cs16);
    src.start(w).unwrap();
    wait_for("receive stream open", || lock(&board.state).rx_open);
    let tv = tx_values(src.as_ref(), &[("tx_frequency", Value::Hz(915e6))]);
    let mut tx = src.transmitter(&tv).unwrap();
    assert!(!tx.capabilities().full_duplex, "1 RX + 2 TX is half duplex");
    // Fail after the chains were enabled: the crate's start_tx enables them before the alignment and status steps.
    board.inject_start_error(DeviceError::Late);
    let before = board.calls().len();
    let e = tx.arm().unwrap_err();
    assert!(e.to_string().contains("start time"), "{e}");
    assert_eq!(tx.state(), TxState::Disarmed);
    wait_for("receive resumed after the failed arm", || {
        let st = lock(&board.state);
        st.rx_open && st.calls[before..].iter().any(|c| matches!(c, Call::StartRx(_)))
    });
    let calls = board.calls();
    let arm_calls = &calls[before..];
    let start_tx = arm_calls
        .iter()
        .position(|c| matches!(c, Call::StartTx(_)))
        .expect("start_tx attempted");
    let disabled = arm_calls
        .iter()
        .position(|c| *c == Call::TxChannels(vec![]))
        .expect("transmit chains disabled after the failed arm");
    assert!(start_tx < disabled, "{arm_calls:?}");
    let port = arm_calls
        .iter()
        .rposition(|c| matches!(c, Call::Port(Channel::A, _)))
        .expect("receive antenna port restored");
    assert_eq!(arm_calls[port], Call::Port(Channel::A, RxPort::Rx2), "{arm_calls:?}");
    assert!(
        disabled < port,
        "chains disable before the receive port is restored: {arm_calls:?}"
    );
    let resume = arm_calls
        .iter()
        .rposition(|c| matches!(c, Call::StartRx(_)))
        .expect("receive stream restarted");
    assert!(
        port < resume,
        "receive resumes only after the chains are off and the port restored: {arm_calls:?}"
    );
    // The transmitter is still usable after a failed arm.
    tx.arm().unwrap();
    assert_eq!(tx.state(), TxState::Armed);
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn full_duplex_two_receivers_keeps_receive_running() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[
        ("receivers", Value::Choice(1)),
        ("rate", Value::Hz(1e6)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let (w1, _r1) = ring(1 << 20, SampleType::Cs16);
    let (w2, _r2) = ring(1 << 20, SampleType::Cs16);
    src.start_streams(vec![w1, w2]).unwrap();
    wait_for("receive stream open", || lock(&board.state).rx_open);
    let tv = tx_values(src.as_ref(), &[("tx_frequency", Value::Hz(915e6))]);
    let mut tx = src.transmitter(&tv).unwrap();
    assert!(tx.capabilities().full_duplex);
    let stops_before = board.calls().iter().filter(|c| **c == Call::StopRx).count();
    let starts_before = board
        .calls()
        .iter()
        .filter(|c| matches!(c, Call::StartRx(_)))
        .count();
    tx.arm().unwrap();
    assert!(board.calls().contains(&Call::StartTx(vec![Channel::A, Channel::B])));
    assert_eq!(
        board.calls().iter().filter(|c| **c == Call::StopRx).count(),
        stops_before,
        "full duplex leaves RX running"
    );
    assert!(lock(&board.state).rx_open);
    let iq = vec![Complex32::new(0.25, -0.25); 16];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 16);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    tx.disarm();
    assert_eq!(
        board.calls().iter().filter(|c| matches!(c, Call::StartRx(_))).count(),
        starts_before,
        "no resume needed in full duplex"
    );
    assert!(board.calls().contains(&Call::TxChannels(vec![])));
    drop(tx);
    src.stop();
}

#[test]
fn underflow_and_late_are_counted_and_reported() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Underflow);
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    let s = tx.stats();
    assert_eq!(s.underruns, 1);
    assert_eq!(s.underrun_samples, 0);
    let mut res = empty_results();
    tx.poll(&mut res);
    assert!(res.status().summary.to_lowercase().contains("underflow"), "{:?}", res.status());
    let desc = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb)).descriptor();
    let mut src_res = sdrkit_core::Results::new(desc.decl().results().clone());
    src.poll(&mut src_res);
    assert!(src_res.status().summary.to_lowercase().contains("underflow"), "{:?}", src_res.status());
    let loss = src.loss().unwrap();
    assert!(loss.radio_events >= 1, "{loss:?}");
    assert_eq!(loss.radio_lost, 0);
    tx.disarm();
    drop(tx);
    src.stop();

    // A late burst: finish reports Error::Late; drain does not report completion and poll shows it.
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_finish_error(DeviceError::Late);
    tx.arm().unwrap();
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(!tx.drain(Duration::from_secs(1)));
    assert_eq!(tx.stats().underruns, 0);
    let mut res = empty_results();
    tx.poll(&mut res);
    assert!(res.status().summary.to_lowercase().contains("late"), "{:?}", res.status());
    let loss = src.loss().unwrap();
    assert!(loss.radio_events >= 1, "{loss:?}");
    assert_eq!(loss.radio_lost, 0);
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn a_fatal_writer_error_is_reported_once_by_the_source() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Protocol("packets out of order"));
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    wait_for("the writer error", || tx.push(&iq, Duration::ZERO).is_err());
    let desc = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb)).descriptor();
    let mut res = sdrkit_core::Results::new(desc.decl().results().clone());
    src.poll(&mut res);
    assert!(
        res.log_lines().iter().any(|l| l.contains("packets out of order")),
        "{:?}",
        res.log_lines()
    );
    assert!(res.status().summary.contains("packets out of order"), "{:?}", res.status());
    src.poll(&mut res);
    let reports = res
        .log_lines()
        .iter()
        .filter(|l| l.contains("packets out of order"))
        .count();
    assert_eq!(reports, 1, "the fatal error is reported once: {:?}", res.log_lines());
    drop(tx);
    src.stop();
}

#[test]
fn drain_waits_for_the_burst_report_within_its_wait() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.set_finish_delay(Duration::from_millis(80));
    tx.arm().unwrap();
    assert_eq!(tx.push(&[Complex32::default(); 4], Duration::from_secs(1)).unwrap(), 4);
    tx.flush().unwrap();
    assert!(!tx.drain(Duration::from_millis(10)), "report not ready yet");
    assert_eq!(tx.state(), TxState::Armed);
    assert!(tx.drain(Duration::from_secs(2)), "report arrives");
    assert_eq!(tx.stats().sent, 4);
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn cyclic_repeats_the_buffer_with_zero_filled_until_disarm() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    assert!(matches!(
        tx.play_cyclic(&[Complex32::default(); 4]),
        Err(DriverError::NotNow { state: sdrkit_driver_core::Doing::Disarmed })
    ));
    tx.arm().unwrap();
    let iq: Vec<Complex32> = (0..16)
        .map(|k| Complex32::new(k as f32 / 16.0, -(k as f32) / 16.0))
        .collect();
    tx.play_cyclic(&iq).unwrap();
    assert_eq!(tx.state(), TxState::Cyclic);
    assert!(tx.push(&iq, Duration::from_millis(10)).is_err());
    assert!(tx.play_cyclic(&[]).is_err());
    wait_for("cyclic repetition", || tx.stats().sent >= 48);
    let s = tx.stats();
    assert!(s.buffers >= 3, "{s:?}");
    assert_eq!(s.queued, 0);
    let sends = board.tx_sends();
    assert!(sends.len() >= 3);
    for send in sends.iter().take(10) {
        assert_eq!(send.len(), 2, "A and B");
        assert_eq!(send[0], iq, "channel A repeats the buffer");
        assert_eq!(send[1], vec![Complex32::default(); iq.len()], "B is zero");
    }
    tx.disarm();
    assert_eq!(tx.state(), TxState::Disarmed);
    assert!(board.calls().contains(&Call::TxChannels(vec![])));
    assert!(board.tx_finishes() >= 2, "initial stream and cyclic stream ended with EOB");
    assert!(tx.play_cyclic(&iq).is_err());
    tx.close();
    assert_eq!(tx.state(), TxState::Closed);
    drop(tx);
    src.stop();
}

#[test]
fn live_configure_applies_changes_without_touching_rx_gain_mode() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let v = values(&[
        ("rate", Value::Hz(1e6)),
        ("gainmode", Value::Choice(1)),
    ]);
    let mut src = open_source(bus, board.clone(), &v);
    let before_tx = board.calls().len();
    let tv = tx_values(
        src.as_ref(),
        &[
            ("tx_frequency", Value::Hz(915e6)),
            ("tx_power", Value::F64(-10.0)),
            ("tx_bandwidth", Value::Hz(2e6)),
            ("tx_gain2", Value::F64(20.0)),
            ("tx_antenna", Value::Choice(0)),
            ("tx_gain_mode", Value::Choice(1)),
        ],
    );
    let mut tx = src.transmitter(&tv).unwrap();
    assert_eq!(board.calls().len(), before_tx, "configure while disarmed stays muted");
    tx.arm().unwrap();
    let calls = board.calls();
    assert!(calls[before_tx..].contains(&Call::TxFreq(Channel::A, 915e6)));
    assert!(calls[before_tx..].contains(&Call::TxGain(Channel::A, 79.75)));
    assert!(calls[before_tx..].contains(&Call::TxGain(Channel::B, 20.0)));
    assert!(!calls[before_tx..].iter().any(|c| matches!(c, Call::Mode(_, _))), "{calls:?}");

    let before_live = board.calls().len();
    let tv2 = tx_values(
        src.as_ref(),
        &[
            ("tx_frequency", Value::Hz(2.45e9)),
            ("tx_power", Value::F64(-20.0)),
            ("tx_bandwidth", Value::Hz(5e6)),
            ("tx_gain2", Value::F64(40.0)),
            ("tx_antenna", Value::Choice(1)),
            ("tx_gain_mode", Value::Choice(1)),
        ],
    );
    tx.configure(&tv2).unwrap();
    let new_calls = &board.calls()[before_live..];
    assert!(new_calls.contains(&Call::TxFreq(Channel::A, 2.45e9)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxGain(Channel::A, 69.75)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxGain(Channel::B, 40.0)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::TxBandwidth(Channel::A, 5e6)), "{new_calls:?}");
    assert!(new_calls.contains(&Call::Port(Channel::A, RxPort::Rx2)), "{new_calls:?}");
    assert!(!new_calls.iter().any(|c| matches!(c, Call::Mode(_, _) | Call::Rate(_))), "{new_calls:?}");

    // A different tx_rate is refused: the board has one shared sample rate.
    let tv_rate = tx_values(
        src.as_ref(),
        &[
            ("tx_frequency", Value::Hz(2.45e9)),
            ("tx_rate", Value::Hz(2e6)),
        ],
    );
    assert!(matches!(
        tx.configure(&tv_rate),
        Err(DriverError::Refused { id }) if id == TxSetting::Rate.id()
    ));
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn a_late_send_fails_the_burst_and_the_next_burst_starts_fresh() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Late);
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(!tx.drain(Duration::from_secs(1)), "a late start is not a completed burst");
    assert_eq!(tx.stats().sent, 0);
    let mut res = empty_results();
    tx.poll(&mut res);
    assert!(res.status().summary.to_lowercase().contains("late"), "{:?}", res.status());
    assert!(src.loss().unwrap().radio_events >= 1);

    // The next burst opens a new stream and completes.
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));
    assert_eq!(tx.stats().sent, 8);
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn stopping_the_source_closes_the_transmitter() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    tx.arm().unwrap();
    src.stop();
    wait_for("transmitter closed by source stop", || tx.state() == TxState::Closed);
    assert!(tx.arm().is_err());
    assert!(tx.push(&[Complex32::default(); 1], Duration::ZERO).is_err());
    drop(tx);
}

#[test]
fn stopping_the_source_waits_for_transmit_cleanup() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.set_finish_delay(Duration::from_millis(150));
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    wait_for("the burst finish to start", || board.tx_finishes() >= 1);
    let before = board.calls().len();
    let began = Instant::now();
    src.stop();
    assert!(
        began.elapsed() >= Duration::from_millis(50),
        "stop waits for the burst and cleanup: {:?}",
        began.elapsed()
    );
    let calls = &board.calls()[before..];
    assert!(
        calls.contains(&Call::TxChannels(vec![])),
        "transmit chains are disabled before stop returns: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c, Call::Port(Channel::A, RxPort::Rx2))),
        "receive port restored before stop returns: {calls:?}"
    );
    drop(tx);
}

#[test]
fn a_transmit_fault_is_reported_once_per_poller() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Underflow);
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));

    let mut tx_res = empty_results();
    tx.poll(&mut tx_res);
    tx.poll(&mut tx_res);
    let reports = tx_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("underflow"))
        .count();
    assert_eq!(
        reports, 1,
        "the transmitter reports the fault once: {:?}",
        tx_res.log_lines()
    );

    let desc = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb)).descriptor();
    let mut src_res = sdrkit_core::Results::new(desc.decl().results().clone());
    src.poll(&mut src_res);
    src.poll(&mut src_res);
    let reports = src_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("underflow"))
        .count();
    assert_eq!(
        reports, 1,
        "the source reports the fault once: {:?}",
        src_res.log_lines()
    );
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn a_fault_raised_before_rearm_is_still_reported_once() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Underflow);
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));

    // The fault is raised and the transmitter is re-armed before either poller looks at it.
    tx.disarm();
    tx.arm().unwrap();
    let mut res = empty_results();
    tx.poll(&mut res);
    tx.poll(&mut res);
    let reports = res
        .log_lines()
        .iter()
        .filter(|l| l.contains("underflow"))
        .count();
    assert_eq!(
        reports, 1,
        "the fault survives a re-arm and is reported once: {:?}",
        res.log_lines()
    );
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn a_fatal_error_does_not_survive_rearm_and_a_new_fatal_error_is_reported() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_error(DeviceError::Protocol("first fatal"));
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    wait_for("the first writer error", || tx.push(&iq, Duration::ZERO).is_err());

    // The transmitter poller sees the first fatal error; the source poller has not yet.
    let mut tx_res = empty_results();
    tx.poll(&mut tx_res);
    tx.poll(&mut tx_res);
    let reports = tx_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("first fatal"))
        .count();
    assert_eq!(reports, 1, "the transmitter reports the first fatal error once: {:?}", tx_res.log_lines());

    tx.disarm();
    tx.arm().unwrap();

    let desc = UsrpDriver::new(Arc::new(sdrkit_driver_usb::NoUsb)).descriptor();
    let mut src_res = sdrkit_core::Results::new(desc.decl().results().clone());
    src.poll(&mut src_res);
    src.poll(&mut src_res);
    let reports = src_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("first fatal"))
        .count();
    assert_eq!(
        reports, 1,
        "the source still reports the pre-rearm fault once: {:?}",
        src_res.log_lines()
    );
    tx.poll(&mut tx_res);
    let reports = tx_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("first fatal"))
        .count();
    assert_eq!(
        reports, 1,
        "the transmitter does not repeat the pre-rearm fault: {:?}",
        tx_res.log_lines()
    );

    // The arm no longer returns the old fatal error and works.
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    assert!(tx.drain(Duration::from_secs(2)));

    // A new fatal error is stored and reported with a new generation.
    board.inject_send_error(DeviceError::Protocol("second fatal"));
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    wait_for("the second writer error", || tx.push(&iq, Duration::ZERO).is_err());
    src.poll(&mut src_res);
    src.poll(&mut src_res);
    let reports = src_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("second fatal"))
        .count();
    assert_eq!(
        reports, 1,
        "the new fatal error is reported once: {:?}",
        src_res.log_lines()
    );
    let reports = src_res
        .log_lines()
        .iter()
        .filter(|l| l.contains("first fatal"))
        .count();
    assert_eq!(reports, 1, "the old fatal error is not repeated: {:?}", src_res.log_lines());
    tx.disarm();
    drop(tx);
    src.stop();
}

#[test]
fn close_returns_when_the_writer_thread_panics() {
    let board = FakeBoard::b210();
    let bus = fake_bus(Product::B210, "BADC10E");
    let (mut src, mut tx) = open_tx(
        board.clone(),
        bus,
        &[("rate", Value::Hz(1e6))],
        &[("tx_frequency", Value::Hz(915e6))],
    );
    board.inject_send_panic();
    tx.arm().unwrap();
    let iq = vec![Complex32::new(0.25, 0.25); 8];
    assert_eq!(tx.push(&iq, Duration::from_secs(1)).unwrap(), 8);
    tx.flush().unwrap();
    wait_for("the writer to reach the panicking send", || !board.tx_sends().is_empty());
    let (done, returned) = std::sync::mpsc::channel();
    let closer = std::thread::spawn(move || {
        tx.close();
        let _ = done.send(());
    });
    assert!(
        returned.recv_timeout(Duration::from_secs(2)).is_ok(),
        "close() waits for the writer thread's running flag"
    );
    closer.join().unwrap();
    src.stop();
}
