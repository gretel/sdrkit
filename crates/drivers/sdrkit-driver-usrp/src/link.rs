//! One open USRP B2xx board as the driver work with it: what the device says, the receive settings in force, the
//! receive stream worker that converts its `Complex<f32>` buffers to `Cs16` in the ring(s), and the readings it
//! reports.
//!
//! The hardware bring-up lives in the vendored `usrp_b2xx` crate behind [`Board`]; the driver's control path talks
//! only to that trait, so the settings mapping, layout and worker logic are tested with a fake board.

use crate::error::device_error;
use crate::{
    Antenna, GainMode2, Receivers, UsrpSetting, GAIN2, GAIN_MODE, GAIN_MODE2, IMAGES, RECEIVERS,
    ANTENNA, DC_REMOVAL,
};
use sdrkit_core::{Complex32, Hz, Results, SettingSet, Values};
use sdrkit_driver_core::runner::{Radio, RadioStream, Sink, StreamCtx};
use sdrkit_driver_core::sample;
use sdrkit_driver_core::{
    own_id, Capabilities, DriverError, RadioSetting, RateLimits, RingStats, RingWriter, StreamLayout,
    AGC, BANDWIDTH, CENTRE, GAIN, RATE,
};
use sdrkit_driver_usb::{Speed, UsbDeviceInfo, UsbError};
use sdrkit_graph::stream::SampleType;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use usrp_b2xx::clock::{MAX_SAMPLE_RATE_1CH, MAX_SAMPLE_RATE_2CH, MIN_SAMPLE_RATE};
use usrp_b2xx::rfic::{MAX_BW, MAX_RX_GAIN, MIN_BW};
use usrp_b2xx::{
    Channel, Direction, Error as DeviceError, GainMode as ChipGainMode, Identity, Product,
    RxBuffer, RxPort, RxStats, RxStream,
};

/// The lowest frequency the board is specified for, in Hz.
pub const MIN_FREQ_HZ: Hz = 70e6;
/// The highest frequency the board is specified for, in Hz.
pub const MAX_FREQ_HZ: Hz = 6e9;
/// The lowest sample rate per channel, in Hz.
pub const MIN_RATE_HZ: Hz = MIN_SAMPLE_RATE;
/// The highest sample rate with one receiver active, in Hz.
pub const MAX_RATE_1CH_HZ: Hz = MAX_SAMPLE_RATE_1CH;
/// The highest sample rate with two receivers active, in Hz.
pub const MAX_RATE_2CH_HZ: Hz = MAX_SAMPLE_RATE_2CH;
/// The narrowest analogue filter width, in Hz.
pub const MIN_BW_HZ: Hz = MIN_BW;
/// The widest analogue filter width, in Hz.
pub const MAX_BW_HZ: Hz = MAX_BW;
/// The highest receive gain, in dB.
pub const MAX_GAIN_DB: f64 = MAX_RX_GAIN;
/// The sample rate used when the setting is 0 (automatic).
pub const DEFAULT_RATE_HZ: Hz = usrp_b2xx::device::DEFAULT_SAMPLE_RATE;
/// The longest wait of one receive read; the worker looks for a stop between reads.
pub const READ_SLICE: Duration = Duration::from_millis(20);
/// The longest wait of a paused receive worker between checks for a stop; the gate's condvar wakes it as soon as
/// the pause ends.
const PAUSE_POLL: Duration = Duration::from_millis(20);
/// How long the polled device readings (LO lock, RX alignment) are kept before they are read again, s.
const READINGS_REFRESH: Duration = Duration::from_secs(1);

/// The usual rates the board offers.
pub const COMMON_RATES_HZ: &[Hz] = &[
    1e6, 2e6, 4e6, 5.76e6, 8e6, 10e6, 12.5e6, 16e6, 20e6, 30.72e6, 61.44e6,
];
/// The usual analogue filter widths the board offers.
pub const COMMON_BANDWIDTHS_HZ: &[Hz] = &[
    0.2e6, 0.5e6, 1e6, 2e6, 5e6, 10e6, 20e6, 40e6, 56e6,
];

/// What the board is, read when it opens.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// Identity from the board EEPROM.
    pub identity: Identity,
    /// FPGA compatibility number `(major, minor)`.
    pub fpga_version: (u16, u16),
    /// FX3 firmware compatibility number `(major, minor)`.
    pub firmware_version: (u8, u8),
    /// The negotiated USB speed.
    pub speed: Speed,
    /// The number of RF channels on this board (1 or 2).
    pub channels: usize,
}

/// The operations the driver uses on an open board. The real implementation wraps [`usrp_b2xx::Device`]; tests
/// substitute a fake.
pub(crate) trait Board: Send + Sync {
    /// What the board is.
    fn facts(&self) -> Facts;
    /// Sets the sample rate, in samples per second.
    fn set_sample_rate(&self, sps: f64) -> Result<(), DeviceError>;
    /// Tunes the receive LO.
    fn set_rx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError>;
    /// Sets the receive gain of `ch` in dB.
    fn set_rx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError>;
    /// Sets the receive gain mode of `ch`.
    fn set_rx_gain_mode(&self, ch: Channel, mode: ChipGainMode) -> Result<(), DeviceError>;
    /// Sets the receive analogue filter width in Hz.
    fn set_rx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError>;
    /// Selects the receive RF port of `ch`.
    fn set_rx_port(&self, ch: Channel, port: RxPort) -> Result<(), DeviceError>;
    /// True when the synthesizer of `direction` reports lock.
    fn lo_locked(&self, direction: Direction) -> Result<bool, DeviceError>;
    /// The last sample alignment calibration: loopback delay and added delay per channel.
    fn rx_alignment(&self) -> Option<[(usize, u8); 2]>;
    /// Sample-clock ticks per sample at the current rate.
    fn ticks_per_sample(&self) -> u32;
    /// Starts continuous reception on `ch`.
    fn start_rx(&self, ch: &[Channel]) -> Result<Box<dyn RxRead>, DeviceError>;
    /// Tunes the transmit LO.
    fn set_tx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError>;
    /// Sets the transmit analogue filter width in Hz.
    fn set_tx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError>;
    /// Sets the transmit gain of `ch` in dB.
    fn set_tx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError>;
    /// Enables exactly the given transmit chains and disables the others.
    fn set_tx_channels(&self, ch: &[Channel]) -> Result<(), DeviceError>;
    /// Starts a continuous transmit stream on `ch`.
    fn start_tx(&self, ch: &[Channel]) -> Result<Box<dyn TxFeed>, DeviceError>;
}

