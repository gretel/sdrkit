# usrp-b2xx in sdrkit

Vendored copy of the MIT-licensed `usrp-b2xx` crate by xAIDRA Pty Ltd (Dan Kennedy):
<https://github.com/xaidra/usrp-b2xx>, at commit
`3ae254ed62d845627715101a0e87ccd689a1f19d`.

The upstream README is [README.md](README.md) and the licence is [LICENSE](LICENSE)
(Copyright (c) 2026 xAIDRA Pty Ltd).

## Changes from upstream

At vendoring, `src/`, `LICENSE` and `README.md` are byte-for-byte upstream as of the commit above. The
crate's metadata differs as follows:

- `examples/` and the asynchronous hardware test `tests/hw.rs` are omitted, and `Cargo.toml` drops the
  `hw-tests` feature that only that test uses. The hardware test needs a device attached and an async
  test runtime; no firmware or bitstream images are bundled.
- `Cargo.toml` adds a `description`.
- The crate is an explicit member of the sdrkit Cargo workspace (`crates/drivers/usrp-b2xx`), because
  the workspace glob `crates/*/sdrkit-*` does not match its directory name.

## Port to sdrkit-driver-usb (synchronous)

The USB transport was replaced with the `sdrkit-driver-usb` traits and the whole crate made blocking,
removing the `nusb` and `tokio` dependencies:

- `transport.rs` now opens devices through an `Arc<dyn sdrkit_driver_usb::UsbBus>` and reports
  `UsbDeviceInfo`/`Speed` instead of `nusb` types. `BulkIn` and `BulkOut` are blocking wrappers over
  `Box<dyn sdrkit_driver_usb::BulkIn/BulkOut>`; `BulkOut::send_blocking` is now `BulkOut::send`.
- `boot.rs`, `device.rs` and the stream/tx handles are all synchronous: `Device::open*` take the bus and
  `&UsbDeviceInfo`; `Device::transmit`/`transmit_aligned`/`start_tx`, `TxStream::send/flush/finish` and
  `RxStream::recv/next` no longer return futures (`recv_blocking` is kept as an alias). `tokio::sync::mpsc`
  became `std::sync::mpsc`, `tokio::sync::Mutex` became `std::sync::Mutex` (the transmit path is guarded
  by an `owned` flag plus a `Condvar` so a continuous stream still keeps bursts out), and
  `tokio::task::yield_now` became `std::thread::yield_now`.
- `Error::Transfer(nusb::transfer::TransferError)` became `Error::Usb(sdrkit_driver_usb::UsbError)`.
  USB timeouts still surface as `Error::Timeout`, and other USB failures as `Error::Usb`.
- `transport.rs` gained unit tests over `sdrkit-driver-usb`'s `FakeUsb` scripted bus (vendor control
  in/out, bulk IN with fixed transfer size and short transfers, bulk OUT queue, and error mapping).

Changes made by later tasks of the sdrkit USRP plan are appended to this list.
