<!-- generated: begin. The docs test writes the part down to the end line. Write your text below the end line. -->
# USRP B2xx

An Ettus USRP B2xx (B200/B210/mini, NI 2900/2901, LibreSDR B220) on a USB port of this computer. It transmits.

Driver key: `usrp`.

## Address

- `usrp:`: the first board or bootloader.
- `usrp:<serial>`
- `usrp:#<n>`: the n-th board or bootloader, from 0.
- `usrp:@<bus>-<port path>`
- `usb:usrp:<selector>`

The device has one receiver: one radio of an address is open at a time, and the sessions share it.

## Radio settings

Every radio has these. Give one as `--set key=value`. If the stack has a setting with the same key, write `radio.key=value`.

| Key | Label | Kind | Default | Range or options | Help |
|---|---|---|---|---|---|
| `centre_hz` | Centre frequency | frequency | 100 MHz | 0 Hz to 1000 GHz |  |
| `gain` | Gain | number (dB) | 30 | -100 to 200 |  |
| `agc` | Automatic gain | yes or no | true |  |  |
| `rate` | Sample rate | frequency | 0 Hz | 0 Hz to 1 GHz | The rate of the samples from the radio. On Automatic the radio takes the least rate at or above what the stack needs; a rate that is set stays, and a stack that needs more is refused. Write 0 to return to Automatic. |
| `bandwidth` | Bandwidth | frequency | 0 Hz | 0 Hz to 1 GHz | The width of the analogue filter of the radio. Without a width, the driver chooses one that fits the sample rate. |
| `rate_exact` | Exact rate | yes or no | false |  | Sends the rate as it is, even outside the rates the driver picks. |
| `bias_tee` | Bias tee | yes or no | false |  |  |

## Driver settings

Only this driver has these.

| Key | Label | Kind | Default | Range or options | Help |
|---|---|---|---|---|---|
| `gainmode` | Gain mode | choice | `manual` | `manual` (Manual), `slow_attack` (Slow attack), `fast_attack` (Fast attack), `hybrid` (Hybrid) | Manual: the gain setting sets the receive gain. Slow attack, fast attack and hybrid hand the gain to the AD9361's own automatic gain control; the gain setting then does nothing. With the standard `agc` setting off, the gain stays manual. |
| `gain2` | Channel B gain | number (dB) | -1 | 0 to 76 | The receive gain of channel B while `receivers` is not `one`; -1 follows the gain setting. |
| `gainmode2` | Channel B gain mode | choice | `follow` | `follow` (Follows channel A), `manual` (Manual), `slow_attack` (Slow attack), `fast_attack` (Fast attack), `hybrid` (Hybrid) | The gain mode of channel B while `receivers` is not `one`; `follow` uses channel A's gain mode. |
| `dc_removal` | DC removal | yes or no | true |  | Removes the steady offset of the converter, which shows as a carrier at the centre frequency. A signal exactly at the centre loses its carrier. |
| `antenna` | Antenna | choice | `rx2` | `rx2` (RX2), `tx_rx` (TX/RX) | The receive input of channel A: RX2 (the dedicated receive port) or TX/RX (the shared port). Channel B uses RX2. |
| `receivers` | Receivers | choice | `one` | `one` (One), `both` (Both, as two streams), `interleaved` (Both, interleaved in one stream) | One: receiver A only. Both: receivers A and B, each in its own ring. Interleaved: one ring with A and B sample by sample (A, B, A, B...), at twice the rate per receiver. Both and interleaved need a two-channel board (B210 or B200). |
| `images` | Images folder | text | empty |  | The folder with the FX3 firmware `usrp_b200_fw.hex` and the board's bitstream (`usrp_b200_fpga.bin`, `usrp_b210_fpga.bin`, `usrp_b200mini_fpga.bin`, `usrp_b205mini_fpga.bin` or `usrp_b206mini_fpga.bin`). Empty looks in $UHD_IMAGES_DIR, ~/.local/share/uhd/images, /usr/local/share/uhd/images, /opt/homebrew/share/uhd/images and /usr/share/uhd/images, in that order. |

