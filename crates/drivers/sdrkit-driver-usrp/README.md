# sdrkit-driver-usrp

The `usrp` driver for Ettus/NI USRP B2xx boards over USB. Settings, readings and
addresses are in the generated page [`docs/drivers/usrp.md`](../../../docs/drivers/usrp.md);
this file covers the hardware test set, the bench and the open hardware
findings.

## Bench

- Board: LibreSDR B220mini, serial `BADC10E` (reports as USRP B210, revision 4,
  FX3 firmware 8.0, FPGA 16.2, USB 3 SuperSpeed), address `usrp:BADC10E`
  (`usrp:` picks it when it is the only board).
- Images: `/Users/tom/src/uhd/tmp/uhd-images` (`usrp_b200_fw.hex` and the
  LibreSDR `usrp_b210_fpga.bin`). Pass it as the `images` setting or through
  `SDRKIT_USRP_IMAGES`. Do not replace the LibreSDR bitstream with a stock
  Ettus one; the board's EEPROM says B210 and the stock bitstream does not
  match its wiring and clocking.
- The bench B210 has no TX/RX loopback attenuator. The loopback test needs one
  from TX/RX to RX2 at 100 MHz.

## Hardware tests

`tests/hw.rs` holds ignored, env-gated tests. Each prints `PASS <test>:
<measurements>` with `--nocapture`.

```sh
SDRKIT_USRP_RADIO=usrp:BADC10E SDRKIT_USRP_IMAGES=/Users/tom/src/uhd/tmp/uhd-images \
  cargo test -p sdrkit-driver-usrp --test hw -- --ignored --nocapture --test-threads=1
```

| Test | What it checks |
|---|---|
| `enumerate_and_read_facts` | Opens the board; product, revision, serial, firmware, FPGA, USB speed, LO lock |
| `rx_one_channel_receives_at_the_asked_rate` | 2 s of receive at `SDRKIT_USRP_RATE` (default 5.76 MS/s) and `SDRKIT_USRP_CENTRE` (default 100 MHz): samples against the asked rate, level, counters |
| `rx_two_channels_are_aligned` | `receivers=both` (two rings) then `receivers=interleaved` (one ring, twice the samples); alignment reading |
| `tuner_rate_and_gain_read_back` | Centre, rate and LO lock read back; live retune; gain change (level step); rate change with restart |
| `rate_planning_at_5_76_msps_and_62_5_ksps` | The cell and meshcore sample rates: read-back, samples and LO lock at both |
| `loss_counters_are_reported` | Device overflows, lost packets, queue drops and radio-lost stay reported and steady |
| `timed_tx_burst_is_acknowledged` | A timed burst is pushed, flushed, drained and acknowledged (needs `SDRKIT_USRP_TX=1`) |
| `tx_burst_loopback_at_100_mhz` | The same through an attenuator from TX/RX to RX2, looking for the tone in the received samples (needs `SDRKIT_USRP_TX=1` and `SDRKIT_USRP_LOOPBACK=1`) |

Optional knobs: `SDRKIT_USRP_SERIAL` (the serial the board must report),
`SDRKIT_USRP_RATE`, `SDRKIT_USRP_CENTRE`, `SDRKIT_USRP_TX`, `SDRKIT_USRP_LOOPBACK`.

`examples/usrp_probe.rs` is the manual receive check: it prints the board facts,
receives for 2 s and prints the samples, level and counters. It never transmits.
`SDRKIT_USRP_RECORD=<file>` saves the recorded USB exchange.

```sh
cargo run -p sdrkit-driver-usrp --example usrp_probe -- usrp:BADC10E 100 5.76
```

## Stack checks

Once the TX path works on the bench, the existing stack tests exercise the driver
end to end:

```sh
sdrkit run cell --source usrp:BADC10E --freq 940e6 --rate 5.76M --gain 45 --set receivers=both
sdrkit run meshcore --source usrp:BADC10E --freq 869.618e6 --rate 62.5k
```

and meshcore transmit through the same source (`--source usrp:BADC10E`, see
`docs/cli.md` for the transmit switches). `set images=/Users/tom/src/uhd/tmp/uhd-images`
when `$UHD_IMAGES_DIR` does not name the images folder.

## Verified on the bench (BADC10E, 2026-12-23)

- Open and facts: `PASS enumerate: product B210 revision 4 serial BADC10E,
  firmware 8.0, FPGA 16.2, USB SuperSpeed (5 Gbit/s), LO locked Some(true)`.
- One-channel receive at 5.76 MS/s: 11,518,434 samples in 2 s (100.0 % of the
  asked rate), 0 device overflows, 0 lost packets, 0 queue drops, 0 radio-lost.
- Rates 5.76 MS/s and 62.5 kS/s: device reports the asked rate exactly, 100.0 %
  of the samples in 1 s, LO locked at both.
- Live retune 940 MHz → 915 MHz, gain 20 → 70 dB (+26.7 dB at the antenna),
  rate change 2 → 5.76 MS/s with a stream restart: all read back as set.
- `rx_two_channels`, `timed_tx_burst_is_acknowledged` and the loopback test
  could not pass on this bench; see the open findings.

## Open hardware findings (BADC10E)

1. **Two-channel receive start fails in the sample-alignment calibration.**
   `receivers=both` fails on every try with `sample alignment calibration: no
   clear match on radio 1 (margin 1.0)` (at 1, 2, 5.76 and 10 MS/s). With
   `OpenOptions { align_channels: false }` both receive channels stream at the
   full rate with identical timestamps and similar levels (radio 0 −41.9 dBFS,
   radio 1 −42.3 dBFS at 2 MS/s), so the receive paths and the rest of
   two-channel bring-up are fine; only the calibration burst's radio-1 packets
   are missing. The calibration sends one burst to both radios with the
   radios' packets interleaved, so it most likely runs into finding 2 below.
2. **The data-OUT path loses every second burst transfer on this board.**
   Sending repeated single-packet timed bursts from the host gives: burst 0
   acknowledged (`TX_EVENT_BURST_ACK`), burst 1 no report, burst 2 `SEQ_ERROR`
   with expected sequence `N-1` for sent `N`, burst 3 no report, and so on;
   independent of burst size (500, 1024, 2040, 4086 samples) and of gaps
   between bursts. Multi-packet bursts time out waiting for the end-of-burst
   report. **The same happens with stock UHD 4.11** on this host and board: a
   small UHD TX program shows the same alternating pattern for bursts and ~490
   `SEQ_ERROR` events over a 1 s continuous stream at 2 MS/s, so this is not a
   defect of the crate or of this driver but of the board's data-OUT path
   (LibreSDR bitstream/FX3 GPIF/DMA handling on macOS) and it blocks both
   two-channel receive (finding 1) and transmit on this bench. The UHD baseline
   programs are in the worktree's gitignored `tmp/` (`uhd_tx_burst.cpp`,
   `uhd_tx2.cpp`). Next steps: `sdrkit usb record` a burst and compare with a
   stock Ettus B210, and check the LibreSDR bitstream's GPIF/deframer with a
   different host OS or a rebuilt bitstream.

## Risks to verify on the board

- TX two-channel zero-fill and timed start (`TX_START_LEAD`), end-of-burst
  acknowledgement and drain; transmit needs RX started first.
- Master clock planning at 5.76 MS/s and 62.5 kS/s (the cell and meshcore
  rates) without drifting retunes. Both rates now verified for receive.
- macOS transfer sizes through `sdrkit-driver-usb` (nusb): short transfers and
  the FS/HS/SS packet-size corner cases.