/// A running transmit stream from a [`Board`].
pub(crate) trait TxFeed: Send {
    /// Queues one slice of samples per channel, all of the same length.
    fn send(&mut self, iq: &[&[Complex32]]) -> Result<(), DeviceError>;
    /// Ends the burst with an end-of-burst marker and waits for its acknowledgement.
    fn finish(&mut self) -> Result<(), DeviceError>;
}

/// A running receive stream from a [`Board`].
pub(crate) trait RxRead: Send {
    /// Waits up to `timeout` for the next buffer; `Ok(None)` when none arrived.
    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<RxBuffer>, DeviceError>;
    /// The receive counters of the stream.
    fn stats(&self) -> RxStats;
    /// Stops the stream and waits for its receive path to be released.
    fn stop(&mut self);
}

/// A real opened board: its device and the bus description it was opened with.
pub(crate) struct UsrpBoard {
    /// The vendored crate's device handle.
    pub device: usrp_b2xx::Device,
    /// The device as the USB bus listed it.
    pub info: UsbDeviceInfo,
}

/// The vendored crate's receive stream behind [`RxRead`], keeping the timeout read for a prompt stop.
struct CrateRx {
    stream: Option<RxStream>,
}

impl RxRead for CrateRx {
    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<RxBuffer>, DeviceError> {
        self.stream
            .as_mut()
            .ok_or(DeviceError::StreamClosed)?
            .recv_timeout(timeout)
    }

    fn stats(&self) -> RxStats {
        self.stream.as_ref().map(RxStream::stats).unwrap_or_default()
    }

    fn stop(&mut self) {
        if let Some(s) = self.stream.take() {
            s.stop();
        }
    }
}

impl Drop for CrateRx {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The vendored crate's transmit stream behind [`TxFeed`].
struct CrateTx {
    stream: Option<usrp_b2xx::TxStream>,
}

impl TxFeed for CrateTx {
    fn send(&mut self, iq: &[&[Complex32]]) -> Result<(), DeviceError> {
        self.stream
            .as_mut()
            .ok_or(DeviceError::StreamClosed)?
            .send(iq)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        let stream = self.stream.take().ok_or(DeviceError::StreamClosed)?;
        stream.finish()
    }
}

impl Board for UsrpBoard {
    fn facts(&self) -> Facts {
        Facts {
            identity: self.device.identity().clone(),
            fpga_version: self.device.fpga_version(),
            firmware_version: self.device.firmware_version(),
            speed: self.info.speed,
            channels: self.device.num_channels(),
        }
    }

    fn set_sample_rate(&self, sps: f64) -> Result<(), DeviceError> {
        self.device.set_sample_rate(sps)
    }

    fn set_rx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.device.set_rx_frequency(ch, hz)
    }

    fn set_rx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError> {
        self.device.set_rx_gain(ch, db)
    }

    fn set_rx_gain_mode(&self, ch: Channel, mode: ChipGainMode) -> Result<(), DeviceError> {
        self.device.set_rx_gain_mode(ch, mode)
    }

    fn set_rx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.device.set_rx_bandwidth(ch, hz)
    }

    fn set_rx_port(&self, ch: Channel, port: RxPort) -> Result<(), DeviceError> {
        self.device.set_rx_port(ch, port)
    }

    fn lo_locked(&self, direction: Direction) -> Result<bool, DeviceError> {
        self.device.lo_locked(direction)
    }

    fn rx_alignment(&self) -> Option<[(usize, u8); 2]> {
        self.device.rx_alignment()
    }

    fn ticks_per_sample(&self) -> u32 {
        self.device.ticks_per_sample()
    }

    fn start_rx(&self, ch: &[Channel]) -> Result<Box<dyn RxRead>, DeviceError> {
        Ok(Box::new(CrateRx {
            stream: Some(self.device.start_rx(ch)?),
        }))
    }

    fn set_tx_frequency(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.device.set_tx_frequency(ch, hz)
    }

    fn set_tx_bandwidth(&self, ch: Channel, hz: f64) -> Result<(), DeviceError> {
        self.device.set_tx_bandwidth(ch, hz)
    }

    fn set_tx_gain(&self, ch: Channel, db: f64) -> Result<(), DeviceError> {
        self.device.set_tx_gain(ch, db)
    }

    fn set_tx_channels(&self, ch: &[Channel]) -> Result<(), DeviceError> {
        self.device.set_tx_channels(ch)
    }

    fn start_tx(&self, ch: &[Channel]) -> Result<Box<dyn TxFeed>, DeviceError> {
        Ok(Box::new(CrateTx {
            stream: Some(self.device.start_tx(ch)?),
        }))
    }
}

/// The second ring of a two-receiver (`receivers=both`) stream, handed from the source to its radio and back.
pub(crate) type AuxRing = Arc<Mutex<Option<RingWriter>>>;

