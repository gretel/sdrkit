//! USB transport: device enumeration and open, interface claim, vendor
//! control transfers and queued bulk IN/OUT with a pool of in-flight
//! transfers.
//!
//! At sustained multi-megasample rates a single bulk transfer at a time is
//! not enough: the host controller must always hold several pending IN
//! requests so the device FIFO never backs up between completions.
//! [`BulkIn`] keeps a ring of transfers in flight; [`BulkOut`] bounds the
//! number of in-flight OUT transfers. Both are blocking wrappers around
//! the [`sdrkit_driver_usb`] traits, so nothing here touches an async
//! runtime.

use crate::Error;
use sdrkit_driver_usb::{
    Setup, Speed, UsbBus, UsbDevice as UsbDeviceTrait, UsbDeviceInfo, UsbError,
};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Ettus Research vendor ID.
pub const VID_ETTUS: u16 = 0x2500;
/// National Instruments vendor ID.
pub const VID_NI: u16 = 0x3923;
/// Cypress vendor ID (FX3 with no board identity programmed).
pub const VID_CYPRESS: u16 = 0x04B4;

/// B200 / B210.
pub const PID_B200: u16 = 0x0020;
/// B200mini.
pub const PID_B200MINI: u16 = 0x0021;
/// B205mini.
pub const PID_B205MINI: u16 = 0x0022;
/// B206mini.
pub const PID_B206MINI: u16 = 0x0023;
/// NI USRP-2900 (B200 equivalent).
pub const PID_NI_2900: u16 = 0x7813;
/// NI USRP-2901 (B210 equivalent).
pub const PID_NI_2901: u16 = 0x7814;
/// FX3 ROM bootloader.
pub const PID_FX3_ROM: u16 = 0x00F3;
/// FX3 second-stage bootloader with no board identity.
pub const PID_FX3_BOOT: u16 = 0x00F0;

/// Interface used for vendor control requests (no endpoints).
pub const IFACE_CONTROL: u8 = 0;
/// Interface carrying the sample data OUT endpoint.
pub const IFACE_DATA_OUT: u8 = 1;
/// Interface carrying the sample data IN endpoint.
pub const IFACE_DATA_IN: u8 = 2;
/// Interface carrying the FPGA settings-bus OUT endpoint.
pub const IFACE_CTRL_OUT: u8 = 3;
/// Interface carrying the FPGA settings-bus IN endpoint.
pub const IFACE_CTRL_IN: u8 = 4;

/// Sample data OUT (host to device) bulk endpoint.
pub const EP_DATA_OUT: u8 = 0x02;
/// Sample data IN (device to host) bulk endpoint.
pub const EP_DATA_IN: u8 = 0x86;
/// FPGA settings-bus command bulk endpoint.
pub const EP_CTRL_OUT: u8 = 0x04;
/// FPGA settings-bus response bulk endpoint.
pub const EP_CTRL_IN: u8 = 0x88;

/// Upper bound on the time [`BulkIn::flush`] spends discarding data.
pub const FLUSH_LIMIT: Duration = Duration::from_millis(500);

/// True for VID:PID pairs of a B2xx with its board identity programmed.
pub fn is_b2xx(vid: u16, pid: u16) -> bool {
    matches!(
        (vid, pid),
        (VID_ETTUS, PID_B200 | PID_B200MINI | PID_B205MINI | PID_B206MINI)
            | (VID_NI, PID_NI_2900 | PID_NI_2901)
    )
}

/// True for VID:PID pairs of a bare FX3 bootloader.
pub fn is_fx3_bootloader(vid: u16, pid: u16) -> bool {
    vid == VID_CYPRESS && matches!(pid, PID_FX3_ROM | PID_FX3_BOOT)
}

/// An opened USB device with its vendor-control interface claimed.
///
/// The underlying [`UsbDeviceTrait`] methods take `&mut self`, so the
/// device is held behind a mutex and each call locks it for its duration.
pub struct UsbDevice {
    inner: Mutex<Box<dyn UsbDeviceTrait>>,
    info: UsbDeviceInfo,
}

