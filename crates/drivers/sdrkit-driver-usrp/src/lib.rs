//! The USRP B2xx driver: Ettus B200, B210, B200mini, B205mini, B206mini and NI USRP-2900/2901 over USB.
//!
//! It receives one or two coherent channels as signed 16-bit I/Q, up to 61.44 MS/s on one channel and 30.72 MS/s on
//! two, with live tuning, gain, bandwidth and gain-mode changes. It transmits one output on channel A (channel B is
//! zero-filled on two-channel boards) as timed bursts with end-of-burst acknowledgement; the board is half duplex
//! only when the active receive and transmit channels add up to three (a two-channel board with `receivers=one`),
//! and full duplex otherwise. The AD9361 transceiver, FPGA and FX3 firmware upload
//! are driven in process by the vendored `usrp_b2xx` crate over the shared USB transport.
//!
//! Addresses: `usrp:` (the first board or FX3 bootloader), `usrp:<serial>`, `usrp:#<n>` (the n-th board or bootloader
//! of the bus listing, from 0), `usrp:@<bus>-<port path>`. The scheme `usb:usrp:<selector>` is accepted too.
//!
//! Firmware (`usrp_b200_fw.hex`) and the board's bitstream are not bundled: the `images` setting names their folder,
//! or empty searches `$UHD_IMAGES_DIR` and the usual UHD image folders.

#![warn(missing_docs)]

mod error;
mod images;
mod link;
mod select;
mod tx;
#[cfg(test)]
mod tests;

pub use error::UsrpError;
pub use select::{is_bootloader, is_usrp, Selector};
pub use tx::{TxAntenna, TxGainMode, UsrpTxSetting, TX_ANTENNA, TX_GAIN2, TX_GAIN_MODE};

use crate::error::device_error;
use crate::link::{
    identity_name, product_name, speed_text, Board, Facts, RadioShared, RestartKey, RxConfig,
    UsrpBoard, UsrpRadio, MAX_GAIN_DB, MAX_RATE_1CH_HZ,
};
use sdrkit_core::publish::field;
use sdrkit_core::settings::Setting;
use sdrkit_core::{CommandId, Declare, Field, Published, Record, Results, SettingSet, Values};
use sdrkit_driver_core::runner::{Notices, Opener, RunnerConfig, RunnerHooks, StreamRunner};
use sdrkit_driver_core::{
    own_id, AddressPart, Capabilities, Doing, DriverDescriptor, DriverError, Link, LossReport, Opens,
    Polled, Retuned, RingWriter, Source, SourceDriver, Started, StreamFormat, StreamLayout, Syntax,
    Transmitter,
};
use sdrkit_driver_usb::{UsbBus, UsbDeviceInfo};
use sdrkit_graph::stream::{Kind, SampleType};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

/// The driver key of the USRP B2xx family.
pub const KEY: &str = "usrp";

/// Advice shown with a loss of samples.
pub const USB_ADVICE: &str = "use a USB 3 port of the computer itself and a lower sample rate";

/// Locks `m`, also after a panic of another holder.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---- Settings ----

sdrkit_core::choice_enum! {
    /// How many receivers stream, and how.
    pub enum Receivers {
        /// One receiver, channel A, in one ring.
        One = ("one", "One"),
        /// Both receivers, each in its own ring.
        Both = ("both", "Both, as two streams"),
        /// Both receivers in one ring, A and B interleaved per sample.
        Interleaved = ("interleaved", "Both, interleaved in one stream"),
    }
}

impl Receivers {
    /// The ring layout of the receivers.
    pub fn layout(&self) -> StreamLayout {
        match self {
            Receivers::One => StreamLayout::Single,
            Receivers::Both => StreamLayout::Separate(2),
            Receivers::Interleaved => StreamLayout::Interleaved(2),
        }
    }
}