/// Locks `m`, also after a panic of another holder.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The items of the settings that need the stream stopped and started again with a new layout or images.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RestartKey {
    /// The requested sample rate.
    pub rate: Hz,
    /// The receivers in the stream.
    pub receivers: Receivers,
    /// The images folder.
    pub images: String,
}

impl RestartKey {
    /// The restart key of `values`.
    pub fn of(values: &Values) -> RestartKey {
        RestartKey {
            rate: values.get(&RATE),
            receivers: values.get(&RECEIVERS),
            images: values.get(&IMAGES).trim().to_owned(),
        }
    }
}

/// The hand-over of a half-duplex board between receive and transmit: the transmitter asks the receive worker
/// to release the crate's receive stream before a two-channel transmit stream starts (1 RX + 2 TX is not valid on
/// the hardware), and asks it to start again after the transmitter disarms.
#[derive(Default)]
pub(crate) struct RxGate {
    inner: Mutex<RxGateState>,
    cv: Condvar,
}

#[derive(Default)]
struct RxGateState {
    /// The receive worker has the crate's receive stream open.
    rx_open: bool,
    /// The receive worker released the receive stream and waits for the pause to end.
    rx_paused: bool,
    /// The transmitter asks the receive stream to release the board.
    pause_requested: bool,
    /// The transmitter holds the board in half-duplex mode.
    tx_active: bool,
}

impl RxGate {
    /// The receive worker opens its crate receive stream.
    pub fn rx_begin(&self) {
        let mut g = lock(&self.inner);
        g.rx_open = true;
        g.rx_paused = false;
        self.cv.notify_all();
    }

    /// The receive worker has closed its crate receive stream.
    pub fn rx_end(&self) {
        let mut g = lock(&self.inner);
        g.rx_open = false;
        g.rx_paused = false;
        self.cv.notify_all();
    }