impl UsbDevice {
    /// Open the device described by `info` on `bus` and claim the control
    /// interface.
    pub fn open(bus: &Arc<dyn UsbBus>, info: &UsbDeviceInfo) -> Result<Self, Error> {
        let mut device = bus.open(info.id).map_err(Error::Usb)?;
        device.claim(IFACE_CONTROL).map_err(Error::Usb)?;
        Ok(Self {
            inner: Mutex::new(device),
            info: info.clone(),
        })
    }

    /// Negotiated bus speed, as reported by the bus listing.
    pub fn speed(&self) -> Speed {
        self.info.speed
    }

    /// True when the link runs at SuperSpeed or faster.
    pub fn is_superspeed(&self) -> bool {
        matches!(self.info.speed, Speed::Super | Speed::SuperPlus)
    }

    /// Claim another interface of the device.
    pub fn claim(&self, interface: u8) -> Result<(), Error> {
        self.lock().claim(interface).map_err(Error::Usb)
    }

    /// Vendor request, device to host. Returns the bytes received.
    pub fn vendor_in(
        &self,
        request: u8,
        value: u16,
        index: u16,
        length: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0u8; length];
        let n = self
            .lock()
            .control_in(
                Setup::vendor(request, value, index).input(),
                &mut buf,
                timeout,
            )
            .map_err(control_error)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Vendor request, host to device. Returns the bytes sent; the
    /// synchronous control-out call reports no short count, so this is
    /// always `data.len()` on success.
    pub fn vendor_out(
        &self,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
        timeout: Duration,
    ) -> Result<usize, Error> {
        self.lock()
            .control_out(
                Setup::vendor(request, value, index).output(),
                data,
                timeout,
            )
            .map_err(control_error)?;
        Ok(data.len())
    }

    /// Start a bulk IN stream on `endpoint` with `queued` transfers of
    /// `transfer_size` bytes in flight.
    pub fn bulk_in(
        &self,
        endpoint: u8,
        transfer_size: usize,
        queued: usize,
    ) -> Result<BulkIn, Error> {
        let inner = self
            .lock()
            .bulk_in(endpoint, transfer_size, queued)
            .map_err(Error::Usb)?;
        Ok(BulkIn::new(inner))
    }