sdrkit_core::choice_enum! {
    /// The AD9361 receive input of channel A.
    pub enum Antenna {
        /// The dedicated receive port RX2.
        Rx2 = ("rx2", "RX2"),
        /// The shared transmit/receive port TX/RX.
        TxRx = ("tx_rx", "TX/RX"),
    }
}

sdrkit_core::choice_enum! {
    /// The AD9361 receive gain mode.
    pub enum GainMode {
        /// Manual: the gain setting sets the gain.
        Manual = ("manual", "Manual"),
        /// Automatic gain control, slow attack.
        SlowAttack = ("slow_attack", "Slow attack"),
        /// Automatic gain control, fast attack.
        FastAttack = ("fast_attack", "Fast attack"),
        /// Automatic gain control, hybrid.
        Hybrid = ("hybrid", "Hybrid"),
    }
}

impl GainMode {
    /// The vendored crate's gain mode.
    pub fn chip(self) -> usrp_b2xx::GainMode {
        match self {
            GainMode::Manual => usrp_b2xx::GainMode::Manual,
            GainMode::SlowAttack => usrp_b2xx::GainMode::SlowAgc,
            GainMode::FastAttack => usrp_b2xx::GainMode::FastAgc,
            GainMode::Hybrid => usrp_b2xx::GainMode::Hybrid,
        }
    }
}

sdrkit_core::choice_enum! {
    /// The AD9361 gain mode of channel B ([`GAIN_MODE2`]).
    pub enum GainMode2 {
        /// Follow channel A's gain mode.
        Follow = ("follow", "Follows channel A"),
        /// Manual.
        Manual = ("manual", "Manual"),
        /// Automatic gain control, slow attack.
        SlowAttack = ("slow_attack", "Slow attack"),
        /// Automatic gain control, fast attack.
        FastAttack = ("fast_attack", "Fast attack"),
        /// Automatic gain control, hybrid.
        Hybrid = ("hybrid", "Hybrid"),
    }
}

impl GainMode2 {
    /// The vendored crate's gain mode. `Follow` maps to manual here; the caller resolves it from channel A.
    pub fn chip(self) -> usrp_b2xx::GainMode {
        match self {
            GainMode2::Follow | GainMode2::Manual => usrp_b2xx::GainMode::Manual,
            GainMode2::SlowAttack => usrp_b2xx::GainMode::SlowAgc,
            GainMode2::FastAttack => usrp_b2xx::GainMode::FastAgc,
            GainMode2::Hybrid => usrp_b2xx::GainMode::Hybrid,
        }
    }
}

/// The folder with `usrp_b200_fw.hex` and the board's `usrp_*_fpga.bin`. Empty searches `$UHD_IMAGES_DIR` and the
/// usual UHD image folders.
pub const IMAGES: Setting<field::Text> = Setting::new("images", "Images folder", "", "")
    .section(sdrkit_driver_core::form::OTHER_SECTION)
    .restart()
    .help(
        "The folder with the FX3 firmware `usrp_b200_fw.hex` and the board's bitstream (`usrp_b200_fpga.bin`, \
         `usrp_b210_fpga.bin`, `usrp_b200mini_fpga.bin`, `usrp_b205mini_fpga.bin` or `usrp_b206mini_fpga.bin`). \
         Empty looks in $UHD_IMAGES_DIR, ~/.local/share/uhd/images, /usr/local/share/uhd/images, \
         /opt/homebrew/share/uhd/images and /usr/share/uhd/images, in that order.",
    );

/// How many receivers stream: `one` (channel A), `both` (two rings) or `interleaved` (one ring).
pub const RECEIVERS: Setting<field::Choice<Receivers>> =
    Setting::choice("receivers", "Receivers", Receivers::One)
        .section(sdrkit_driver_core::form::ANTENNA_SECTION)
        .restart()
        .help(
            "One: receiver A only. Both: receivers A and B, each in its own ring. Interleaved: one ring with A and B \
             sample by sample (A, B, A, B...), at twice the rate per receiver. Both and interleaved need a two-channel \
             board (B210 or B200).",
        );