    /// Asks the receive worker to release the board and waits until the crate's receive stream is closed.
    pub fn request_pause(&self) {
        let mut g = lock(&self.inner);
        g.pause_requested = true;
        g.tx_active = true;
        self.cv.notify_all();
        while g.rx_open && !g.rx_paused {
            g = self
                .cv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// The receive worker has stopped the crate's receive stream and waits for the transmitter.
    pub fn mark_paused(&self) {
        let mut g = lock(&self.inner);
        g.rx_paused = true;
        self.cv.notify_all();
    }

    /// The receive worker started its crate receive stream again.
    pub fn mark_resumed(&self) {
        let mut g = lock(&self.inner);
        g.rx_paused = false;
        self.cv.notify_all();
    }

    /// Ends the pause: the transmitter went off air and the receive worker may start again.
    pub fn release_pause(&self) {
        let mut g = lock(&self.inner);
        g.pause_requested = false;
        g.tx_active = false;
        self.cv.notify_all();
    }

    /// Waits until the pause ends or `timeout` passes. Returns true when the receive worker may open its stream
    /// again, false when the timeout expired during the pause. [`RxGate::release_pause`] wakes it at once.
    pub fn wait_pause_end(&self, timeout: Duration) -> bool {
        let g = lock(&self.inner);
        if !g.pause_requested {
            return true;
        }
        let (g, _) = self
            .cv
            .wait_timeout(g, timeout)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !g.pause_requested
    }

    /// True while the transmitter asks the receive worker to pause.
    pub fn wants_pause(&self) -> bool {
        lock(&self.inner).pause_requested
    }

    /// True while the transmitter holds the board in half-duplex mode.
    pub fn tx_active(&self) -> bool {
        lock(&self.inner).tx_active
    }
}

/// State shared by the radio, its stream worker and the runner's hooks.
pub(crate) struct RadioShared {
    /// The settings that the open radio has in force; a change that differs needs a restart.
    pub restart: Mutex<RestartKey>,
    /// The latest receive counters.
    pub counters: Mutex<RxStats>,
    /// The second ring of `receivers=both`.
    pub aux: AuxRing,
    /// The counters of the second ring, for its DC removal.
    pub aux_stats: Mutex<Option<Arc<RingStats>>>,
    /// The board open now, for the transmitter.
    pub board: Mutex<Option<Arc<dyn Board>>>,
    /// The receive settings in force: the receive rate and receivers the transmitter follows.
    pub rx_config: Mutex<RxConfig>,
    /// Hand-over between receive and transmit on a half-duplex layout.
    pub gate: RxGate,
    /// Transmit fault reports since the source opened (for the loss report).
    pub tx_faults: AtomicU64,
    /// The link was lost (an unplug seen while streaming or transmitting).
    pub link_lost: AtomicBool,
}

impl RadioShared {
    /// Shared state with no stream started yet.
    pub fn new(aux: AuxRing) -> Self {
        RadioShared {
            restart: Mutex::new(RestartKey {
                rate: 0.0,
                receivers: Receivers::One,
                images: String::new(),
            }),
            counters: Mutex::new(RxStats::default()),
            aux,
            aux_stats: Mutex::new(None),
            board: Mutex::new(None),
            rx_config: Mutex::new(RxConfig::default()),
            gate: RxGate::default(),
            tx_faults: AtomicU64::new(0),
            link_lost: AtomicBool::new(false),
        }
    }

    /// The board open now.
    pub fn board(&self) -> Option<Arc<dyn Board>> {
        lock(&self.board).clone()
    }

    /// The receive settings in force.
    pub fn rx_config(&self) -> RxConfig {
        lock(&self.rx_config).clone()
    }
}

/// The receive settings, resolved from the values of a radio.
#[derive(Clone, Debug, PartialEq)]
pub struct RxConfig {
    /// Centre frequency in Hz.
    pub centre: Hz,
    /// Sample rate per receiver in Hz.
    pub rate: Hz,
    /// Analogue filter width in Hz (from the rate when the setting is 0).
    pub bandwidth: Hz,
    /// Gain of receiver A in dB.
    pub gain: f64,
    /// Gain of receiver B in dB (channel A's when the setting follows it).
    pub gain2: f64,
    /// Gain mode of receiver A.
    pub gainmode: ChipGainMode,
    /// Gain mode of receiver B (channel A's when the setting follows it).
    pub gainmode2: ChipGainMode,
    /// Receive RF port of channel A.
    pub antenna: RxPort,
    /// How the receivers lie in the ring(s).
    pub receivers: Receivers,
    /// Images folder, trimmed; empty for the search order.
    pub images: String,
    /// Software DC removal of the ring.
    pub dc_removal: bool,
}

impl Default for RxConfig {
    fn default() -> Self {
        RxConfig {
            centre: 100e6,
            rate: DEFAULT_RATE_HZ,
            bandwidth: 1e6,
            gain: 30.0,
            gain2: 30.0,
            gainmode: ChipGainMode::Manual,
            gainmode2: ChipGainMode::Manual,
            antenna: RxPort::Rx2,
            receivers: Receivers::One,
            images: String::new(),
            dc_removal: true,
        }
    }
}

impl RxConfig {
    /// The settings of `values` for a board with `facts`.
    ///
    /// # Errors
    ///
    /// [`DriverError::Refused`] for a two-channel layout on a one-channel board, a frequency outside 70 MHz to 6 GHz,
    /// a rate outside the limits for the receivers active, a filter width outside its limits, or a gain outside the
    /// receive gain range of the crate.
    pub fn from_values(values: &Values, facts: &Facts) -> Result<RxConfig, DriverError> {
        let receivers = values.get(&RECEIVERS);
        if receivers != Receivers::One && facts.channels < 2 {
            return Err(DriverError::Refused {
                id: own_id(UsrpSetting::Receivers),
            });
        }
        let centre = values.get(&CENTRE);
        if !centre.is_finite() || !(MIN_FREQ_HZ..=MAX_FREQ_HZ).contains(&centre) {
            return Err(DriverError::Refused {
                id: RadioSetting::Centre.id(),
            });
        }
        let asked_rate = values.get(&RATE);
        let rate = if asked_rate > 0.0 {
            asked_rate
        } else {
            DEFAULT_RATE_HZ
        };
        let max_rate = max_rate_hz(receivers);
        if !rate.is_finite() || rate < MIN_RATE_HZ || rate > max_rate {
            return Err(DriverError::Refused {
                id: RadioSetting::Rate.id(),
            });
        }
        let bw_set = values.get(&BANDWIDTH);
        if !bw_set.is_finite()
            || bw_set < 0.0
            || (bw_set > 0.0 && !(MIN_BW_HZ..=MAX_BW_HZ).contains(&bw_set))
        {
            return Err(DriverError::Refused {
                id: RadioSetting::Bandwidth.id(),
            });
        }
        let bandwidth = if bw_set > 0.0 {
            bw_set
        } else {
            rate.clamp(MIN_BW_HZ, MAX_BW_HZ)
        };
        let gain = values.get(&GAIN);
        if !gain.is_finite() || !(0.0..=MAX_GAIN_DB).contains(&gain) {
            return Err(DriverError::Refused {
                id: RadioSetting::Gain.id(),
            });
        }
        let gain2_set = values.get(&GAIN2);
        if !gain2_set.is_finite()
            || (gain2_set != -1.0 && !(0.0..=MAX_GAIN_DB).contains(&gain2_set))
        {
            return Err(DriverError::Refused {
                id: own_id(UsrpSetting::Gain2),
            });
        }
        let gain2 = if gain2_set < 0.0 { gain } else { gain2_set };
        let agc = values.get(&AGC);
        let gainmode = if agc {
            values.get(&GAIN_MODE).chip()
        } else {
            ChipGainMode::Manual
        };
        let gainmode2 = if !agc {
            ChipGainMode::Manual
        } else {
            match values.get(&GAIN_MODE2) {
                GainMode2::Follow => gainmode,
                m => m.chip(),
            }
        };
        let antenna = match values.get(&ANTENNA) {
            Antenna::Rx2 => RxPort::Rx2,
            Antenna::TxRx => RxPort::TxRx,
        };
        Ok(RxConfig {
            centre,
            rate,
            bandwidth,
            gain,
            gain2,
            gainmode,
            gainmode2,
            antenna,
            receivers,
            images: values.get(&IMAGES).trim().to_owned(),
            dc_removal: values.get(&DC_REMOVAL),
        })
    }
}

/// The highest rate per channel for `receivers`.
pub(crate) fn max_rate_hz(receivers: Receivers) -> Hz {
    match receivers {
        Receivers::One => MAX_RATE_1CH_HZ,
        Receivers::Both | Receivers::Interleaved => MAX_RATE_2CH_HZ,
    }
}

/// The rate of the ring(s) for a sample rate per receiver.
pub(crate) fn ring_rate_hz(config: &RxConfig) -> Hz {
    match config.receivers {
        Receivers::Interleaved => config.rate * 2.0,
        _ => config.rate,
    }
}

/// A device model's name for people.
pub fn product_name(product: Product) -> &'static str {
    match product {
        Product::B200 => "B200",
        Product::B210 => "B210",
        Product::B200Mini => "B200mini",
        Product::B205Mini => "B205mini",
        Product::B206Mini => "B206mini",
    }
}

/// A name for the board from its identity.
pub fn identity_name(identity: &Identity) -> String {
    let product = product_name(identity.product);
    let name = identity.name.trim();
    if name.is_empty() {
        format!("USRP {product} rev {}", identity.revision)
    } else if name.to_ascii_uppercase().contains("USRP") {
        name.to_owned()
    } else {
        format!("USRP {product} ({name})")
    }
}

/// The name of a USB speed for people.
pub fn speed_text(speed: Speed) -> &'static str {
    match speed {
        Speed::Unknown => "unknown",
        Speed::Low => "low speed (1.5 Mbit/s)",
        Speed::Full => "full speed (12 Mbit/s)",
        Speed::High => "high speed (480 Mbit/s)",
        Speed::Super => "SuperSpeed (5 Gbit/s)",
        Speed::SuperPlus => "SuperSpeed+ (10 Gbit/s)",
    }
}

