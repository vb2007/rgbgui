# RGB GUI

A Linux desktop app that controls the lighting and settings of the devices in this PC: keyboard, mouse, headset and RAM, with the motherboard and GPU in progress.

It talks to each device itself, through its own Rust driver over `hidraw` and `i2c-dev`. It doesn't use OpenRGB or any vendor software at runtime. Protocol facts come from the devices themselves, from public projects, and for the keyboard from a static analysis of the vendor's Windows app, which was never run. All of these were read for facts only, never copied.

![The keyboard page in demo mode, with the colour picker open](docs/screenshots/keyboard-and-picker.png)

## What it can do

The app reads each device's settings back where the device allows it. A value the device can't report shows as "—" until you set it; the app never invents one.

| Device | Controls |
|---|---|
| **AJAZZ AK820 MAX** keyboard (magnetic switches; USB `3151:4015`, wired) | Lighting: 19 effects, brightness, speed, colour (7 presets, custom or rainbow) and direction · per-key colour picture, saved to the keyboard with "Apply" · backlight on/off · Windows-key lock · switches: preset (comfort, sensitive, gaming, custom) and per-key actuation point, release point and rapid trigger; so far only the Comfort preset and the actuation point are verified on the board ([#45](https://github.com/vb2007/rgbgui/issues/45)) · options and per-key switch values apply to key layer 1 only · read-only: firmware, debounce, sleep timers, report rate, automatic OS detection, active key layer |
| **Logitech G502 LIGHTSPEED** mouse (`046d:c08d`, on its cable) | Edits the active onboard profile, kept until "Save to mouse": 5 DPI levels, the default and sniper level, report rate, lighting for the DPI lights and logo (effect, colour, period, brightness) and the 11 button bindings · the current DPI level, which applies at once · switch, discard or reset profiles · battery, firmware |
| **Logitech G733** headset (`046d:0afe`, through its receiver) | Lighting for both zones (effect, colour, period, brightness) · sidetone · auto power-off · battery · equalizer (read-only) · firmware |
| **Kingston HyperX Fury / FURY Beast DDR4 RGB** (SMBus address `0x27`) | Effects (static, blink, heartbeat, comet, bounce, cycle, rainbow, off) with colour, brightness and timings · per-LED colour for each stick · reset to factory |

In progress: the Gigabyte Z790 AORUS ELITE DDR4 motherboard's RGB Fusion 2 ([#6](https://github.com/vb2007/rgbgui/issues/6)), the Gigabyte GeForce RTX 4060 Ti Gaming OC 16G ([#7](https://github.com/vb2007/rgbgui/issues/7)) and the Steam Controller puck ([#12](https://github.com/vb2007/rgbgui/issues/12)). The Xbox 360 wireless receiver ([#13](https://github.com/vb2007/rgbgui/issues/13)) was evaluated and set aside.

Planned per device: keymap and macro editing ([#41](https://github.com/vb2007/rgbgui/issues/41), [#24](https://github.com/vb2007/rgbgui/issues/24)), the AK820 MAX's screen ([#42](https://github.com/vb2007/rgbgui/issues/42)) and its remaining settings ([#45](https://github.com/vb2007/rgbgui/issues/45)), the G733 equalizer write ([#37](https://github.com/vb2007/rgbgui/issues/37)) and reconnect handling ([#39](https://github.com/vb2007/rgbgui/issues/39), [#47](https://github.com/vb2007/rgbgui/issues/47)), and the RAM's power-off check ([#43](https://github.com/vb2007/rgbgui/issues/43)) and remaining protocol experiments ([#44](https://github.com/vb2007/rgbgui/issues/44)).

## Build and run

You need Linux, a current stable [Rust](https://www.rust-lang.org/learn/get-started) toolchain and the fontconfig development files (`libfontconfig-dev` on Debian and Ubuntu, `fontconfig` on Arch).

```sh
cd source
cargo run --release
```

### Demo mode

`RGBGUI_MOCK=1` shows a set of simulated devices instead of the real ones, covering every kind of control. It needs no hardware and no permissions.

```sh
cd source
RGBGUI_MOCK=1 cargo run
```

### Device permissions

By default only root can open the device nodes. The rules in [`udev/`](udev/) give the logged-in user access to the devices the app drives. For the keyboard and the mouse, that's only their configuration interface, so the interfaces that carry keystrokes and pointer movement stay root-only. The I2C rule is broader: it opens the whole chipset SMBus, including the RAM sticks' SPD EEPROMs, to any program you run. The `048d:5702` (motherboard) and NVIDIA I2C lines are for the drivers still in progress. `i2c-dev` is loaded at boot so that the RAM and GPU buses get device nodes.

```sh
sudo install -m 644 udev/70-rgbgui.rules /etc/udev/rules.d/
sudo install -m 644 udev/rgbgui-i2c.conf /etc/modules-load.d/
sudo modprobe i2c-dev
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev
```

Then reboot. Replugging refreshes only the USB devices, and permissions set by other tools' rules stay until a node is recreated. To check, run `getfacl /dev/hidrawN /dev/i2c-N`: your user should be listed. A device the app can't open shows "No permission" with the reason.

![A device without permission](docs/screenshots/permission.png)

### Files the app writes

- `$XDG_CONFIG_HOME/rgbgui/calibration.conf`, coming with the motherboard driver ([#6](https://github.com/vb2007/rgbgui/issues/6)): settings the hardware can't detect or store, such as the LED count on an ARGB header.
- `$XDG_DATA_HOME/rgbgui/backup/` (default `~/.local/share/rgbgui/backup/`): before the first flash write of a session, the G502 driver saves all the mouse's profile sectors here.

## How it works

- Each driver describes its device as a list of typed controls: choices, sliders, colours, toggles, LED strips, per-key colours and values, button maps and actions. One generic page renders them all, so a new device needs no UI code.
- Device I/O runs on a worker thread, so a slow or unplugged device never blocks the window.
- **Guards:**
  - The keyboard and RAM drivers send only the commands on their own allowlists and refuse everything else before it reaches the device. The Logitech drivers send a fixed set of HID++ calls.
  - The keyboard keeps 2 s of silence after each write and uploads at most one per-key picture per 10 s, only when you press "Apply".
  - Mouse profile edits stay staged until "Save to mouse", and the profile sectors are backed up before the first flash write. Switching to a disabled profile enables it in flash at once (one write, backed up first).

## Screenshots

All screenshots are of demo mode.

| | |
|---|---|
| ![Mouse page](docs/screenshots/mouse.png) | ![Per-key values](docs/screenshots/per-key-values.png) |
| Mouse: DPI, report rate, lighting and button bindings | Per-key switch settings: select keys, then apply a value |
| ![ARGB strip](docs/screenshots/strip.png) | ![Unknown values](docs/screenshots/unknown-values.png) |
| An ARGB header: LED count and per-LED colours | Values the device can't report show as "—" |
| ![About dialog](docs/screenshots/about.png) | |
| The About dialog, with the Slint attribution | |

## Development

The crate lives in `source/`. CI runs these three checks on every pull request:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests that need real hardware are `#[ignore]`d. A read-only hardware test runs with `--ignored`. **A test that writes to a device also needs `RGBGUI_LIVE_WRITE` set to that test's full path, as `cargo test` prints it**, so a plain `cargo test -- --ignored` can never write anything. For example:

```sh
RGBGUI_LIVE_WRITE=devices::g733::live::sidetone_and_auto_off_round_trip \
  cargo test devices::g733::live::sidetone_and_auto_off_round_trip -- --ignored --exact --nocapture
```

Each driver's research, protocol notes and live test results are in its device issue. The development workflow (issues, branches, pull requests) is in [AGENTS.md](AGENTS.md).

## License

RGB GUI's own code is under the MIT licence ([LICENSE](LICENSE)).

Its interface uses [Slint](https://slint.dev), which is licensed separately: under GPLv3, the Slint Royalty-free Desktop, Mobile and Web Applications License 2.0, or a commercial licence. Anyone who distributes compiled binaries must meet the terms of the Slint licence they choose. For the royalty-free licence, that means showing the `AboutSlint` widget in an About screen, or the Slint badge on the download page. Whatever Slint licence they choose, distributors must also ship the dependencies' licence notices.

Published builds use Slint under its Royalty-free License 2.0. The required attribution, the `AboutSlint` badge, is in the app's About dialog: the "About RGB GUI" button at the foot of the device list. No binaries are published yet.
