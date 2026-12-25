//! The transmitter of a USRP B2xx: one logical output (A) that always opens the board's two transmit channels
//! `[A, B]` on a two-channel board (only `A` on a one-channel board) and zero-fills channel B, per the B210 rule.
//!
//! The crate's [`usrp_b2xx::TxStream`] does the framing, timed starts and end-of-burst acknowledgement. A writer thread
//! feeds it from a bounded sample queue: `push` only waits for room in that queue and for the device's own buffer, never
//! pacing by host time. Each burst starts at the crate's fixed future lead, `finish` sends the end-of-burst marker, and
//! `drain` waits for the burst acknowledgement or error report. The board is half duplex when the active receive
//! channels and the transmit channels add up to three (the crate's unsupported combination): a two-channel board with
//! `receivers=one` pauses the receive stream in `arm` (`1 RX + 2 TX`) and releases it in `disarm`. One receiver with
//! one transmit channel (`1 + 1`) and two receivers with two transmit channels (`2 + 2`) are full duplex.
//!
//! Counters and reports: each underflow report from the crate increments [`TxStats::underruns`] once; `underrun_samples`
//! stays 0 because the crate reports a gap without its length. A late start counts no underrun. The latest underflow or
//! late report is the transmitter's `problem` line and increments the source's `LossReport.radio_events`; no
//! `radio_lost` samples are fabricated for transmit faults.

use crate::error::{device_error, UsrpError};
use crate::link::{
    identity_name, Board, RadioShared, RxConfig, TxFeed, COMMON_RATES_HZ, MAX_BW_HZ, MAX_FREQ_HZ,
    MAX_RATE_1CH_HZ, MAX_RATE_2CH_HZ, MIN_BW_HZ, MIN_FREQ_HZ, MIN_RATE_HZ,
};
use sdrkit_core::publish::field;
use sdrkit_core::{
    Complex32, Hz, Results, Setting, SettingId, SettingSet, Values,
};
use sdrkit_driver_core::{
    tx_schema, Doing, DriverError, RateLimits, Transmitter, TxCapabilities, TxLimits, TxSetting,
    TxState, TxStats, TX_BANDWIDTH, TX_FREQUENCY, TX_POWER, TX_RATE,
};
use sdrkit_driver_usb::UsbError;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use usrp_b2xx::rfic::MAX_TX_GAIN;
use usrp_b2xx::stream::TX_SAMPLES_PER_PACKET;
use usrp_b2xx::{Channel, Error as DeviceError, RxPort};

/// The antenna port selection for transmit. The board has one antenna switch shared by both directions, and its
/// transmit output is always on the TX/RX port; the selection is applied through the crate's port control.
pub const TX_ANTENNA: Setting<field::Choice<TxAntenna>> =
    Setting::choice("tx_antenna", "Transmit antenna", TxAntenna::TxRx).help(
        "The shared antenna switch selection, applied through the receive port control: TX/RX (the transmit \
         output) or RX2. Transmission itself always leaves on the TX/RX port.",
    );

/// The transmit gain mode.
pub const TX_GAIN_MODE: Setting<field::Choice<TxGainMode>> =
    Setting::choice("tx_gain_mode", "Transmit gain mode", TxGainMode::Manual).help(
        "Manual: `tx_power` sets the transmit gain. Slow attack is accepted, but the AD9361 has no transmit \
         automatic gain control, so the transmit gain stays manual and receive gain mode is not changed.",
    );

/// The transmit gain of channel B in dB, or -1 to follow channel A's gain.
pub const TX_GAIN2: Setting<field::F64> = Setting::new("tx_gain2", "Channel B transmit gain", "dB", -1.0)
    .range(0.0, MAX_TX_GAIN, 0.25)
    .special(-1.0, "Follows channel A")
    .help(
        "The transmit gain of channel B in dB (0 to 89.75, 0.25 dB steps); -1 follows channel A's transmit gain \
         from `tx_power`. Channel B is zero-filled.",
    );

sdrkit_core::choice_enum! {
    /// The antenna port selection for transmit ([`TX_ANTENNA`]).
    pub enum TxAntenna {
        /// The shared transmit/receive port, the board's transmit output.
        TxRx = ("tx_rx", "TX/RX"),
        /// The RX2 port selection of the shared antenna switch.
        Rx2 = ("rx2", "RX2"),
    }
}

sdrkit_core::choice_enum! {
    /// The transmit gain mode ([`TX_GAIN_MODE`]).
    pub enum TxGainMode {
        /// Manual: the transmit gain is set from `tx_power`.
        Manual = ("manual", "Manual"),
        /// Accepted for compatibility; the AD9361 has no transmit AGC.
        SlowAttack = ("slow_attack", "Slow attack"),
    }
}