/// The cached device readings that take a control transfer: when they were read, the LO lock and the RX alignment.
type CachedReadings = (Instant, Option<bool>, Option<[(usize, u8); 2]>);

/// The receive side of an open board, as the shared runner drives it.
pub struct UsrpRadio {
    board: Arc<dyn Board>,
    facts: Facts,
    shared: Arc<RadioShared>,
    config: Mutex<RxConfig>,
    /// The cached readings that take a control transfer.
    readings: Option<CachedReadings>,
}

impl UsrpRadio {
    /// A radio over `board` sharing its counters and restart key with the rest of the open board.
    pub fn new(board: Arc<dyn Board>, shared: Arc<RadioShared>) -> Self {
        let facts = board.facts();
        *lock(&shared.board) = Some(board.clone());
        shared.link_lost.store(false, Ordering::Release);
        UsrpRadio {
            board,
            facts,
            shared,
            config: Mutex::new(RxConfig::default()),
            readings: None,
        }
    }

    /// Applies every setting to the board.
    fn apply_all(&self, new: &RxConfig) -> Result<(), DriverError> {
        self.board
            .set_sample_rate(new.rate)
            .map_err(device_error)?;
        self.board
            .set_rx_frequency(Channel::A, new.centre)
            .map_err(device_error)?;
        self.board
            .set_rx_bandwidth(Channel::A, new.bandwidth)
            .map_err(device_error)?;
        self.board
            .set_rx_port(Channel::A, new.antenna)
            .map_err(device_error)?;
        self.board
            .set_rx_gain_mode(Channel::A, new.gainmode)
            .map_err(device_error)?;
        self.board
            .set_rx_gain(Channel::A, new.gain)
            .map_err(device_error)?;
        if new.receivers != Receivers::One {
            self.board
                .set_rx_gain_mode(Channel::B, new.gainmode2)
                .map_err(device_error)?;
            self.board
                .set_rx_gain(Channel::B, new.gain2)
                .map_err(device_error)?;
        }
        Ok(())
    }

    /// Sends only what changed from `old` to `new` while the stream runs.
    fn apply_live(&self, old: &RxConfig, new: &RxConfig) -> Result<(), DriverError> {
        if new.rate != old.rate {
            return Err(DriverError::Refused {
                id: RadioSetting::Rate.id(),
            });
        }
        if new.receivers != old.receivers {
            return Err(DriverError::Refused {
                id: own_id(UsrpSetting::Receivers),
            });
        }
        if new.images != old.images {
            return Err(DriverError::Refused {
                id: own_id(UsrpSetting::Images),
            });
        }
        if new.centre != old.centre {
            self.board
                .set_rx_frequency(Channel::A, new.centre)
                .map_err(device_error)?;
        }
        if new.bandwidth != old.bandwidth {
            self.board
                .set_rx_bandwidth(Channel::A, new.bandwidth)
                .map_err(device_error)?;
        }
        if new.antenna != old.antenna {
            self.board
                .set_rx_port(Channel::A, new.antenna)
                .map_err(device_error)?;
        }
        if new.gainmode != old.gainmode {
            self.board
                .set_rx_gain_mode(Channel::A, new.gainmode)
                .map_err(device_error)?;
        }
        if new.gain != old.gain {
            self.board
                .set_rx_gain(Channel::A, new.gain)
                .map_err(device_error)?;
        }
        if new.receivers != Receivers::One {
            if new.gainmode2 != old.gainmode2 {
                self.board
                    .set_rx_gain_mode(Channel::B, new.gainmode2)
                    .map_err(device_error)?;
            }
            if new.gain2 != old.gain2 {
                self.board
                    .set_rx_gain(Channel::B, new.gain2)
                    .map_err(device_error)?;
            }
        }
        Ok(())
    }
}

impl Radio for UsrpRadio {
    type Stream = UsrpStream;

    /// Not live: applies every setting to the board. Live: sends only what changed. The runner's hook has already
    /// turned a change of rate, receivers or images into a restart, so those never arrive live.
    fn configure(&mut self, values: &Values, live: bool) -> Result<String, DriverError> {
        let new = RxConfig::from_values(values, &self.facts)?;
        let old = lock(&self.config).clone();
        if live {
            self.apply_live(&old, &new)?;
        } else {
            self.apply_all(&new)?;
        }
        *lock(&self.config) = new.clone();
        *lock(&self.shared.rx_config) = new;
        *lock(&self.shared.restart) = RestartKey::of(values);
        self.readings = None;
        if let Some(stats) = lock(&self.shared.aux_stats).clone() {
            sdrkit_driver_core::dc::follow(&stats, values);
        }
        Ok(String::new())
    }