/// The AD9361 receive input of channel A.
pub const ANTENNA: Setting<field::Choice<Antenna>> =
    sdrkit_driver_core::form::antenna(Antenna::Rx2).help(
        "The receive input of channel A: RX2 (the dedicated receive port) or TX/RX (the shared port). Channel B uses \
         RX2.",
    );

/// The AD9361 receive gain mode.
pub const GAIN_MODE: Setting<field::Choice<GainMode>> =
    Setting::choice("gainmode", "Gain mode", GainMode::Manual)
        .section(sdrkit_driver_core::form::GAIN_SECTION)
        .help(
            "Manual: the gain setting sets the receive gain. Slow attack, fast attack and hybrid hand the gain to the \
             AD9361's own automatic gain control; the gain setting then does nothing. With the standard `agc` setting \
             off, the gain stays manual.",
        );

/// The gain of channel B in dB, or -1 to follow channel A's gain.
pub const GAIN2: Setting<field::F64> = Setting::new("gain2", "Channel B gain", "dB", -1.0)
    .range(0.0, MAX_GAIN_DB, 1.0)
    .section(sdrkit_driver_core::form::GAIN_SECTION)
    .special(-1.0, "Follows channel A")
    .help("The receive gain of channel B while `receivers` is not `one`; -1 follows the gain setting.");

/// The gain mode of channel B.
pub const GAIN_MODE2: Setting<field::Choice<GainMode2>> =
    Setting::choice("gainmode2", "Channel B gain mode", GainMode2::Follow)
        .section(sdrkit_driver_core::form::GAIN_SECTION)
        .help(
            "The gain mode of channel B while `receivers` is not `one`; `follow` uses channel A's gain mode.",
        );

/// The DC offset of the converter removed in software by the ring reader (the AD9361 also tracks its own offset).
pub const DC_REMOVAL: Setting<field::Bool> = sdrkit_driver_core::form::DC_REMOVAL;

sdrkit_core::settings! {
    /// The own receive settings of the USRP driver.
    pub enum UsrpSetting {
        /// [`GAIN_MODE`].
        GainMode = GAIN_MODE,
        /// [`GAIN2`].
        Gain2 = GAIN2,
        /// [`GAIN_MODE2`].
        GainMode2 = GAIN_MODE2,
        /// [`DC_REMOVAL`].
        DcRemoval = DC_REMOVAL,
        /// [`ANTENNA`].
        Antenna = ANTENNA,
        /// [`RECEIVERS`].
        Receivers = RECEIVERS,
        /// [`IMAGES`].
        Images = IMAGES,
    }
}

// ---- Readings ----

/// The board model.
pub const PRODUCT: Field<field::Text> = Field::new("product", "Product", "");
/// The board hardware revision.
pub const REVISION: Field<field::I64> = Field::new("revision", "Revision", "");
/// The board serial number.
pub const SERIAL: Field<field::Text> = Field::new("serial", "Serial number", "");
/// The FPGA gateware compatibility version, `major.minor`.
pub const FPGA: Field<field::Text> = Field::new("fpga", "FPGA version", "");
/// The FX3 firmware compatibility version, `major.minor`.
pub const FIRMWARE: Field<field::Text> = Field::new("firmware", "Firmware version", "");
/// The USB link speed.
pub const USB_SPEED: Field<field::Text> = Field::new("usb_speed", "USB speed", "");
/// The receive local oscillator is locked.
pub const LO_LOCKED: Field<field::Bool> = Field::new("lo_locked", "LO locked", "");
/// The last two-channel sample alignment calibration: loopback delay and added delay of each channel.
pub const RX_ALIGNMENT: Field<field::Text> = Field::new("rx_alignment", "RX alignment", "");
/// Device FIFO overflow reports since the stream started.
pub const DEVICE_OVERFLOWS: Field<field::I64> =
    Field::new("device_overflows", "Device overflows", "");