sdrkit_core::settings! {
    /// The own transmit settings of the USRP driver.
    pub enum UsrpTxSetting {
        /// [`TX_ANTENNA`].
        Antenna = TX_ANTENNA,
        /// [`TX_GAIN_MODE`].
        GainMode = TX_GAIN_MODE,
        /// [`TX_GAIN2`].
        Gain2 = TX_GAIN2,
    }
}

/// The id of an own transmit setting in the transmit schema.
fn own_tx_id(s: UsrpTxSetting) -> SettingId {
    SettingId(TxSetting::SETTINGS.len() as u16 + s.id().0)
}

/// The transmit limits of a board with `channels` RF channels: a two-channel board transmits on both channels, so it
/// is limited to the two-channel top rate; a one-channel board transmits on A only.
pub(crate) fn tx_limits(channels: usize) -> TxLimits {
    let max_rate = if channels >= 2 {
        MAX_RATE_2CH_HZ
    } else {
        MAX_RATE_1CH_HZ
    };
    TxLimits {
        min_freq_hz: MIN_FREQ_HZ,
        max_freq_hz: MAX_FREQ_HZ,
        rates: RateLimits {
            min_hz: MIN_RATE_HZ,
            max_hz: max_rate,
            ranges: vec![(MIN_RATE_HZ, max_rate)],
            steady_hz: None,
        },
        bandwidth_hz: Some((MIN_BW_HZ, MAX_BW_HZ)),
        power_db: (-MAX_TX_GAIN, 0.0, 0.25),
        start_power_db: None,
        common_rates_hz: COMMON_RATES_HZ.to_vec(),
        full_output_dbm: Vec::new(),
    }
}

/// The AD9361 transmit gain for a relative power in dB: `89.75 + power`, clamped to 0 to 89.75 dB and rounded to
/// the 0.25 dB step of the attenuator.
pub(crate) fn tx_gain_for_power(power_db: f64) -> f64 {
    let gain = (MAX_TX_GAIN + power_db).clamp(0.0, MAX_TX_GAIN);
    (gain * 4.0).round() / 4.0
}

/// The transmit channels a board with `channels` RF channels opens: both `[A, B]` on a two-channel board, `[A]` only
/// on a one-channel board.
pub(crate) fn tx_channels(channels: usize) -> Vec<Channel> {
    if channels >= 2 {
        vec![Channel::A, Channel::B]
    } else {
        vec![Channel::A]
    }
}

/// The board is half duplex when the active receive channels and the transmit channels add up to three, the one
/// combination the crate refuses (`rx_active + tx_active == 3`): a two-channel board receiving on one channel while
/// transmitting on both (`1 + 2`), where `arm` pauses the receive stream. A one-channel board with one receiver
/// (`1 + 1`) and two receivers with two transmit channels (`2 + 2`) run full duplex.
pub(crate) fn half_duplex(rx: &RxConfig, tx_channels: usize) -> bool {
    rx.receivers.layout().count() + tx_channels == 3
}

/// Refuses a channel combination the hardware cannot run: two channels in one direction with one in the other
/// (the crate's rule `rx_active + tx_active == 3`).
pub(crate) fn check_combination(rx_active: usize, tx_active: usize) -> Result<(), DriverError> {
    if rx_active + tx_active == 3 {
        Err(DriverError::driver(UsrpError::Combination {
            rx: rx_active,
            tx: tx_active,
        }))
    } else {
        Ok(())
    }
}

/// The transmit settings, read from the values of a transmitter.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TxConfig {
    /// Carrier in Hz.
    pub freq: Hz,
    /// Sample rate in Hz (the board's receive rate; 0 follows it).
    pub rate: Hz,
    /// Analogue filter width in Hz.
    pub bandwidth: Hz,
    /// Channel A transmit gain in dB (89.75 + TX_POWER).
    pub gain: f64,
    /// Channel B transmit gain in dB (channel A's when the setting follows it).
    pub gain2: f64,
    /// The port selection of the shared antenna switch.
    pub antenna: RxPort,
    /// Transmit gain mode; stored for the schema, with no effect on the AD9361.
    pub gain_mode: TxGainMode,
}