    fn stream(&mut self, _abort: &Arc<sdrkit_driver_core::net::Abort>) -> Result<UsrpStream, DriverError> {
        if self.shared.gate.tx_active() {
            return Err(DriverError::Busy);
        }
        let config = lock(&self.config).clone();
        let channels: Vec<Channel> = match config.receivers {
            Receivers::One => vec![Channel::A],
            Receivers::Both | Receivers::Interleaved => vec![Channel::A, Channel::B],
        };
        *lock(&self.shared.counters) = RxStats::default();
        let reader = self.board.start_rx(&channels).map_err(device_error)?;
        // The start may calibrate the alignment of two channels; read the device readings again.
        self.readings = None;
        self.shared.gate.rx_begin();
        let aux = if config.receivers == Receivers::Both {
            if let Some(stats) = lock(&self.shared.aux_stats).clone() {
                stats.set_dc_removal(config.dc_removal);
                stats.restart_dc();
            }
            lock(&self.shared.aux).take()
        } else {
            None
        };
        Ok(UsrpStream::new(
            self.board.clone(),
            self.shared.clone(),
            &config,
            channels,
            reader,
            aux,
        ))
    }

    fn close(&mut self) {
        lock(&self.shared.board).take();
    }

    /// The rate of the ring(s): twice the rate per receiver for the interleaved layout.
    fn rate_hz(&self) -> Hz {
        ring_rate_hz(&lock(&self.config))
    }

    fn centre_hz(&self) -> Hz {
        lock(&self.config).centre
    }

    fn capabilities(&self) -> Capabilities {
        let receivers = lock(&self.config).receivers;
        let max_rate = max_rate_hz(receivers);
        Capabilities {
            name: identity_name(&self.facts.identity),
            rates: RateLimits {
                min_hz: MIN_RATE_HZ,
                max_hz: max_rate,
                ranges: vec![(MIN_RATE_HZ, max_rate)],
                steady_hz: None,
            },
            min_freq_hz: MIN_FREQ_HZ,
            max_freq_hz: MAX_FREQ_HZ,
            gain_db: Some((0.0, MAX_GAIN_DB, 1.0)),
            bandwidth_hz: Some((MIN_BW_HZ, MAX_BW_HZ)),
            has_agc: true,
            transmit: Some(crate::tx::tx_limits(self.facts.channels)),
            has_bias_tee: false,
            realtime: true,
            common_rates_hz: COMMON_RATES_HZ.to_vec(),
            common_bandwidths_hz: COMMON_BANDWIDTHS_HZ.to_vec(),
            gain_steps_db: Vec::new(),
        }
    }

    fn sample_type(&self) -> SampleType {
        SampleType::Cs16
    }

    /// The restart hook handles a rate change as [`Retuned::NeedsRestart`](sdrkit_driver_core::Retuned), so the runner
    /// never restarts the stream behind the hook's back.
    fn live_rate_change(&self) -> bool {
        true
    }

    fn check(&self, values: &Values) -> Result<(), DriverError> {
        RxConfig::from_values(values, &self.facts).map(|_| ())
    }

    fn status(&self) -> String {
        let c = lock(&self.config);
        let what = match c.receivers {
            Receivers::One => "",
            Receivers::Both => " x 2",
            Receivers::Interleaved => " x 2 interleaved",
        };
        format!(
            "{} {} MS/s{what} at {} MHz",
            identity_name(&self.facts.identity),
            sdrkit_driver_core::fmt_m(c.rate),
            sdrkit_driver_core::fmt_m(c.centre)
        )
    }

    fn readings(&mut self, results: &mut Results) {
        let now = Instant::now();
        let stale = match &self.readings {
            Some((at, _, _)) => now.duration_since(*at) >= READINGS_REFRESH,
            None => true,
        };
        if stale {
            let locked = self.board.lo_locked(Direction::Rx).ok();
            let alignment = self.board.rx_alignment();
            self.readings = Some((now, locked, alignment));
        }
        let (_, locked, alignment) = self.readings.unwrap_or((now, None, None));
        let counters = *lock(&self.shared.counters);
        crate::write_readings(&self.facts, counters, locked, alignment, results);
    }
}

/// The receive stream worker: a buffer at a time from the board's receive stream, converted from `Complex<f32>` to
/// `Cs16` and written into the ring(s).
pub struct UsrpStream {
    board: Arc<dyn Board>,
    shared: Arc<RadioShared>,
    layout: StreamLayout,
    active: usize,
    channels: Vec<Channel>,
    rate: Hz,
    reader: Option<Box<dyn RxRead>>,
    aux: Option<RingWriter>,
    /// Buffers waiting for the other channel in the interleaved layout, per channel in arrival order.
    pending: [VecDeque<RxBuffer>; 2],
    /// Receive counters of the crate streams that `pause` already stopped.
    stats_base: RxStats,
    last: [Option<(u64, usize)>; 2],
    pending_gap: bool,
    pending_seen: usize,
    /// Device-timestamp spans (ticks) whose loss was already reported, merged and sorted, so an unpaired buffer
    /// dropped in the same interval after a gap is not counted twice in the interleaved layout.
    gap_spans: Vec<(u64, u64)>,
    ticks_per_sample: u32,
    bytes: Vec<u8>,
    scratch: Vec<sdrkit_core::Complex32>,
}