/// Packets lost in sequence gaps since the stream started.
pub const LOST_PACKETS: Field<field::I64> = Field::new("lost_packets", "Lost packets", "");
/// Receive buffers the host dropped since the stream started.
pub const QUEUE_DROPS: Field<field::I64> = Field::new("queue_drops", "Queue drops", "");

/// The readings of a USRP board.
pub const READINGS: &[&dyn Declare] = &[
    &PRODUCT,
    &REVISION,
    &SERIAL,
    &FPGA,
    &FIRMWARE,
    &USB_SPEED,
    &LO_LOCKED,
    &RX_ALIGNMENT,
    &DEVICE_OVERFLOWS,
    &LOST_PACKETS,
    &QUEUE_DROPS,
];

/// Writes the readings of the open board into `results`, with the cached `locked` LO state and `alignment`.
pub(crate) fn write_readings(
    facts: &Facts,
    counters: usrp_b2xx::RxStats,
    locked: Option<bool>,
    alignment: Option<[(usize, u8); 2]>,
    results: &mut Results,
) {
    let mut r = results.fields_mut();
    r.set(&PRODUCT, product_name(facts.identity.product));
    r.set(&REVISION, i64::from(facts.identity.revision));
    r.set(&SERIAL, &facts.identity.serial);
    r.set(
        &FPGA,
        &format!("{}.{}", facts.fpga_version.0, facts.fpga_version.1),
    );
    r.set(
        &FIRMWARE,
        &format!(
            "{}.{}",
            facts.firmware_version.0, facts.firmware_version.1
        ),
    );
    r.set(&USB_SPEED, speed_text(facts.speed));
    r.opt(&LO_LOCKED, locked);
    let alignment = alignment.map(|p| {
        format!(
            "A: {} samples, delay {}; B: {} samples, delay {}",
            p[0].0, p[0].1, p[1].0, p[1].1
        )
    });
    r.opt(&RX_ALIGNMENT, alignment.as_deref());
    r.set(
        &DEVICE_OVERFLOWS,
        i64::try_from(counters.device_overflows).unwrap_or(i64::MAX),
    );
    r.set(
        &LOST_PACKETS,
        i64::try_from(counters.lost_packets).unwrap_or(i64::MAX),
    );
    r.set(
        &QUEUE_DROPS,
        i64::try_from(counters.queue_drops).unwrap_or(i64::MAX),
    );
}

// ---- Descriptor ----

const IQ_CS16: StreamFormat = StreamFormat {
    kind: Kind::Iq,
    sample: SampleType::Cs16,
    min_rate_hz: link::MIN_RATE_HZ,
    max_rate_hz: MAX_RATE_1CH_HZ,
    channels: 1,
};

const IQ_CF32: StreamFormat = StreamFormat {
    kind: Kind::Iq,
    sample: SampleType::Cf32,
    min_rate_hz: link::MIN_RATE_HZ,
    // The static bound is the one-channel limit; `tx_limits()` caps a two-channel board at the
    // two-channel limit.
    max_rate_hz: MAX_RATE_1CH_HZ,
    channels: 1,
};

static DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    key: KEY,
    name: "USRP B2xx",
    opens: Opens::Once,
    addresses: &[
        "usrp: (the first board or bootloader)",
        "usrp:<serial>",
        "usrp:#<n> (the n-th board or bootloader, from 0)",
        "usrp:@<bus>-<port path>",
        "usb:usrp:<selector>",
    ],
    address: &[AddressPart::text("device", "Device", "", Syntax::Name).help(
        "Empty for the first board or FX3 bootloader, a serial number, #n for the n-th board or bootloader from 0, \
         or @bus-ports for a bus position.",
    )],
    settings: &[UsrpSetting::SETTINGS],
    commands: &[],
    readings: READINGS,
    produces: &[IQ_CS16],
    accepts: &[IQ_CF32],
    tables: &[],
    rasters: &[],
    series: &[],
    points: "",
    kind_commands: &[],
    kind_tables: &[],
};