impl TxConfig {
    /// The settings of `v` against `limits` and the board's current sample rate `board_rate`.
    pub fn from_values(
        v: &Values,
        limits: &TxLimits,
        board_rate: Hz,
    ) -> Result<TxConfig, DriverError> {
        let refused = |s: TxSetting| DriverError::Refused { id: s.id() };
        let freq = v.get(&TX_FREQUENCY);
        if !freq.is_finite() || !(limits.min_freq_hz..=limits.max_freq_hz).contains(&freq) {
            return Err(refused(TxSetting::Frequency));
        }
        let asked = v.get(&TX_RATE);
        if !asked.is_finite() || asked < 0.0 {
            return Err(refused(TxSetting::Rate));
        }
        if asked > 0.0 && asked != board_rate {
            return Err(refused(TxSetting::Rate));
        }
        let rate = if asked > 0.0 { asked } else { board_rate };
        if !rate.is_finite()
            || rate < limits.rates.min_hz - 0.5
            || (limits.rates.max_hz > 0.0 && rate > limits.rates.max_hz + 0.5)
        {
            return Err(refused(TxSetting::Rate));
        }
        let bw_set = v.get(&TX_BANDWIDTH);
        if !bw_set.is_finite()
            || bw_set < 0.0
            || (bw_set > 0.0 && !(MIN_BW_HZ..=MAX_BW_HZ).contains(&bw_set))
        {
            return Err(refused(TxSetting::Bandwidth));
        }
        let bandwidth = if bw_set > 0.0 {
            bw_set
        } else {
            rate.clamp(MIN_BW_HZ, MAX_BW_HZ)
        };
        let power = v.get(&TX_POWER);
        let (min_power, max_power, _) = limits.power_db;
        if !power.is_finite() || !(min_power..=max_power).contains(&power) {
            return Err(refused(TxSetting::Power));
        }
        let gain = tx_gain_for_power(power);
        let gain2_set = v.get(&TX_GAIN2);
        if !gain2_set.is_finite()
            || (gain2_set != -1.0 && !(0.0..=MAX_TX_GAIN).contains(&gain2_set))
        {
            return Err(DriverError::Refused {
                id: own_tx_id(UsrpTxSetting::Gain2),
            });
        }
        let gain2 = if gain2_set < 0.0 {
            gain
        } else {
            (gain2_set * 4.0).round() / 4.0
        };
        let antenna = match v.get(&TX_ANTENNA) {
            TxAntenna::TxRx => RxPort::TxRx,
            TxAntenna::Rx2 => RxPort::Rx2,
        };
        Ok(TxConfig {
            freq,
            rate,
            bandwidth,
            gain,
            gain2,
            antenna,
            gain_mode: v.get(&TX_GAIN_MODE),
        })
    }
}

/// How a burst ended on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The device acknowledged the end of the burst.
    Ok,
    /// The device ran out of samples during the burst; it was still played.
    Underflow,
    /// The timed start reached the device after its time.
    Late,
    /// The stream failed for another reason.
    Failed,
}

/// A transmit fault counted into the stats and the loss report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Underflow,
    Late,
}

impl Fault {
    fn text(self) -> &'static str {
        match self {
            Fault::Underflow => "transmit underflow: the radio ran out of samples",
            Fault::Late => "transmit late: a timed burst arrived after its start time",
        }
    }
}

#[derive(Default)]
struct Control {
    queue: VecDeque<Complex32>,
    capacity: usize,
    /// Samples accepted by `push` since the arm.
    pushed: u64,
    /// Samples taken from the queue by the writer since the arm.
    popped: u64,
    /// The value of `pushed` at which the current burst ends, if `flush` asked for it.
    flush_fence: Option<u64>,
    /// Counts `flush` calls; an outcome is tagged with the generation it belongs to.
    flush_gen: u64,
    /// The report of the latest completed burst.
    outcome: Option<(u64, Outcome)>,
    /// The cyclic buffer and its generation, if `play_cyclic` is active.
    cyclic: Option<(u64, Arc<Vec<Complex32>>)>,
    cyclic_next: u64,
    stop: bool,
    error: Option<DriverError>,
    /// The latest fault report, kept across a re-arm until every poller has seen its generation.
    last_fault: Option<String>,
    /// The fault generation: incremented for each underflow, late start or fatal writer error reported.
    fault_gen: u64,
    /// True while the writer thread of this arm runs.
    writer_running: bool,
    stats: TxStats,
}

/// What the transmitter, its writer thread and the source share.
pub(crate) struct TxShared {
    state: Mutex<Control>,
    cv: Condvar,
    closed: AtomicBool,
}