impl UsrpStream {
    fn new(
        board: Arc<dyn Board>,
        shared: Arc<RadioShared>,
        config: &RxConfig,
        channels: Vec<Channel>,
        reader: Box<dyn RxRead>,
        aux: Option<RingWriter>,
    ) -> Self {
        let layout = config.receivers.layout();
        let ticks_per_sample = board.ticks_per_sample().max(1);
        let active = channels.len();
        UsrpStream {
            board,
            shared,
            layout,
            active,
            channels,
            rate: config.rate,
            reader: Some(reader),
            aux,
            pending: [VecDeque::new(), VecDeque::new()],
            stats_base: RxStats::default(),
            last: [None, None],
            pending_gap: false,
            pending_seen: 0,
            gap_spans: Vec::new(),
            ticks_per_sample,
            bytes: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// Releases the crate's receive stream while a half-duplex transmitter holds the board, then starts it again
    /// when the transmitter disarms. Returns false when the stream is stopping while paused.
    fn pause(&mut self, sink: &mut Sink, ctx: &StreamCtx) -> Result<bool, DriverError> {
        let paused_at = Instant::now();
        if let Some(mut r) = self.reader.take() {
            r.stop();
            self.stats_base = add_stats(self.stats_base, r.stats());
            *lock(&self.shared.counters) = self.stats_base;
        }
        self.pending = [VecDeque::new(), VecDeque::new()];
        self.last = [None, None];
        self.pending_gap = false;
        self.pending_seen = 0;
        self.gap_spans.clear();
        self.shared.gate.mark_paused();
        loop {
            if ctx.stopping() || sink.closed() {
                return Ok(false);
            }
            if self.shared.gate.wait_pause_end(PAUSE_POLL) {
                break;
            }
        }
        if ctx.stopping() || sink.closed() {
            return Ok(false);
        }
        let reader = match self.board.start_rx(&self.channels) {
            Ok(r) => r,
            Err(_) if ctx.stopping() || sink.closed() => return Ok(false),
            Err(e) => {
                if matches!(e, DeviceError::Usb(UsbError::Unplugged | UsbError::NoDevice)) {
                    self.shared.link_lost.store(true, Ordering::Release);
                }
                return Err(device_error(e));
            }
        };
        self.reader = Some(reader);
        self.shared.gate.mark_resumed();
        let gap = (paused_at.elapsed().as_secs_f64() * self.rate).round().max(0.0) as u64;
        sink.deliberate_gap(gap);
        Ok(true)
    }

    fn update_stats(&self) {
        let current = self.reader.as_ref().map(|r| r.stats()).unwrap_or_default();
        *lock(&self.shared.counters) = add_stats(self.stats_base, current);
    }

    /// Device-timestamp span missing before `buf` on its channel, from two consecutive buffers.
    fn timestamp_gap(&self, ch: usize, buf: &RxBuffer) -> Option<(u64, u64)> {
        let (ts0, len0) = self.last[ch]?;
        let ts = buf.timestamp?;
        let step = u64::from(self.ticks_per_sample);
        let expected = ts0.saturating_add(len0 as u64 * step);
        (ts > expected).then_some((expected, ts))
    }

    /// Samples in the device-timestamp span `[start, end)` that no earlier report covered, and records the span so
    /// a second report over the same interval (an unpaired buffer dropped by `pair` after an overflow gap) is not
    /// counted twice.
    fn unreported_span(&mut self, start: u64, end: u64) -> u64 {
        let step = u64::from(self.ticks_per_sample.max(1));
        if end <= start {
            return 0;
        }
        let covered: u64 = self
            .gap_spans
            .iter()
            .map(|&(s, e)| e.min(end).saturating_sub(s.max(start)))
            .sum();
        self.gap_spans.push((start, end));
        self.gap_spans.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.gap_spans.len());
        for &(s, e) in &self.gap_spans {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        self.gap_spans = merged;
        (end - start - covered.min(end - start)) / step
    }

    /// Marks `samples` missing before the samples written next: a gap in the ring, counted as radio-side loss.
    ///
    /// On `Separate(2)` the gap is applied to both rings even when it was seen in only one channel's timestamps:
    /// both receivers share one clock and sample stream, so a missing device buffer is attributed to both channels.
    fn report_gap(&mut self, samples: u64, sink: &mut Sink) {
        if samples == 0 {
            return;
        }
        let ring_samples = match self.layout {
            StreamLayout::Interleaved(_) => samples.saturating_mul(2),
            _ => samples,
        };
        sink.lost(ring_samples);
        if let Some(aux) = &mut self.aux {
            aux.mark_gap(samples);
        }
    }

    fn encode_write(&mut self, samples: &[sdrkit_core::Complex32], sink: &mut Sink) {
        let bytes = &mut self.bytes;
        bytes.clear();
        sample::from_iq(SampleType::Cs16, samples, bytes);
        sink.write(bytes);
    }

    fn encode_aux(&mut self, samples: &[sdrkit_core::Complex32]) {
        let bytes = &mut self.bytes;
        bytes.clear();
        sample::from_iq(SampleType::Cs16, samples, bytes);
        if let Some(aux) = &mut self.aux {
            aux.write(bytes);
        }
    }

    /// Consumes the buffer: accounts for a gap before it, then writes its samples in the layout.
    fn handle_buffer(&mut self, buf: RxBuffer, sink: &mut Sink) {
        let ch = match buf.channel {
            Channel::A => 0,
            Channel::B => 1,
        };
        if ch >= self.active {
            return;
        }
        if self.pending_gap {
            let gap = self.timestamp_gap(ch, &buf);
            if let Some((start, end)) = gap {
                let missing = match self.layout {
                    StreamLayout::Interleaved(_) => self.unreported_span(start, end),
                    _ => (end - start) / u64::from(self.ticks_per_sample.max(1)),
                };
                self.report_gap(missing, sink);
                self.pending_gap = false;
                self.pending_seen = 0;
            } else {
                self.pending_seen += 1;
                if self.pending_seen >= self.active {
                    self.report_gap(1, sink);
                    self.pending_gap = false;
                    self.pending_seen = 0;
                }
            }
        }
        self.last[ch] = buf.timestamp.map(|t| (t, buf.samples.len()));
        let layout = self.layout;
        match layout {
            StreamLayout::Single => {
                if ch == 0 {
                    self.encode_write(&buf.samples, sink);
                }
            }
            StreamLayout::Separate(_) => {
                if ch == 0 {
                    self.encode_write(&buf.samples, sink);
                } else {
                    self.encode_aux(&buf.samples);
                }
            }
            StreamLayout::Interleaved(_) => {
                self.pending[ch].push_back(buf);
                self.pair(sink);
            }
        }
    }

    /// Writes pairs of channel A and channel B samples from `pending` into the one ring, in sample order. Each
    /// channel's buffers are consumed in arrival order, so a second buffer of one channel never overwrites the
    /// first; a buffer whose samples all lie before the other channel's next buffer cannot pair and is counted as
    /// lost.
    fn pair(&mut self, sink: &mut Sink) {
        let step = u64::from(self.ticks_per_sample.max(1));
        loop {
            if self.pending[0].is_empty() || self.pending[1].is_empty() {
                return;
            }
            // Drop (as lost) a front buffer that ends at or before the other channel's front timestamp.
            let ta = self.pending[0].front().and_then(|b| b.timestamp);
            let tb = self.pending[1].front().and_then(|b| b.timestamp);
            if let (Some(ta), Some(tb)) = (ta, tb) {
                if ta < tb {
                    let skip = ((tb - ta) / step) as usize;
                    let len = self.pending[0].front().map_or(0, |b| b.samples.len());
                    if skip >= len {
                        let a = self.pending[0].pop_front();
                        if let Some(a) = a {
                            let n = a.samples.len() as u64;
                            let missing = match a.timestamp {
                                Some(t) => self.unreported_span(t, t + n * step),
                                None => n,
                            };
                            self.report_gap(missing, sink);
                        }
                        continue;
                    }
                    if skip > 0 {
                        let a = self.pending[0].front_mut().expect("front buffer");
                        a.samples.drain(..skip);
                        a.timestamp = Some(ta + skip as u64 * step);
                    }
                } else if tb < ta {
                    let skip = ((ta - tb) / step) as usize;
                    let len = self.pending[1].front().map_or(0, |b| b.samples.len());
                    if skip >= len {
                        let b = self.pending[1].pop_front();
                        if let Some(b) = b {
                            let n = b.samples.len() as u64;
                            let missing = match b.timestamp {
                                Some(t) => self.unreported_span(t, t + n * step),
                                None => n,
                            };
                            self.report_gap(missing, sink);
                        }
                        continue;
                    }
                    if skip > 0 {
                        let b = self.pending[1].front_mut().expect("front buffer");
                        b.samples.drain(..skip);
                        b.timestamp = Some(tb + skip as u64 * step);
                    }
                }
            }
            let mut a = match self.pending[0].pop_front() {
                Some(b) => b,
                None => return,
            };
            let mut b = match self.pending[1].pop_front() {
                Some(b) => b,
                None => return,
            };
            let pair_ts = a.timestamp;
            let n = a.samples.len().min(b.samples.len());
            if n == 0 {
                // Empty buffers stay at the front so nothing is silently dropped.
                self.pending[0].push_front(a);
                self.pending[1].push_front(b);
                return;
            }
            self.scratch.clear();
            self.scratch.reserve(2 * n);
            for k in 0..n {
                self.scratch.push(a.samples[k]);
                self.scratch.push(b.samples[k]);
            }
            self.bytes.clear();
            sample::from_iq(SampleType::Cs16, &self.scratch, &mut self.bytes);
            sink.write(&self.bytes);
            if let Some(ts) = pair_ts {
                self.gap_spans.retain(|&(_, end)| end > ts);
            }
            if a.samples.len() > n {
                let tail = a.samples.split_off(n);
                let ts = a.timestamp.map(|t| t + n as u64 * step);
                self.pending[0].push_front(RxBuffer {
                    channel: Channel::A,
                    timestamp: ts,
                    samples: tail,
                });
            }
            if b.samples.len() > n {
                let tail = b.samples.split_off(n);
                let ts = b.timestamp.map(|t| t + n as u64 * step);
                self.pending[1].push_front(RxBuffer {
                    channel: Channel::B,
                    timestamp: ts,
                    samples: tail,
                });
            }
        }
    }
}

/// Adds the receive counters of two crate streams.
fn add_stats(a: RxStats, b: RxStats) -> RxStats {
    RxStats {
        device_overflows: a.device_overflows + b.device_overflows,
        lost_packets: a.lost_packets + b.lost_packets,
        queue_drops: a.queue_drops + b.queue_drops,
    }
}

impl RadioStream for UsrpStream {
    fn run(&mut self, sink: &mut Sink, ctx: &StreamCtx) -> Result<(), DriverError> {
        loop {
            if ctx.stopping() || sink.closed() {
                return Ok(());
            }
            if self.shared.gate.wants_pause() {
                if !self.pause(sink, ctx)? {
                    return Ok(());
                }
                continue;
            }
            let got = self
                .reader
                .as_mut()
                .ok_or(DeviceError::StreamClosed)
                .and_then(|r| r.recv_timeout(READ_SLICE));
            self.update_stats();
            match got {
                Ok(Some(buf)) => self.handle_buffer(buf, sink),
                Ok(None) => {}
                Err(DeviceError::Overflow) => {
                    self.pending_gap = true;
                    self.pending_seen = 0;
                }
                Err(e) => {
                    if ctx.stopping() || sink.closed() {
                        return Ok(());
                    }
                    if matches!(e, DeviceError::Usb(UsbError::Unplugged | UsbError::NoDevice)) {
                        self.shared.link_lost.store(true, Ordering::Release);
                    }
                    if matches!(e, DeviceError::StreamClosed) {
                        return Err(DriverError::Net(sdrkit_core::NetError::Closed));
                    }
                    return Err(device_error(e));
                }
            }
        }
    }
}

impl Drop for UsrpStream {
    fn drop(&mut self) {
        if let Some(mut r) = self.reader.take() {
            r.stop();
        }
        self.shared.gate.rx_end();
        if let Some(w) = self.aux.take() {
            let mut home = lock(&self.shared.aux);
            if home.is_none() {
                *home = Some(w);
            }
        }
    }
}