The radio can add settings when it opens, such as the gain of each stage. `show radio` lists them on the console of `run`.

## Streams it produces

| Kind | Sample | Rates | Channels |
|---|---|---|---|
| Iq | Cs16 | 2 kHz to 61.44 MHz | 1 |

## Readings

| Key | Label | Kind |
|---|---|---|
| `state` | Link | choice |
| `rate_hz` | Sample rate | frequency |
| `centre_hz` | Centre | frequency |
| `samples` | Samples | whole number |
| `dropped` | Dropped | whole number |
| `buffer_pct` | Buffer | number (%) |
| `radio_lost` | Lost by the radio | whole number |
| `link_down` | Lost while away | whole number |
| `delivered_pct` | Delivered | number (%) |
| `problem` | Problem | text |
| `product` | Product | text |
| `revision` | Revision | whole number |
| `serial` | Serial number | text |
| `fpga` | FPGA version | text |
| `firmware` | Firmware version | text |
| `usb_speed` | USB speed | text |
| `lo_locked` | LO locked | yes or no |
| `rx_alignment` | RX alignment | text |
| `device_overflows` | Device overflows | whole number |
| `lost_packets` | Lost packets | whole number |
| `queue_drops` | Queue drops | whole number |

## Events

| Kind | Label | Fields |
|---|---|---|
| `radio.connected` | Radio connected | `source` (text), `text` (text), `family` (choice) |
| `radio.lost` | Radio lost | `source` (text), `text` (text), `family` (choice) |
| `radio.overflow` | Samples dropped | `source` (text), `text` (text), `family` (choice) |
| `radio.restart` | Restart needed | `source` (text), `text` (text), `family` (choice) |

## Commands of an open radio

| Key | Label | Arguments | Reply | Help |
|---|---|---|---|---|
| `reconnect` | Reconnect |  |  |  |

## Commands of the driver

They work before any radio is open. Run one with `sdrkit call kind:driver:usrp <command>`.

| Key | Label | Arguments | Reply | Help |
|---|---|---|---|---|
| `address` | Build an address | `device` (text, default empty) | `address` (text) | Returns the address of a radio of this kind, made from its parts. It connects to nothing. |

## Transmit

The radio can transmit. The range of the transmit power and the power that the transmitter starts with come from the radio when it opens: the bottom of the range for a radio that can drive an amplifier, 10 dB below full power for a low-power board.

| Key | Label | Kind | Default | Range or options | Help |
|---|---|---|---|---|---|
| `tx_frequency` | Transmit frequency | frequency | 100 MHz | 0 Hz to 1000 GHz |  |
| `tx_rate` | Transmit rate | frequency | 0 Hz | 0 Hz to 1 GHz |  |
| `tx_bandwidth` | Transmit bandwidth | frequency | 0 Hz | 0 Hz to 1 GHz |  |
| `tx_power` | Transmit power | number (dB) | -10 | -200 to 0 | The output relative to the full output of the radio: 0 dB is full power, -10 dB is a tenth of it. |
| `tx_antenna` | Transmit antenna | choice | `tx_rx` | `tx_rx` (TX/RX), `rx2` (RX2) | The shared antenna switch selection, applied through the receive port control: TX/RX (the transmit output) or RX2. Transmission itself always leaves on the TX/RX port. |
| `tx_gain_mode` | Transmit gain mode | choice | `manual` | `manual` (Manual), `slow_attack` (Slow attack) | Manual: `tx_power` sets the transmit gain. Slow attack is accepted, but the AD9361 has no transmit automatic gain control, so the transmit gain stays manual and receive gain mode is not changed. |
| `tx_gain2` | Channel B transmit gain | number (dB) | -1 | 0 to 89.75 | The transmit gain of channel B in dB (0 to 89.75, 0.25 dB steps); -1 follows channel A's transmit gain from `tx_power`. Channel B is zero-filled. |

Streams it accepts:

| Kind | Sample | Rates | Channels |
|---|---|---|---|
| Iq | Cf32 | 2 kHz to 30.72 MHz | 1 |

## Try it

```sh
sdrkit run fm --source usb:usrp:
```
<!-- generated: end -->