impl TxShared {
    fn new() -> Self {
        TxShared {
            state: Mutex::new(Control::default()),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Prepares an arm: empties the queue and resets the burst state, keeping the counters, fault generation and
    /// latest fault report so a poller that has not seen it yet still reports it once.
    fn begin_arm(&self, capacity: usize) {
        let mut c = lock(&self.state);
        let stats = c.stats.clone();
        let fault_gen = c.fault_gen;
        let last_fault = c.last_fault.take();
        *c = Control {
            capacity: capacity.max(1),
            fault_gen,
            last_fault,
            writer_running: true,
            stats,
            ..Control::default()
        };
    }

    /// Asks the writer to stop for a disarm.
    fn request_stop(&self) {
        let mut c = lock(&self.state);
        c.stop = true;
        c.cyclic = None;
        c.flush_fence = None;
        c.queue.clear();
        c.popped = c.pushed;
        self.cv.notify_all();
    }

    /// Closes the transmitter for good: the source stopped. Waits for the writer thread's cleanup when one runs.
    pub fn close(&self) {
        let mut c = lock(&self.state);
        self.closed.store(true, Ordering::Release);
        c.stop = true;
        c.cyclic = None;
        c.flush_fence = None;
        c.queue.clear();
        c.popped = c.pushed;
        self.cv.notify_all();
        while c.writer_running {
            c = self
                .cv
                .wait(c)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// True after `close`.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Marks the writer thread finished after it disabled the chains, restored the receive port and released a
    /// paused receive stream.
    fn writer_exited(&self) {
        let mut c = lock(&self.state);
        c.writer_running = false;
        self.cv.notify_all();
    }

    /// The latest fault report not yet reported to the poller that tracks `seen`, if the fault generation changed.
    pub(crate) fn fault_report(&self, seen: &mut u64) -> Option<String> {
        let c = lock(&self.state);
        if *seen == c.fault_gen {
            return None;
        }
        *seen = c.fault_gen;
        c.last_fault.clone()
    }

    fn fail(&self, e: DriverError) {
        let mut c = lock(&self.state);
        if c.error.is_none() {
            c.last_fault = Some(e.to_string());
            c.error = Some(e);
            c.fault_gen = c.fault_gen.wrapping_add(1);
        }
        self.cv.notify_all();
    }

    fn error(&self) -> Option<DriverError> {
        lock(&self.state).error.clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn is_unplug(e: &DeviceError) -> bool {
    matches!(e, DeviceError::Usb(UsbError::Unplugged | UsbError::NoDevice))
}

/// What the writer thread does next.
enum Work {
    Stop,
    Cyclic(u64, Arc<Vec<Complex32>>),
    Samples(Vec<Complex32>),
    Finish { gen: u64 },
}

/// The writer thread: takes samples from the queue (or repeats the cyclic buffer), fills channel B with zeros and
/// feeds the crate's transmit stream, ending bursts on the flush fence and recording each burst report.
struct Writer {
    board: Arc<dyn Board>,
    shared: Arc<RadioShared>,
    sh: Arc<TxShared>,
    channels: Vec<Channel>,
    half_duplex: bool,
    buffer_samples: usize,
    feed: Option<Box<dyn TxFeed>>,
    cyclic_gen: u64,
    zeros: Vec<Complex32>,
    /// A late timed start ended the crate's stream during this burst; the rest of the burst is dropped and the
    /// burst report is [`Outcome::Late`].
    late_in_burst: bool,
}

/// Clears `writer_running` when the writer thread leaves [`Writer::run`], including on unwind.
struct WriterExit(Arc<TxShared>);

impl Drop for WriterExit {
    fn drop(&mut self) {
        self.0.writer_exited();
    }
}

impl Writer {
    fn run(mut self) {
        let _exit = WriterExit(self.sh.clone());
        let result = self.stream();
        if let Some(feed) = self.feed.take() {
            let _ = self.finish_feed(feed);
        }
        let _ = self.board.set_tx_channels(&[]);
        let _ = self
            .board
            .set_rx_port(Channel::A, self.shared.rx_config().antenna);
        if self.half_duplex {
            self.shared.gate.release_pause();
        }
        if let Err(e) = result {
            if is_unplug(&e) {
                self.shared.link_lost.store(true, Ordering::Release);
            }
            self.sh.fail(device_error(e));
        }
    }

    fn stream(&mut self) -> Result<(), DeviceError> {
        loop {
            match self.next_work() {
                Work::Stop => return Ok(()),
                Work::Cyclic(gen, buf) => {
                    if self.cyclic_gen != gen {
                        if let Some(feed) = self.feed.take() {
                            let _ = self.finish_feed(feed);
                        }
                        self.cyclic_gen = gen;
                    }
                    self.cyclic_step(&buf)?;
                }
                Work::Samples(samples) => {
                    if self.late_in_burst {
                        continue;
                    }
                    self.ensure_feed()?;
                    let n = samples.len();
                    match self.send_once(&samples) {
                        Ok(()) => self.count_sent(n),
                        Err(DeviceError::Underflow) => {
                            // The crate accepted this call's samples and continues the stream.
                            self.note_fault(Fault::Underflow);
                            self.count_sent(n);
                        }
                        Err(DeviceError::Late) => {
                            // The timed start was missed and the stream ended; drop the rest of this burst.
                            self.note_fault(Fault::Late);
                            self.feed = None;
                            self.late_in_burst = true;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Work::Finish { gen } => {
                    let outcome = if std::mem::take(&mut self.late_in_burst) {
                        self.feed = None;
                        Outcome::Late
                    } else {
                        match self.feed.take() {
                            Some(feed) => self.finish_feed(feed),
                            None => Outcome::Ok,
                        }
                    };
                    let mut c = lock(&self.sh.state);
                    c.outcome = Some((gen, outcome));
                    self.sh.cv.notify_all();
                }
            }
        }
    }

    fn next_work(&mut self) -> Work {
        let chunk_size = self.buffer_samples.max(1);
        let mut c = lock(&self.sh.state);
        loop {
            if c.stop || self.sh.is_closed() {
                return Work::Stop;
            }
            if let Some((gen, buf)) = &c.cyclic {
                return Work::Cyclic(*gen, buf.clone());
            }
            if let Some(fence) = c.flush_fence {
                let remaining = fence.saturating_sub(c.popped);
                if remaining == 0 {
                    c.flush_fence = None;
                    return Work::Finish { gen: c.flush_gen };
                }
                if !c.queue.is_empty() {
                    let n = (chunk_size as u64).min(remaining).min(c.queue.len() as u64) as usize;
                    let chunk: Vec<Complex32> = c.queue.drain(..n).collect();
                    c.popped += n as u64;
                    self.sh.cv.notify_all();
                    return Work::Samples(chunk);
                }
            } else if !c.queue.is_empty() {
                let n = chunk_size.min(c.queue.len());
                let chunk: Vec<Complex32> = c.queue.drain(..n).collect();
                c.popped += n as u64;
                self.sh.cv.notify_all();
                return Work::Samples(chunk);
            }
            c = self
                .sh
                .cv
                .wait(c)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn ensure_feed(&mut self) -> Result<(), DeviceError> {
        if self.feed.is_none() {
            self.feed = Some(self.board.start_tx(&self.channels)?);
        }
        Ok(())
    }

    /// Sends one slice on channel A, with zero-filled channel B of the same length on a two-channel board.
    fn send_once(&mut self, a: &[Complex32]) -> Result<(), DeviceError> {
        let n = a.len();
        let two = self.channels.len() > 1;
        let Writer { feed, zeros, .. } = self;
        let feed = feed.as_mut().ok_or(DeviceError::StreamClosed)?;
        if two {
            if zeros.len() < n {
                zeros.resize(n, Complex32::default());
            }
            feed.send(&[a, &zeros[..n]])
        } else {
            feed.send(&[a])
        }
    }

    fn count_sent(&self, n: usize) {
        let mut c = lock(&self.sh.state);
        c.stats.sent += n as u64;
        c.stats.buffers += 1;
    }

    fn note_fault(&self, fault: Fault) {
        let mut c = lock(&self.sh.state);
        if fault == Fault::Underflow {
            c.stats.underruns += 1;
        }
        let text = fault.text();
        c.last_fault = Some(text.into());
        c.fault_gen = c.fault_gen.wrapping_add(1);
        self.shared.tx_faults.fetch_add(1, Ordering::Relaxed);
        self.sh.cv.notify_all();
    }

    fn finish_feed(&mut self, mut feed: Box<dyn TxFeed>) -> Outcome {
        match feed.finish() {
            Ok(()) => Outcome::Ok,
            Err(DeviceError::Underflow) => {
                self.note_fault(Fault::Underflow);
                Outcome::Underflow
            }
            Err(DeviceError::Late) => {
                self.note_fault(Fault::Late);
                Outcome::Late
            }
            Err(e) => {
                let failed = device_error(e);
                self.sh.fail(failed);
                Outcome::Failed
            }
        }
    }

    /// True when the writer must leave the cyclic repetition: stopping, closed, or a new cyclic buffer.
    fn cyclic_changed(&self) -> bool {
        let c = lock(&self.sh.state);
        c.stop
            || self.sh.is_closed()
            || c.cyclic.as_ref().map(|(gen, _)| *gen) != Some(self.cyclic_gen)
    }

    fn cyclic_step(&mut self, buf: &[Complex32]) -> Result<(), DeviceError> {
        self.ensure_feed()?;
        let chunk_size = self.buffer_samples.max(1);
        for chunk in buf.chunks(chunk_size) {
            if self.cyclic_changed() {
                break;
            }
            match self.send_once(chunk) {
                Ok(()) => self.count_sent(chunk.len()),
                Err(DeviceError::Underflow) => {
                    self.note_fault(Fault::Underflow);
                    self.count_sent(chunk.len());
                }
                Err(DeviceError::Late) => {
                    self.note_fault(Fault::Late);
                    self.feed = None;
                    self.late_in_burst = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// The transmitter of a USRP B2xx.
pub(crate) struct UsrpTransmitter {
    board: Arc<dyn Board>,
    shared: Arc<RadioShared>,
    sh: Arc<TxShared>,
    caps: TxCapabilities,
    cfg: TxConfig,
    state: TxState,
    full_duplex: bool,
    channels: Vec<Channel>,
    writer: Option<JoinHandle<()>>,
    seen_fault: u64,
    since: Option<Instant>,
}

impl UsrpTransmitter {
    /// The transmitter of `board`, disarmed, with `values`.
    ///
    /// # Errors
    ///
    /// [`DriverError::Refused`] for a value outside the limits of the board.
    pub fn open(
        board: Arc<dyn Board>,
        shared: Arc<RadioShared>,
        values: &Values,
    ) -> Result<(UsrpTransmitter, Arc<TxShared>), DriverError> {
        let facts = board.facts();
        let limits = tx_limits(facts.channels);
        let rx_cfg = shared.rx_config();
        let cfg = TxConfig::from_values(values, &limits, rx_cfg.rate)?;
        let channels = tx_channels(facts.channels);
        let full_duplex = !half_duplex(&rx_cfg, channels.len());
        let caps = TxCapabilities {
            name: format!("{} TX", identity_name(&facts.identity)),
            settings: tx_schema(UsrpTxSetting::SETTINGS, &limits),
            limits,
            outputs: vec!["A".into()],
            cyclic: true,
            full_duplex,
            buffer_samples: packet_samples(cfg.rate),
        };
        let sh = Arc::new(TxShared::new());
        Ok((
            UsrpTransmitter {
                board,
                shared,
                sh: sh.clone(),
                caps,
                cfg,
                state: TxState::Disarmed,
                full_duplex,
                channels,
                writer: None,
                seen_fault: 0,
                since: None,
            },
            sh,
        ))
    }

    fn closed(&self) -> bool {
        self.state == TxState::Closed
            || self.sh.is_closed()
            || self.shared.link_lost.load(Ordering::Acquire)
    }

    fn writer_error(&self) -> Option<DriverError> {
        self.sh.error()
    }

    /// Sends every transmit setting to the board. The AD9361 has no transmit AGC, so `tx_gain_mode` is not sent to
    /// the RFIC (and the receive gain mode of the chains is left untouched).
    fn apply_all(&self, cfg: &TxConfig) -> Result<(), DeviceError> {
        self.board.set_tx_frequency(Channel::A, cfg.freq)?;
        self.board.set_tx_bandwidth(Channel::A, cfg.bandwidth)?;
        self.board.set_tx_gain(Channel::A, cfg.gain)?;
        if self.channels.len() > 1 {
            self.board.set_tx_gain(Channel::B, cfg.gain2)?;
        }
        self.board.set_rx_port(Channel::A, cfg.antenna)?;
        Ok(())
    }

    /// Sends only what changed from `old` to `new`.
    fn apply_live(&self, old: &TxConfig, new: &TxConfig) -> Result<(), DeviceError> {
        if new.freq != old.freq {
            self.board.set_tx_frequency(Channel::A, new.freq)?;
        }
        if new.bandwidth != old.bandwidth {
            self.board.set_tx_bandwidth(Channel::A, new.bandwidth)?;
        }
        if new.gain != old.gain {
            self.board.set_tx_gain(Channel::A, new.gain)?;
        }
        if self.channels.len() > 1 && new.gain2 != old.gain2 {
            self.board.set_tx_gain(Channel::B, new.gain2)?;
        }
        if new.antenna != old.antenna {
            self.board.set_rx_port(Channel::A, new.antenna)?;
        }
        Ok(())
    }

    /// Ends the writer thread and takes the transmitter off air; the writer itself finishes the crate's stream,
    /// disables the transmit chains and releases a paused receive stream.
    fn stop_writer(&mut self) {
        self.sh.request_stop();
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
    }
}

fn packet_samples(rate: Hz) -> usize {
    usrp_b2xx::clock::packet_samples(rate, TX_SAMPLES_PER_PACKET).max(1)
}

impl Transmitter for UsrpTransmitter {
    fn capabilities(&self) -> &TxCapabilities {
        &self.caps
    }

    /// Stores and checks the settings. While on air, frequency, bandwidth, power, channel B gain and antenna change at
    /// once; a rate change is refused until disarmed.
    fn configure(&mut self, values: &Values) -> Result<(), DriverError> {
        if self.closed() {
            return Err(DriverError::NotNow {
                state: Doing::Closed,
            });
        }
        let rx_cfg = self.shared.rx_config();
        let new = TxConfig::from_values(values, &self.caps.limits, rx_cfg.rate)?;
        if self.state.transmitting() {
            if (new.rate - self.cfg.rate).abs() > 0.5 {
                return Err(DriverError::NotNow {
                    state: Doing::Transmitting,
                });
            }
            self.apply_live(&self.cfg, &new).map_err(device_error)?;
        } else {
            self.caps.buffer_samples = packet_samples(new.rate);
            self.full_duplex = !half_duplex(&rx_cfg, self.channels.len());
            self.caps.full_duplex = self.full_duplex;
        }
        self.cfg = new;
        Ok(())
    }

    /// Applies the transmit settings, pauses a half-duplex receive stream when the active receive and transmit
    /// channels add up to three, opens the crate's transmit stream on `[A]` or `[A, B]` and starts the writer thread.
    fn arm(&mut self) -> Result<(), DriverError> {
        if self.closed() {
            return Err(DriverError::NotNow {
                state: Doing::Closed,
            });
        }
        if self.state.transmitting() {
            return Ok(());
        }
        let rx_cfg = self.shared.rx_config();
        let half = half_duplex(&rx_cfg, self.channels.len());
        self.full_duplex = !half;
        self.caps.full_duplex = self.full_duplex;
        if half {
            self.shared.gate.request_pause();
        }
        let rx_active = if half {
            0
        } else {
            rx_cfg.receivers.layout().count()
        };
        let started = check_combination(rx_active, self.channels.len())
            .and_then(|()| self.apply_all(&self.cfg).map_err(device_error))
            .and_then(|()| {
                self.board
                    .start_tx(&self.channels)
                    .map_err(device_error)
            });
        let feed = match started {
            Ok(feed) => feed,
            Err(e) => {
                // `start_tx` enables the transmit chains before the time alignment and status polling that can fail;
                // take the board off air and put the shared antenna switch back before receive is released.
                let _ = self.board.set_tx_channels(&[]);
                let _ = self
                    .board
                    .set_rx_port(Channel::A, self.shared.rx_config().antenna);
                if half {
                    self.shared.gate.release_pause();
                }
                return Err(e);
            }
        };
        let buffer_samples = self.caps.buffer_samples.max(1);
        self.sh.begin_arm(buffer_samples * 2);
        let writer = Writer {
            board: self.board.clone(),
            shared: self.shared.clone(),
            sh: self.sh.clone(),
            channels: self.channels.clone(),
            half_duplex: half,
            buffer_samples,
            feed: Some(feed),
            cyclic_gen: 0,
            zeros: Vec::new(),
            late_in_burst: false,
        };
        match std::thread::Builder::new()
            .name("sdrkit-usrp-tx".into())
            .spawn(move || writer.run())
        {
            Ok(handle) => {
                self.writer = Some(handle);
                self.state = TxState::Armed;
                self.since = Some(Instant::now());
                Ok(())
            }
            Err(_) => {
                let _ = self.board.set_tx_channels(&[]);
                let _ = self
                    .board
                    .set_rx_port(Channel::A, self.shared.rx_config().antenna);
                if half {
                    self.shared.gate.release_pause();
                }
                self.sh.writer_exited();
                Err(DriverError::Thread)
            }
        }
    }

    /// Stops the writer thread (it finishes the crate's stream), disables the transmit chains and resumes a paused
    /// receive stream.
    fn disarm(&mut self) {
        if !self.state.transmitting() {
            return;
        }
        self.stop_writer();
        let mut c = lock(&self.sh.state);
        c.queue.clear();
        c.cyclic = None;
        c.flush_fence = None;
        drop(c);
        self.state = if self.closed() {
            TxState::Closed
        } else {
            TxState::Disarmed
        };
        self.since = None;
    }

    /// Queues samples, waiting up to `wait` for room in the queue; the writer blocks on the device's own buffer.
    fn push(&mut self, iq: &[Complex32], wait: Duration) -> Result<usize, DriverError> {
        if let Some(e) = self.writer_error() {
            return Err(e);
        }
        match self.state() {
            TxState::Closed => {
                return Err(DriverError::NotNow {
                    state: Doing::Closed,
                })
            }
            TxState::Disarmed => {
                return Err(DriverError::NotNow {
                    state: Doing::Disarmed,
                })
            }
            TxState::Cyclic => {
                return Err(DriverError::NotNow {
                    state: Doing::Cyclic,
                })
            }
            TxState::Armed => {}
        }
        if iq.is_empty() {
            return Ok(0);
        }
        let end = Instant::now() + wait;
        let mut c = lock(&self.sh.state);
        let mut taken = 0;
        loop {
            if let Some(e) = c.error.clone() {
                return Err(e);
            }
            if self.sh.is_closed() || c.stop {
                return Err(DriverError::NotNow {
                    state: Doing::Closed,
                });
            }
            let room = c.capacity.saturating_sub(c.queue.len());
            if room > 0 {
                let n = room.min(iq.len() - taken);
                c.queue.extend(iq[taken..taken + n].iter().copied());
                c.pushed += n as u64;
                taken += n;
                self.sh.cv.notify_all();
            }
            if taken == iq.len() {
                return Ok(taken);
            }
            let now = Instant::now();
            if now >= end {
                return Ok(taken);
            }
            c = self
                .sh
                .cv
                .wait_timeout(c, end - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Ends the current burst: the writer sends what is queued and closes the burst with an end-of-burst marker via
    /// the crate's `finish`, which waits for the burst acknowledgement and records the report.
    fn flush(&mut self) -> Result<(), DriverError> {
        if let Some(e) = self.writer_error() {
            return Err(e);
        }
        match self.state() {
            TxState::Closed => {
                return Err(DriverError::NotNow {
                    state: Doing::Closed,
                })
            }
            TxState::Disarmed => {
                return Err(DriverError::NotNow {
                    state: Doing::Disarmed,
                })
            }
            TxState::Cyclic => {
                return Err(DriverError::NotNow {
                    state: Doing::Cyclic,
                })
            }
            TxState::Armed => {}
        }
        let mut c = lock(&self.sh.state);
        c.flush_gen = c.flush_gen.saturating_add(1).max(1);
        c.flush_fence = Some(c.pushed);
        c.outcome = None;
        self.sh.cv.notify_all();
        Ok(())
    }

    /// The crate's fixed timed-start lead: every burst starts this far after its first packet is ready.
    fn start_latency(&self) -> Duration {
        Duration::from_secs_f64(usrp_b2xx::device::TX_START_LEAD)
    }

    /// Waits for the burst report of the last flush: true when the device acknowledged the burst (also with
    /// underflow gaps, which the caller sees in the stats); false on a late start, a stream fault or timeout.
    fn drain(&mut self, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        let mut c = lock(&self.sh.state);
        loop {
            if c.error.is_some() || self.sh.is_closed() {
                return false;
            }
            if c.flush_gen == 0 {
                return true;
            }
            if let Some((gen, outcome)) = &c.outcome {
                if *gen == c.flush_gen {
                    return matches!(outcome, Outcome::Ok | Outcome::Underflow);
                }
            }
            let now = Instant::now();
            if now >= end {
                return false;
            }
            c = self
                .sh
                .cv
                .wait_timeout(c, end - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Repeats `iq` in the writer thread until disarmed; channel B is zero-filled alongside.
    fn play_cyclic(&mut self, iq: &[Complex32]) -> Result<(), DriverError> {
        if let Some(e) = self.writer_error() {
            return Err(e);
        }
        match self.state() {
            TxState::Closed => {
                return Err(DriverError::NotNow {
                    state: Doing::Closed,
                })
            }
            TxState::Disarmed => {
                return Err(DriverError::NotNow {
                    state: Doing::Disarmed,
                })
            }
            TxState::Armed | TxState::Cyclic => {}
        }
        if iq.is_empty() {
            return Err(DriverError::driver(UsrpError::Tx(
                "the cyclic buffer is empty".into(),
            )));
        }
        let mut c = lock(&self.sh.state);
        c.queue.clear();
        c.pushed = 0;
        c.popped = 0;
        c.flush_fence = None;
        c.outcome = None;
        c.cyclic_next = c.cyclic_next.saturating_add(1).max(1);
        c.cyclic = Some((c.cyclic_next, Arc::new(iq.to_vec())));
        self.sh.cv.notify_all();
        self.state = TxState::Cyclic;
        Ok(())
    }

    fn state(&self) -> TxState {
        if self.closed() {
            TxState::Closed
        } else {
            self.state
        }
    }

    fn stats(&self) -> TxStats {
        let c = lock(&self.sh.state);
        let mut s = c.stats.clone();
        s.queued = c.queue.len();
        s.underrun_samples = 0;
        drop(c);
        s.transmitting_since = if self.state().transmitting() {
            self.since
        } else {
            None
        };
        s
    }

    fn poll(&mut self, results: &mut Results) {
        if let Some(line) = self.sh.fault_report(&mut self.seen_fault) {
            results.problem(&line);
        }
    }

    fn close(&mut self) {
        self.disarm();
        self.sh.close();
        self.state = TxState::Closed;
        self.since = None;
    }
}

impl Drop for UsrpTransmitter {
    fn drop(&mut self) {
        self.close();
    }
}