/// What opens a board from its USB description. The real opener boots, resolves images and opens `usrp_b2xx::Device`;
/// tests substitute a fake board.
type BoardOpener =
    Arc<dyn Fn(&UsbDeviceInfo, &Values) -> Result<Arc<dyn Board>, DriverError> + Send + Sync>;

/// The selected device and facts of the last open board: the images validation also works after a stop, when
/// the runner no longer holds a board.
type Opened = Arc<Mutex<Option<(Facts, UsbDeviceInfo)>>>;

/// One opening of a board: the bus, the board opener, the shared state and the selector (pinned after the first open).
struct Ctx {
    bus: Arc<dyn UsbBus>,
    opener: BoardOpener,
    shared: Arc<RadioShared>,
    wanted: Mutex<Selector>,
    opened: Opened,
}

/// The USRP B2xx driver on one USB bus.
#[derive(Clone)]
pub struct UsrpDriver {
    bus: Arc<dyn UsbBus>,
    opener: BoardOpener,
}

impl UsrpDriver {
    /// A driver for the boards of `bus`.
    pub fn new(bus: Arc<dyn UsbBus>) -> Self {
        let b = bus.clone();
        let opener: BoardOpener = Arc::new(move |info, values| open_real_board(&b, info, values));
        UsrpDriver { bus, opener }
    }

    /// A driver with its own board opener, for tests without hardware.
    #[cfg(test)]
    pub(crate) fn with_opener(bus: Arc<dyn UsbBus>, opener: BoardOpener) -> Self {
        UsrpDriver { bus, opener }
    }

    /// A driver for the USB bus of this system.
    pub fn platform() -> Self {
        Self::new(sdrkit_driver_usb::platform_bus())
    }
}

impl SourceDriver for UsrpDriver {
    fn descriptor(&self) -> &'static DriverDescriptor {
        &DESCRIPTOR
    }

    fn open(&self, address: &str, values: &Values) -> Result<Box<dyn Source>, DriverError> {
        let sel = Selector::parse(address)?;
        let shared = Arc::new(RadioShared::new(Arc::new(Mutex::new(None))));
        let opened = Arc::new(Mutex::new(None));
        let ctx = Arc::new(Ctx {
            bus: self.bus.clone(),
            opener: self.opener.clone(),
            shared: shared.clone(),
            wanted: Mutex::new(sel),
            opened: opened.clone(),
        });
        let c = ctx.clone();
        let opener: Opener<UsrpRadio> =
            Arc::new(move |values, _abort, notices| open_radio(&c, values, notices));
        let cfg = RunnerConfig {
            hooks: Some(Arc::new(UsrpHooks {
                shared: shared.clone(),
            })),
            ..RunnerConfig::new(format!("USRP {address}"), USB_ADVICE)
        };
        let runner = StreamRunner::open(cfg, opener, values)?;
        let layout = values.get(&RECEIVERS).layout();
        Ok(Box::new(UsrpSource {
            runner,
            layout,
            shared,
            tx: None,
            tx_seen_fault: 0,
            opened,
        }))
    }

    fn settings_at(&self, address: &str) -> Result<Vec<sdrkit_core::SettingDecl>, DriverError> {
        Selector::parse(address).map(|_| Vec::new())
    }

    fn invoke_kind(
        &self,
        id: CommandId,
        args: &Values,
        results: &mut Published,
    ) -> Result<Option<Record>, DriverError> {
        let _ = (id, args, results);
        Err(DriverError::NotNow {
            state: sdrkit_driver_core::Doing::Closed,
        })
    }
}