    /// Start a queued bulk OUT writer on `endpoint` with `queued` buffers
    /// of `transfer_size` bytes.
    pub fn bulk_out(
        &self,
        endpoint: u8,
        transfer_size: usize,
        queued: usize,
    ) -> Result<BulkOut, Error> {
        let inner = self
            .lock()
            .bulk_out_queue(endpoint, transfer_size, queued)
            .map_err(Error::Usb)?;
        Ok(BulkOut::new(inner, queued))
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn UsbDeviceTrait>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A blocking control transfer that times out is cancelled by the host;
/// report that as a timeout.
fn control_error(e: UsbError) -> Error {
    match e {
        UsbError::Timeout => Error::Timeout("control transfer"),
        other => Error::Usb(other),
    }
}

/// Bulk IN endpoint with a ring of in-flight transfers.
///
/// The wrapped [`sdrkit_driver_usb::BulkIn`] submits its idle buffers on
/// every [`next`](Self::next). [`clear_halt`](Self::clear_halt) (and so
/// [`flush`](Self::flush)) drains them, and [`fill`](Self::fill) puts
/// them back in flight without waiting. The slice `next` returns is the
/// actual bytes of one completed transfer, so a short transfer comes back
/// short.
pub struct BulkIn {
    inner: Box<dyn sdrkit_driver_usb::BulkIn>,
}

impl BulkIn {
    fn new(inner: Box<dyn sdrkit_driver_usb::BulkIn>) -> Self {
        Self { inner }
    }

    /// Put the idle buffers in flight without waiting for a transfer.
    ///
    /// The backend submits its idle buffers before it waits, and a zero
    /// timeout leaves them queued, so this arms the ring ahead of a device
    /// stream start. A transfer already completed comes back from the
    /// zero-timeout call and is discarded; callers flush first, so only
    /// stale data is dropped.
    pub fn fill(&mut self) {
        let _ = self.inner.next(Duration::ZERO);
    }

    /// Wait for the oldest in-flight transfer and return its data.
    ///
    /// On timeout the in-flight transfers stay queued, so no data is lost
    /// by a short timeout.
    pub fn next(&mut self, timeout: Duration) -> Result<Vec<u8>, Error> {
        match self.inner.next(timeout) {
            Ok(data) => Ok(data.to_vec()),
            Err(UsbError::Timeout) => Err(Error::Timeout("bulk IN transfer")),
            Err(e) => Err(Error::Usb(e)),
        }
    }

    /// Discard any data the device still has queued on this endpoint by
    /// reading until the endpoint stays idle for `idle`. Gives up after
    /// [`FLUSH_LIMIT`] even if data keeps arriving, so a device that never
    /// goes quiet cannot stall the caller. A read error clears the halt to
    /// recover the endpoint; an idle endpoint is left untouched.
    pub fn flush(&mut self, idle: Duration) {
        let deadline = Instant::now() + FLUSH_LIMIT;
        while Instant::now() < deadline {
            match self.next(idle) {
                Ok(_) => {}
                Err(Error::Timeout(_)) => break,
                Err(_) => {
                    let _ = self.clear_halt();
                    break;
                }
            }
        }
    }

    /// Clear a halt condition on the endpoint and re-queue the transfers;
    /// data in flight is lost.
    pub fn clear_halt(&mut self) -> Result<(), Error> {
        self.inner.clear_halt().map_err(Error::Usb)
    }
}

/// Bulk OUT endpoint with a bounded number of in-flight transfers and a
/// pool of reusable buffers.
pub struct BulkOut {
    inner: Box<dyn sdrkit_driver_usb::BulkOut>,
    depth: usize,
    spare: Vec<Vec<u8>>,
}

impl BulkOut {
    fn new(inner: Box<dyn sdrkit_driver_usb::BulkOut>, depth: usize) -> Self {
        Self {
            inner,
            depth: depth.max(1),
            spare: Vec::new(),
        }
    }

    /// Take an empty buffer from the pool.
    pub fn buffer(&mut self) -> Vec<u8> {
        let mut buf = self.spare.pop().unwrap_or_default();
        buf.clear();
        buf
    }

    /// Hand a buffer back to the pool.
    fn reuse(&mut self, buf: Vec<u8>) {
        if self.spare.len() < self.depth {
            self.spare.push(buf);
        }
    }

    /// Queue one transfer. Waits for a slot if `depth` transfers are
    /// already in flight. The data is copied into one of the writer's
    /// buffers; the caller's buffer is returned to the pool.
    pub fn submit(&mut self, data: Vec<u8>) -> Result<(), Error> {
        self.submit_inner(data, None)
    }

    fn submit_inner(&mut self, data: Vec<u8>, deadline: Option<Instant>) -> Result<(), Error> {
        while self.inner.in_flight() >= self.depth {
            let left = match deadline {
                Some(d) => {
                    let l = d.saturating_duration_since(Instant::now());
                    if l.is_zero() {
                        return Err(Error::Timeout("bulk OUT transfer"));
                    }
                    l
                }
                None => Duration::from_secs(1),
            };
            match self.inner.completed(left) {
                None => break,
                Some(Ok(_)) => {}
                // Still in flight; wait again for the next completion.
                Some(Err(UsbError::Timeout)) => {}
                Some(Err(e)) => return Err(Error::Usb(e)),
            }
        }
        if data.len() > self.inner.transfer_size() {
            return Err(Error::InvalidArgument(
                "bulk OUT transfer longer than the writer buffer",
            ));
        }
        let buf = self.inner.buffer().ok_or(Error::Usb(UsbError::Busy))?;
        buf[..data.len()].copy_from_slice(&data);
        self.inner.submit(data.len()).map_err(Error::Usb)?;
        self.reuse(data);
        Ok(())
    }

    /// Wait until every queued transfer has completed.
    pub fn drain(&mut self) -> Result<(), Error> {
        self.drain_inner(None)
    }

    fn drain_inner(&mut self, deadline: Option<Instant>) -> Result<(), Error> {
        let mut result = Ok(());
        while self.inner.in_flight() > 0 {
            let left = match deadline {
                Some(d) => {
                    let l = d.saturating_duration_since(Instant::now());
                    if l.is_zero() {
                        return Err(Error::Timeout("bulk OUT transfer"));
                    }
                    l
                }
                None => Duration::from_secs(1),
            };
            match self.inner.completed(left) {
                None => break,
                Some(Ok(_)) => {}
                // Still in flight; wait again for the next completion.
                Some(Err(UsbError::Timeout)) => {}
                Some(Err(e)) => result = Err(Error::Usb(e)),
            }
        }
        result
    }

    /// Send one transfer and wait for it, with a timeout. On timeout the
    /// in-flight transfers are cancelled.
    pub fn send(&mut self, data: Vec<u8>, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + timeout;
        let result = self
            .submit_inner(data, Some(deadline))
            .and_then(|()| self.drain_inner(Some(deadline)));
        match result {
            Err(Error::Timeout(_)) => {
                self.cancel();
                Err(Error::Timeout("bulk OUT transfer"))
            }
            other => other,
        }
    }

    /// Cancel all in-flight transfers and return their buffers to the
    /// pool.
    pub fn cancel(&mut self) {
        self.inner.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdrkit_driver_usb::fake::FakeUsb;

    const T: Duration = Duration::from_millis(100);

    #[test]
    fn id_classification() {
        assert!(is_b2xx(0x2500, 0x0020));
        assert!(is_b2xx(0x2500, 0x0021));
        assert!(is_b2xx(0x3923, 0x7814));
        assert!(!is_b2xx(0x04B4, 0x00F3));
        assert!(!is_b2xx(0x2500, 0x0002));
        assert!(is_fx3_bootloader(0x04B4, 0x00F3));
        assert!(is_fx3_bootloader(0x04B4, 0x00F0));
        assert!(!is_fx3_bootloader(0x2500, 0x0020));
    }

    fn bus(text: &str) -> (FakeUsb, Arc<dyn UsbBus>) {
        let fake = FakeUsb::from_text(text).unwrap();
        let bus: Arc<dyn UsbBus> = Arc::new(fake.clone());
        (fake, bus)
    }

    #[test]
    fn vendor_control_transfers_follow_the_script() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1 speed=super product="B200"
open 1
claim 1 0
in 1 c0 a0 0000 0000 4 -> deadbeef
out 1 40 a1 0001 0002 0102
"#,
        );
        let devices = bus.devices().unwrap();
        assert!(devices[0].speed == Speed::Super);
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        assert!(dev.is_superspeed());
        assert_eq!(dev.speed(), Speed::Super);
        assert_eq!(
            dev.vendor_in(0xa0, 0, 0, 4, T).unwrap(),
            [0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(dev.vendor_out(0xa1, 1, 2, &[1, 2], T).unwrap(), 2);
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_returns_fixed_and_short_transfers() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bulk 1 86 0001020304050607
bulk 1 86 0809
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut stream = dev.bulk_in(EP_DATA_IN, 8, 4).unwrap();
        // A full transfer, then a short one.
        assert_eq!(stream.next(T).unwrap(), [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(stream.next(T).unwrap(), [8, 9]);
        // No more data: a short timeout leaves the queue intact.
        assert!(matches!(
            stream.next(Duration::from_millis(5)),
            Err(Error::Timeout("bulk IN transfer"))
        ));
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_errors_map_to_driver_errors() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bulk 1 86 !stall
halt 1 86
bulk 1 86 !unplug
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut stream = dev.bulk_in(EP_DATA_IN, 8, 4).unwrap();
        assert!(matches!(stream.next(T), Err(Error::Usb(UsbError::Stall))));
        stream.clear_halt().unwrap();
        assert!(matches!(
            stream.next(T),
            Err(Error::Usb(UsbError::Unplugged))
        ));
        fake.check().unwrap();
    }

    #[test]
    fn bulk_out_queue_honours_depth() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bout 1 02 01020304 -> 4
bout 1 02 0506 -> 2
bout 1 02 0708 -> 2
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        // Two transfers can be in flight; a third waits for the first.
        let mut out = dev.bulk_out(EP_DATA_OUT, 4, 2).unwrap();
        out.submit(vec![1, 2, 3, 4]).unwrap();
        out.submit(vec![5, 6]).unwrap();
        out.submit(vec![7, 8]).unwrap();
        out.drain().unwrap();
        fake.check().unwrap();
    }

    #[test]
    fn bulk_out_errors_map_to_driver_errors() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bout 1 02 0102 -> !stall
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut out = dev.bulk_out(EP_DATA_OUT, 4, 2).unwrap();
        out.submit(vec![1, 2]).unwrap();
        assert!(matches!(out.drain(), Err(Error::Usb(UsbError::Stall))));
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_flush_discards_data_without_clearing_a_healthy_endpoint() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bulk 1 86 0102
bulk 1 86 0304
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut stream = dev.bulk_in(EP_DATA_IN, 8, 4).unwrap();
        stream.flush(Duration::from_millis(5));
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_flush_clears_the_halt_after_a_read_error() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bulk 1 86 0102
bulk 1 86 !stall
halt 1 86
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut stream = dev.bulk_in(EP_DATA_IN, 8, 4).unwrap();
        stream.flush(Duration::from_millis(5));
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_fill_discards_ready_data_without_waiting() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bulk 1 86 0102
bulk 1 86 after=20ms 0304
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut stream = dev.bulk_in(EP_DATA_IN, 8, 4).unwrap();
        // The ready transfer is dropped; the delayed one is not consumed
        // by fill and arrives on the next blocking read.
        stream.fill();
        assert_eq!(stream.next(T).unwrap(), [3, 4]);
        fake.check().unwrap();
    }

    #[test]
    fn bulk_in_fill_calls_next_with_a_zero_timeout() {
        struct Probe(Arc<Mutex<Vec<Duration>>>);
        impl sdrkit_driver_usb::BulkIn for Probe {
            fn endpoint(&self) -> u8 {
                EP_DATA_IN
            }

            fn transfer_size(&self) -> usize {
                512
            }

            fn next(&mut self, timeout: Duration) -> Result<&[u8], UsbError> {
                self.0.lock().unwrap().push(timeout);
                Err(UsbError::Timeout)
            }

            fn clear_halt(&mut self) -> Result<(), UsbError> {
                Ok(())
            }
        }
        let timeouts = Arc::new(Mutex::new(Vec::new()));
        let mut stream = BulkIn::new(Box::new(Probe(Arc::clone(&timeouts))));
        stream.fill();
        assert_eq!(*timeouts.lock().unwrap(), [Duration::ZERO]);
    }

    #[test]
    fn bulk_out_send_round_trips_one_transfer() {
        let (fake, bus) = bus(
            r#"sdrkit-usb 1
mode strict
device 1 2500:0020 bus="1" ports=1
open 1
claim 1 0
bout 1 04 0102
"#,
        );
        let devices = bus.devices().unwrap();
        let dev = UsbDevice::open(&bus, &devices[0]).unwrap();
        let mut out = dev.bulk_out(EP_CTRL_OUT, 512, 4).unwrap();
        let mut buf = out.buffer();
        buf.extend_from_slice(&[1, 2]);
        out.send(buf, T).unwrap();
        fake.check().unwrap();
    }
}
