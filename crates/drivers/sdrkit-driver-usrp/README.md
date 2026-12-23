# sdrkit-driver-usrp

The `usrp` driver for Ettus/NI USRP B2xx boards over USB. Settings, readings and
addresses are in the generated page [`docs/drivers/usrp.md`](../../../docs/drivers/usrp.md);
this file covers the hardware test set, the bench and the open hardware
findings.

## Bench

- Board: LibreSDR B220mini, serial `BADC10E` (reports as USRP B210, revision 4,
  FX3 firmware 8.0, FPGA 16.1 with the v16.1 golden bitstream, USB 3 SuperSpeed),
  address `usrp:BADC10E` (`usrp:` picks it when it is the only board).
- Images: a folder with `usrp_b200_fw.hex` and the LibreSDR `usrp_b210_fpga.bin`.
  Pass it as the `images` setting or through `SDRKIT_USRP_IMAGES`. Use the
  committed v16.1 golden bitstream (`git show HEAD:usrp_b210_fpga.bin` of the
  LibreSDR repository, sha256 `e1ba98d8…`, FPGA 16.1) or the original bkerler
  bitstream (sha256 `c503101c…`, FPGA 16.0); both pass receive, two-channel
  alignment and transmit. Do not use the 16.2 build (sha256 `01eaeb6e…`): it
  drops every other GPIF buffer (see the bitstream finding below). Do not
  replace the LibreSDR bitstream with a stock Ettus one; the board's EEPROM says
  B210 and the stock bitstream does not match its wiring and clocking.
- The bench B210 has no TX/RX loopback attenuator. The loopback test needs one
  from TX/RX to RX2 at 100 MHz.

## Hardware tests

`tests/hw.rs` holds ignored, env-gated tests. Each prints `PASS <test>:
<measurements>` with `--nocapture`.

```sh
SDRKIT_USRP_RADIO=usrp:BADC10E SDRKIT_USRP_IMAGES=<images folder> \
  cargo test -p sdrkit-driver-usrp --test hw -- --ignored --nocapture --test-threads=1
```

The images folder must hold `usrp_b200_fw.hex` and the v16.1 golden `usrp_b210_fpga.bin`
(see Bench).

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

The existing stack tests exercise the driver end to end:

```sh
sdrkit run cell --source usrp:BADC10E --freq 940e6 --rate 5.76M --gain 45 --set receivers=both --seconds 10
sdrkit run meshcore --source usrp:BADC10E --freq 869.618e6 --rate 1M --seconds 10
```

- `cell` with `receivers=both`: 10 s at 5.76 MS/s, 58,086,576 samples, 0 lost.
- `meshcore` receive: 10 s at 1 MS/s, 0 lost. The stack rejects 62.5 kS/s with
  `the stack needs at least 1000000 samples a second`; 62.5 kS/s is verified at
  the radio level by `rate_planning_at_5_76_msps_and_62_5_ksps`.

Transmit from a stack, for example a MeshCore advert:

```sh
printf 'set engine transmit_allowed=true\nset radio tx_power=-10\ncall stack mc.advert\n' | \
  sdrkit run meshcore --source usrp:BADC10E --freq 869.618e6 --rate 1M --seconds 12 --audio none --set receivers=both
```

The advert goes out whole (1,098,753 samples, attempts 1, sent yes, −10 dB) and the
session's own decoder receives it (frames 1, errors 0, SNR 19.1 dB, offset 0 Hz).
Two points to keep in mind:

- Use `receivers=both`. With the default `receivers=one` the board is half duplex
  (`1 RX + 2 TX`): `arm` pauses the receive stream, which stops the session's
  graph from producing the rest of the burst, and the burst ends as starved
  (`the stack wrote the burst too slowly: the radio ran out of samples 0.016 s
  into the burst, which was ended`). `2 RX + 2 TX` runs full duplex.
- The radio's `tx_power` starts at its lowest value (−89.75 dB, muted) until set;
  use `set radio tx_power=-10` or `--set tx_power=-10` for output.

`set images=<folder>` (or `$UHD_IMAGES_DIR`) when the default lookup does not find an
images folder holding `usrp_b200_fw.hex` and the v16.1 golden `usrp_b210_fpga.bin`.

## Verified on the bench (BADC10E, 2026-12-23, v16.1 golden bitstream)

- Open and facts: `PASS enumerate: product B210 revision 4 serial BADC10E,
  firmware 8.0, FPGA 16.1, USB SuperSpeed (5 Gbit/s), LO locked Some(true)`.
- One-channel receive at 5.76 MS/s: 11,518,434 samples in 2 s (100.0 % of the
  asked rate), 0 device overflows, 0 lost packets, 0 queue drops, 0 radio-lost.
- Two-channel receive: `receivers=both` 1,899,990 samples on each channel in 1 s
  at 2 MS/s (A −41.4 dBFS, B −38.6 dBFS), alignment [A: 86 samples, delay 0;
  B: 86 samples, delay 0], 0 queue drops; `receivers=interleaved` 3,799,980
  samples (95.0 % of 2 × 2 MS/s), 0 drops.
- Rates 5.76 MS/s and 62.5 kS/s: device reports the asked rate exactly, 100.0 %
  of the samples in 1 s, LO locked at both.
- Live retune 940 MHz → 915 MHz, gain 20 → 70 dB (+30.9 dB at the antenna),
  rate change 2 → 5.76 MS/s with a stream restart: all read back as set.
- Timed transmit: 20,000 samples at 1.0 MS/s, power −30 dB, lead 100 ms, five
  buffers, drained in 121 ms with 0 underruns, burst acknowledged, problem None.
- The 100 MHz attenuator loopback test was not run (no loopback attenuator
  cabled).

## Bitstream finding (resolved)

With the 16.2 build (sha256 `01eaeb6e…`, 4803032 bytes) in the images folder,
the data-OUT path loses every other GPIF read transaction: short-packet bursts
alternate `TX_EVENT_BURST_ACK` / silence / `SEQ_ERROR` (expected `N-1` for sent
`N`), ~490 `SEQ_ERROR` events occur per second in a 2 MS/s continuous stream,
and two-channel receive fails in the sample-alignment calibration with
`no clear match on radio 1 (margin 1.0)` because the calibration burst loses
alternate packets. Host bulk-OUT transfers are complete and correct (all 4112
bytes, status 0); FX3 manual-DMA counters show every buffer produced and
consumed; full 16 KiB buffers show the loss per buffer (four 4096-byte packets
pass, the next buffer is dropped), so the fault is in the FPGA's GPIF read path
of that build. The original bkerler bitstream (FPGA 16.0) and the fork's
committed v16.1 golden bitstream (FPGA 16.1) both pass all the bench tests
above. The UHD baseline programs are in the worktree's gitignored `tmp/`
(`uhd_tx_burst.cpp`, `uhd_tx2.cpp`); `tmp/fx3_diag.c` reads the FX3 log and
counters.

## Risks to verify on the board

- The 100 MHz TX/RX loopback through an attenuator (`tx_burst_loopback_at_100_mhz`):
  the timed burst is acknowledged and the transmitter opens both TX channels with
  B zero-filled, but the RF output has not been checked through a receiver.
- macOS transfer sizes through `sdrkit-driver-usb` (nusb): short transfers and
  the FS/HS/SS packet-size corner cases.