/// Opens the board of `info` for real: uploads the firmware if it boots from a bootloader, reads its identity,
/// picks the bitstream for the board model from the images folder, and opens the device.
fn open_real_board(
    bus: &Arc<dyn UsbBus>,
    info: &UsbDeviceInfo,
    values: &Values,
) -> Result<Arc<dyn Board>, DriverError> {
    let images = values.get(&IMAGES);
    let mut info = info.clone();
    if usrp_b2xx::boot::needs_firmware(&info)
        || select::is_bootloader(info.vendor_id, info.product_id)
    {
        let firmware = images::load_firmware(images)?;
        let re = usrp_b2xx::boot::boot(bus, &info, &firmware).map_err(device_error)?;
        let list = bus
            .devices()
            .map_err(|e| device_error(usrp_b2xx::Error::Usb(e)))?;
        info = select::find(&list, &Selector::pinned(&re)).unwrap_or(re);
    }
    let identity = usrp_b2xx::Device::probe_identity(bus, &info).map_err(device_error)?;
    let bitstream = images::load_bitstream(images, identity.product)?;
    let device = usrp_b2xx::Device::open(bus, &info, &bitstream).map_err(device_error)?;
    Ok(Arc::new(UsrpBoard { device, info }))
}

/// Opens the selected board and returns its radio for the runner to configure.
fn open_radio(
    ctx: &Ctx,
    values: &Values,
    notices: &Notices,
) -> Result<UsrpRadio, DriverError> {
    let list = ctx
        .bus
        .devices()
        .map_err(|e| device_error(usrp_b2xx::Error::Usb(e)))?;
    let sel = lock(&ctx.wanted).clone();
    let info = select::find(&list, &sel)?;
    let board = (ctx.opener)(&info, values)?;
    let facts = board.facts();
    *lock(&ctx.opened) = Some((facts.clone(), info.clone()));
    let name = identity_name(&facts.identity);
    notices.log(format!(
        "USRP {}: firmware {}.{}, FPGA {}.{}, serial {}",
        name,
        facts.firmware_version.0,
        facts.firmware_version.1,
        facts.fpga_version.0,
        facts.fpga_version.1,
        facts.identity.serial
    ));
    let pinned = if facts.identity.serial.is_empty() {
        Selector::pinned(&info)
    } else {
        Selector::Serial(facts.identity.serial.to_ascii_lowercase())
    };
    *lock(&ctx.wanted) = pinned;
    Ok(UsrpRadio::new(board, ctx.shared.clone()))
}

/// The restart hook: a change of rate, receivers or images needs the stream stopped and started again.
struct UsrpHooks {
    shared: Arc<RadioShared>,
}

impl std::fmt::Debug for UsrpHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsrpHooks").finish()
    }
}

impl RunnerHooks for UsrpHooks {
    fn restart_needed(&self, values: &Values) -> bool {
        let key = RestartKey::of(values);
        *lock(&self.shared.restart) != key
    }

    fn extra_loss(&self) -> (u64, u64) {
        (0, self.shared.tx_faults.load(Ordering::Relaxed))
    }
}

/// An open USRP: the runner of its receive side and the second ring when the layout is `Separate(2)`.
struct UsrpSource {
    runner: StreamRunner<UsrpRadio>,
    layout: StreamLayout,
    shared: Arc<RadioShared>,
    tx: Option<Arc<tx::TxShared>>,
    tx_seen_fault: u64,
    opened: Opened,
}

impl Source for UsrpSource {
    fn capabilities(&self) -> &Capabilities {
        self.runner.capabilities()
    }

    fn settings(&self) -> Vec<sdrkit_core::SettingDecl> {
        self.runner.settings()
    }

    fn start(&mut self, sink: RingWriter) -> Result<Started, DriverError> {
        self.start_streams(vec![sink])
    }

    fn start_streams(&mut self, mut sinks: Vec<RingWriter>) -> Result<Started, DriverError> {
        let rings = match self.layout {
            StreamLayout::Separate(n) => n,
            _ => 1,
        };
        if sinks.is_empty() || sinks.len() > rings {
            return Err(DriverError::Streams {
                given: sinks.len(),
                has: rings,
            });
        }
        let second = if sinks.len() == 2 { sinks.pop() } else { None };
        let first = sinks.pop().ok_or(DriverError::Streams {
            given: 0,
            has: rings,
        })?;
        // Keep the running stream's second ring and its stats when the start is refused.
        let old_aux = lock(&self.shared.aux).take();
        let old_stats = lock(&self.shared.aux_stats).take();
        if let Some(second) = second {
            let stats = second.stats();
            *lock(&self.shared.aux_stats) = Some(stats);
            *lock(&self.shared.aux) = Some(second);
        }
        match self.runner.start(first) {
            Ok(started) => Ok(started),
            Err(e) => {
                *lock(&self.shared.aux) = old_aux;
                *lock(&self.shared.aux_stats) = old_stats;
                Err(e)
            }
        }
    }

    fn apply(&mut self, values: &Values) -> Result<Retuned, DriverError> {
        let opened = lock(&self.opened).clone();
        let facts = self
            .shared
            .board()
            .map(|b| b.facts())
            .or_else(|| opened.as_ref().map(|(facts, _)| facts.clone()));
        if let Some(facts) = facts {
            RxConfig::from_values(values, &facts)?;
            let images = values.get(&IMAGES).trim();
            if images != self.shared.rx_config().images {
                let firmware = opened.as_ref().is_some_and(|(_, info)| {
                    usrp_b2xx::boot::needs_firmware(info)
                        || is_bootloader(info.vendor_id, info.product_id)
                });
                if images::check_images(images, facts.identity.product, firmware).is_err() {
                    return Err(DriverError::Refused {
                        id: own_id(UsrpSetting::Images),
                    });
                }
            }
        }
        let r = self.runner.apply(values)?;
        if r == Retuned::NeedsRestart {
            self.layout = values.get(&RECEIVERS).layout();
        }
        Ok(r)
    }

    fn stop(&mut self) {
        self.runner.stop();
        if let Some(t) = self.tx.take() {
            t.close();
        }
        lock(&self.shared.aux).take();
        lock(&self.shared.aux_stats).take();
    }

    fn sample_type(&self) -> SampleType {
        SampleType::Cs16
    }

    fn link(&self) -> Link {
        self.runner.link()
    }

    fn poll(&mut self, results: &mut Results) -> Polled {
        let polled = self.runner.poll(results);
        if let Some(t) = self.tx.as_ref() {
            if let Some(line) = t.fault_report(&mut self.tx_seen_fault) {
                results.problem(&line);
            }
        }
        polled
    }

    fn loss(&self) -> Option<LossReport> {
        self.runner.loss()
    }

    fn reconnect(&mut self) -> Result<(), DriverError> {
        self.runner.reconnect()
    }

    fn tx_schema(&self) -> Option<Arc<sdrkit_core::Schema>> {
        let limits = self.runner.capabilities().transmit.as_ref()?;
        Some(sdrkit_driver_core::tx_schema(
            UsrpTxSetting::SETTINGS,
            limits,
        ))
    }

    fn transmitter(&mut self, values: &Values) -> Result<Box<dyn Transmitter>, DriverError> {
        if self.tx.as_ref().is_some_and(|t| !t.is_closed()) {
            return Err(DriverError::NotNow {
                state: Doing::Running,
            });
        }
        let board = self.shared.board().ok_or(DriverError::NotNow {
            state: Doing::Stopped,
        })?;
        let (t, shared) = tx::UsrpTransmitter::open(board, self.shared.clone(), values)?;
        self.tx = Some(shared);
        self.tx_seen_fault = 0;
        Ok(Box::new(t))
    }

    fn layout(&self) -> StreamLayout {
        self.layout
    }
}

impl Drop for UsrpSource {
    fn drop(&mut self) {
        self.stop();
    }
}
