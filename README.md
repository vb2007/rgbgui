# RGB GUI

A Linux desktop app that controls the lighting and settings of the devices in this PC: keyboard, mouse, headset, RAM, the motherboard's RGB Fusion 2 lighting, the graphics card's logo lighting and the Steam Controller. It also shows temperatures and fan speeds, and can run an NVIDIA graphics card's fans on a curve.

It talks to each device directly, through its own drivers. It needs no OpenRGB or vendor software; only an NVIDIA card's temperature and fans go through NVIDIA's own driver ([How it works](#how-it-works)).

![The keyboard page in demo mode, with the colour picker open](docs/screenshots/keyboard-and-picker.png)

## What it can do

The app reads each device's settings back where the device allows it. A value the device can't report shows as "—" until you set it; the app never invents one.

| Device | Controls |
|---|---|
| **AJAZZ AK820 MAX** keyboard (magnetic switches; USB `3151:4015`, wired) | Lighting: 19 effects, brightness, speed, colour (7 presets, custom or rainbow) and direction · per-key colour picture, saved to the keyboard with "Apply key colours", and the choice of stored picture 1, 2 or 3 · screen: a still picture from a PNG, JPEG or GIF file, uploaded to stored picture 1–5 (it overwrites that picture, and pictures can't be read back), an animation from a GIF (up to 25 frames, about 12 s each to upload; not yet tried on the board), and the clock synced to this PC ([#184](https://github.com/vb2007/rgbgui/issues/184), [#319](https://github.com/vb2007/rgbgui/issues/319), [#131](https://github.com/vb2007/rgbgui/issues/131)) · backlight on/off · Windows-key lock · switches: preset (comfort, sensitive, gaming, custom) and, in the Custom preset, per-key actuation point, release point and rapid trigger; all four presets and the actuation point are verified on the board, and the keyboard takes the rapid-trigger setting, but a first try by feel was inconclusive ([#45](https://github.com/vb2007/rgbgui/issues/45)) · key modes, in the Custom preset on key layer 1: toggle (hold or connect the dots), mod-tap (hold and tap actions, hold time) and DKS (start point and a 4×4 trigger grid); all three tried on the board ([#137](https://github.com/vb2007/rgbgui/issues/137)) · active key layer (1 or 2) · debounce · light-sleep times (Bluetooth, 2.4 GHz) · switch settings apply to key layer 1 only (backlight and Windows-key lock are one setting for both key layers) · key maps for layers 1 and 2, the Fn layer and the extra actions that mod-tap and DKS use: a key can be a key or a combination of up to 3 keys, a mouse button, Fn, power or sleep, a macro (repeat, toggle or while held) and more · 50 macros of key presses, mouse buttons, delays and mouse moves, up to 248 bytes each, with a repeat count · read-only: firmware, deep-sleep times, report rate, automatic OS detection |
| **Logitech G502 LIGHTSPEED** mouse (`046d:c08d`, on its cable) | Edits the active onboard profile, kept until "Save to mouse": 5 DPI levels, the default and sniper level, report rate, lighting for the DPI lights and logo (effect, colour, period, brightness), the 11 button bindings and, where the mouse reports a G-Shift bank, the "G-Shift buttons": what each button does while a button set to G-Shift is held · button actions include mouse buttons, DPI and profile functions, G-Shift, media, browser and system keys (such as browser back, calculator and lock screen) and shortcuts (such as copy, Alt+Tab and new tab), a key with modifiers, or one of the macros 1–10 · the macros, each written to the mouse as soon as it's applied, with the step kinds tried on the mouse: keys, media keys, delays, vertical scrolling and pointer moves · the current DPI level, which applies at once · switch profiles, discard changes or load the factory settings · battery, firmware |
| **Logitech G733** headset (`046d:0afe`, through its receiver) | Lighting for both zones (effect, colour, period, brightness), restored as soon as the headset reports it is back on, if you turn on "Restore on reconnect" (a Colour cycle with its own speed or brightness after a power cycle so quick that the app never lost contact: only once the headset is confirmed to read the cycle back, and only the first such power cycle each time the app runs, [#213](https://github.com/vb2007/rgbgui/issues/213)) · sidetone · auto power-off · battery · equalizer (read-only) · firmware |
| **Kingston HyperX Fury / FURY Beast DDR4 RGB** (SMBus address `0x27`) | Effects (static, blink, heartbeat, comet, comet in random colours, bounce, cycle, rainbow, off) with colour, brightness and timings · per-LED colour and per-LED blink for each stick · reset to factory · each change is sent twice, because one stick sometimes misses part of a write ([#64](https://github.com/vb2007/rgbgui/issues/64)). The sticks don't keep their lighting: after a full power-off they start in the factory rainbow ([#43](https://github.com/vb2007/rgbgui/issues/43)) |
| **Gigabyte Z790 AORUS ELITE DDR4** motherboard, RGB Fusion 2 (USB `048d:5702`) | For each zone (LED_C1, LED_C2, D_LED1, D_LED2 and the chipset accent): mode (off, static, pulse, flash, double flash, colour cycle, random, or per LED on the ARGB headers), colour, brightness, speed and the effect's own options · ARGB headers: LED count and colour order, with a calibration ruler and a colour-order test, kept in `calibration.conf` · white balance per zone (None, Light, Medium, Strong; colours the board picks itself in cycle, random and palette effects aren't corrected) · reset lighting · firmware. After a full power-off the D_LED2 header came back white, not in its last colour; whether the chipset accent keeps its lighting is still open ([#74](https://github.com/vb2007/rgbgui/issues/74)) |
| **Gigabyte GeForce RTX 4060 Ti Gaming OC 16G** graphics card, RGB Fusion logo (I2C `0x71` on the NVIDIA adapter; PCI `10de:2805`, subsystem `1458:4112`) | Effect (static, pulse, flash, double flash, cycle, off), colour, brightness and speed, all verified on the card · colours are scaled the way Gigabyte's own app does it, with a raw-colour switch · "Save to card", which keeps the lighting through a full power-off (changes you don't save are lost) · controller firmware. The card can't report its lighting, so each value shows "—" until you set it ([#7](https://github.com/vb2007/rgbgui/issues/7)) |
| **Valve Steam Controller** through its wireless puck (`28de:1304`) | Steam-button LED brightness · auto power-off after idle (in seconds) · the trackpads' haptic ticks on/off · a test buzz on the right trackpad · turn the controller off (after a confirmation) · battery and connection · whether Steam is running. Nothing is sent while Steam runs. To change the LED, the auto power-off or the haptic ticks, turn on "Hold the controller": they last while it's on, and meanwhile the controller isn't a gamepad outside Steam, only a desktop mouse. To keep them without holding, the page's "Advanced" section has commands that turn off the controller's mouse mode (`lizard_mode`). You run those yourself; the app never asks for root |
| **Fans and temperatures** (the kernel's sensors, and NVIDIA's driver for its graphics cards) | Temperatures (CPU, motherboard, NVMe, network adapter), fan speeds and PWM channels with their mode, wherever the kernel has a driver for them · an NVIDIA GPU's temperature and fan speeds · a curve for each NVIDIA GPU fan (Automatic, Quiet, Balanced, Performance or Full speed), through the optional [fan helper](#fan-helper). Every fan stays on Automatic until you pick a curve. **Only NVIDIA GPU fans can be controlled:** CPU and case fans on the motherboard's headers are read-only. Setting a speed and handing the fan back are verified on GPU fan 1 of the RTX 4060 Ti ([#195](https://github.com/vb2007/rgbgui/issues/195)); its GPU fan 2 and a running curve are still untried. A blocked GPU fan may go unnoticed: NVIDIA documents the speed it reports as the intended one, not a measurement |

Still open: controlling the fans on the motherboard's headers ([#75](https://github.com/vb2007/rgbgui/issues/75)). The Xbox 360 wireless receiver ([#13](https://github.com/vb2007/rgbgui/issues/13)) was evaluated and set aside, and so was the G733 equalizer write ([#37](https://github.com/vb2007/rgbgui/issues/37)): the headset refuses every known write format, so its equalizer runs [on this PC](#headset-equalizer) instead.

Planned per device: the G502's remaining macro steps (mouse buttons and sideways scrolling; [#24](https://github.com/vb2007/rgbgui/issues/24)), the AK820 MAX's screen GIFs ([#42](https://github.com/vb2007/rgbgui/issues/42)) and its remaining settings ([#45](https://github.com/vb2007/rgbgui/issues/45)), the RAM's remaining protocol experiments ([#71](https://github.com/vb2007/rgbgui/issues/71)), and restoring the RAM's and motherboard's lighting after a cold boot ([#287](https://github.com/vb2007/rgbgui/issues/287)).

## Install from a release

Each [release](https://github.com/vb2007/rgbgui/releases) has a prebuilt package for x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36, Arch and later). It needs fontconfig and the usual desktop libraries (Wayland or X11, xkbcommon, OpenGL), which any desktop already has. The latest release is [v1.2.0](https://github.com/vb2007/rgbgui/releases/tag/v1.2.0). To download, check and install it, run:

```sh
v=1.2.0
curl -LO "https://github.com/vb2007/rgbgui/releases/download/v$v/rgbgui-$v-x86_64-linux.tar.gz"
curl -LO "https://github.com/vb2007/rgbgui/releases/download/v$v/SHA256SUMS"
sha256sum -c SHA256SUMS
tar xzf "rgbgui-$v-x86_64-linux.tar.gz"
cd "rgbgui-$v-x86_64-linux"
sudo ./install.sh
```

The installer puts the app in `/usr/local/bin`, its menu entry and icon in `/usr/local/share`, and the [device rules](#device-permissions) in `/usr/local/lib/udev/rules.d` and `/usr/local/lib/modules-load.d`, leaving `/etc` to you. Then it loads `i2c-dev` and reloads the udev rules. After that, reboot, or log out and back in, so your user can open the devices. A reboot is surest: permissions set by other tools' rules, such as OpenRGB's, stay until the device node is recreated. `--prefix /usr` installs under `/usr` instead; any other prefix works for the app, but udev, modules-load.d and systemd read only `/usr` and `/usr/local`. Running it again upgrades in place.

From v1.3.0 on, it also installs the [fan helper](#fan-helper), turned off.

Run in a terminal, the installer also asks whether to restore your saved device settings at login. Yes puts `rgbgui-apply.desktop`, which runs `rgbgui --apply`, in `~/.config/autostart` of the user who ran `sudo` (or in `$XDG_CONFIG_HOME/autostart`, if you pass that variable through `sudo`). The file is written as that user. GNOME, KDE and Xfce run it, and so does Hyprland when started with uwsm; otherwise add it to Hyprland's config yourself ([Restoring settings at login](#restoring-settings-at-login)). `--autostart` or `--no-autostart` answers without asking. Without a terminal or either option, it's off on a first install, and a reinstall keeps your choice, including an entry you turned off in your desktop's settings.

RGB GUI runs once per user, so two copies never drive the same devices at the same time. Starting it again, from the app menu or a terminal, brings the running window forward instead of opening a second one. On Wayland the compositor decides whether that focuses the window or only marks it as wanting attention; on Hyprland, `misc:focus_on_activate` makes it focus. Demo mode (`RGBGUI_MOCK=1`) doesn't take part.

To remove it, run `sudo ./uninstall.sh` from the same folder, with the same `--prefix` if you gave one. It stops the fan helper first, which hands its fans back, and removes the login autostart. It keeps your settings in `~/.config/rgbgui` unless you add `--purge`, which also deletes the fan helper's curves in `/etc/rgbgui` and the `rgbgui` group.

### Fan helper

The app itself never controls a fan. A small service that runs as root, `rgbgui-fand`, does it, so your curves keep running when the app is closed. To use it:

1. Turn it on, now and at every boot:

   ```sh
   sudo systemctl enable --now rgbgui-fand.socket rgbgui-fand.service
   ```

2. Log out and back in. The installer added your user to the `rgbgui` group, which may use the helper, and that counts from your next login.
3. In the app, open "Fans and temperatures" and pick a curve under "GPU fan 1" (each fan has its own heading).

Good to know:

- It leaves every fan alone until you pick a curve. A curve never goes below a minimum speed, and if something gets too hot, the fan runs at full speed.
- Your curves are saved and run from boot, without the app. After a boot, each of those fans runs at full speed for about 5 s, as the helper checks that it obeys.
- When the helper stops, it hands every fan back to its firmware. After an NVIDIA driver update, reboot before the helper starts again: until then it can't hand the GPU's fans back.
- It reads the GPU's temperature every second, which can keep a laptop's NVIDIA GPU from going to sleep.
- With only `rgbgui-fand.socket` enabled, it starts when you first open the app, not at boot, and then runs until you shut down.

## Scenes

The **Scenes** page, at the top of the device list, shows one lighting look on every device at once: off, one colour, a rainbow or two colours. Each device shows it the closest way it can, and the page lists what each one did. On the G502 a scene is an unsaved change: "Save to mouse" keeps it, and "Discard changes" or a replug undoes it. The Steam Controller doesn't take part: its light has only a brightness, no colour. Up to 20 scenes can be saved under a name; saved scenes also show in the tray menu (the first 10) and work from the command line.

## Scenes from the command line

`rgbgui --scene <scene>` shows a lighting scene on every device through the running app, then exits. The scene is `off`, `white`, `rainbow`, `static:RRGGBB` (a hex colour, such as `static:ff0000`), `two:RRGGBB,RRGGBB` (two colours) or the name of a scene saved on the Scenes page (lower-case letters, digits and dashes, such as `evening`). It exits 0 once the app has queued the scene, 1 if the app isn't running, didn't take it or has no saved scene of that name, and 2 for something that is neither a scene nor a name. After an upgrade, restart the app before using saved names: an older one refuses them. It never starts the app or drives a device itself. Bind it to keys in Hyprland, for example in `~/.config/hypr/hyprland.lua` (Hyprland 0.55 and later):

```lua
hl.bind("SUPER + F9", hl.dsp.exec_cmd("rgbgui --scene off"))
hl.bind("SUPER + F10", hl.dsp.exec_cmd("rgbgui --scene static:ff0000"))
hl.bind("SUPER + F11", hl.dsp.exec_cmd("rgbgui --scene rainbow"))
```

Before 0.55, `hyprland.conf` takes the same binds as `bind = SUPER, F9, exec, rgbgui --scene off`.

## Restoring settings at login

`rgbgui --apply` writes back the saved settings of each device whose "Restore on reconnect" switch is on, then exits. If the app runs, it asks the app to do it. Otherwise it does it itself, with no window. It exits 0 once that's done or queued, 1 if the running app didn't take it, and 2 for any other arguments. Run it at login to get your settings back after a cold boot without opening the window. For example, add `exec-once = rgbgui --apply` to `hyprland.conf`. On a desktop that runs XDG autostart, `sudo ./install.sh --autostart` sets it up for you ([Install from a release](#install-from-a-release)). The running app also writes them back after a suspend. It learns of the wake-up from logind, or, without logind, from the clocks within 30 s. A device that is off when asked is left alone, and while the app runs, its settings come back when it comes back on.

Hyprland 0.55 and later uses `hyprland.lua` instead of `hyprland.conf`. There, add:

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("rgbgui --apply")
end)
```

## Tray and notifications

On a desktop with a tray (a StatusNotifierItem host, such as KDE's or waybar's), RGB GUI shows an icon. Its tooltip counts the devices and those that need attention, and says what the last scene did. Its menu has three quick scenes (Rainbow, All white and All off), the first 10 saved scenes, Show window, "Keep running when the window closes: on" (or off) and Quit. A click on the icon also shows the window. Closing the window leaves the app running in the tray; choose that menu item to switch it off, and closing the window then quits. The choice is kept in `settings.conf` for the next launch. With no tray, the app runs as usual.

When closing quits the app while device writes are still queued, the window stays open with "Finishing device writes…" until they're sent; "Close anyway" drops them.

When a wireless device's battery stays below 15 % for a minute, RGB GUI shows a desktop notification. It shows it once, and again only after the device charges or climbs back to 25 %; when a device that warned starts charging, it says so once. That covers the G733 and the Steam Controller. The G502 is supported only on its cable, where it reports external power ([#136](https://github.com/vb2007/rgbgui/issues/136)).

## Headset equalizer

The entry "G733 sound (on this PC)" appears while the G733's receiver is plugged in. It has an equalizer (off by default) with four presets, Flat, Warm, Bright and Voice, and a bass boost of 0 to 6 dB. It needs PipeWire and WirePlumber 0.5 or newer; otherwise the page says what's missing.

While it's on, RGB GUI runs PipeWire's own filter as a child process, and WirePlumber puts it in front of the headset's output only. The default output and your volume settings stay as they are. The sound gets up to 10 dB quieter, so that nothing distorts. If you turned the volume up, turn it down before you switch the equalizer off. It works while RGB GUI runs, also in the tray. When RGB GUI ends, even by a crash, the headset plays as usual again. A filter that ends, freezes or hangs is replaced, and after three failures within 10 minutes it stays off and the page says why.

![The headset equalizer's page in demo mode](docs/screenshots/headset-equalizer.png)

## Accessibility

The window follows the desktop's light or dark scheme and its font size. It works from the keyboard: Tab goes through the device list, the About button and then the page from top to bottom, a focus ring shows where you are, and popups close with Escape. Controls have names for screen readers, and a readout's name says what it shows, such as "Battery: 85 %". Known gaps: Linux screen readers get colours, key actions and choices in each control's description rather than as its value, since AccessKit doesn't pass text values yet ([#151](https://github.com/vb2007/rgbgui/issues/151)); and the device list keeps its width at large fonts, though names wrap rather than being cut ([#147](https://github.com/vb2007/rgbgui/issues/147)).

## Build from source

You need Linux, a current stable [Rust](https://www.rust-lang.org/learn/get-started) toolchain and the fontconfig development files (`libfontconfig-dev` on Debian and Ubuntu, `fontconfig` on Arch).

```sh
cd source
cargo run --release
```

### Demo mode

`RGBGUI_MOCK=1` shows a set of simulated devices instead of the real ones, covering every kind of control. It needs no hardware and no permissions, and it keeps whatever it saves in a temporary directory, never in your `~/.config/rgbgui`.

```sh
cd source
RGBGUI_MOCK=1 cargo run
```

### Device permissions

By default only root can open the device nodes. The release installer sets this up; for a build from source, do it by hand. The rules in [`udev/`](udev/) give the logged-in user access to the devices the app drives. For the keyboard and the mouse, that's only their configuration interface, so the interfaces that carry keystrokes and pointer movement stay root-only. The I2C rule is broader: it opens the whole chipset SMBus, including the RAM sticks' SPD EEPROMs, to any program you run. The NVIDIA I2C line is for the graphics card's logo lighting. The Steam Controller has no line here: Steam's own rules (the `steam-devices` package on most distributions) already open it to the logged-in user. `i2c-dev` is loaded at boot so that the RAM and GPU buses get device nodes.

```sh
sudo install -m 644 udev/70-rgbgui.rules /etc/udev/rules.d/
sudo install -m 644 udev/rgbgui-i2c.conf /etc/modules-load.d/
sudo modprobe i2c-dev
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev
```

Then reboot, or log out and back in. A reboot is surest: permissions set by other tools' rules stay until the device node is recreated, and replugging does that only for USB devices. To check, run `getfacl /dev/hidrawN /dev/i2c-N`: your user should be listed. A device the app can't open shows "No permission" with the reason. If you later install a release, delete the two files from `/etc` first, because files there override the installer's copies.

![A device without permission](docs/screenshots/permission.png)

### Files the app writes

- `$XDG_CONFIG_HOME/rgbgui/calibration.conf` (default `~/.config/rgbgui/calibration.conf`): settings the hardware can't detect or store, such as the LED count and colour order of a motherboard ARGB header, and each motherboard zone's white balance.
- `$XDG_CONFIG_HOME/rgbgui/settings.conf`: for each device whose "Restore on reconnect" switch is on, the settings it forgets when it powers off (so far the G733's lighting), as you last set them in the app. They're written back when the device comes back on, after a suspend and by `rgbgui --apply`, never on a timer. While the app runs, a write-back that didn't take is tried once more 3 s later. `rgbgui --apply` with no app running tries once. Its `[app]` section keeps app settings, so far `keep_running=off` once you switch off the tray's "Keep running when the window closes". Each save first copies the old file to `settings.conf.bak`.
- `$XDG_CONFIG_HOME/rgbgui/sound.conf`: the [headset equalizer](#headset-equalizer)'s switch, preset and bass boost. Each save first copies the old file to `sound.conf.bak`. While the equalizer is on, its filter's configuration and log are in `$XDG_RUNTIME_DIR/rgbgui/`.
- `$XDG_CONFIG_HOME/rgbgui/scenes.conf`: the scenes saved on the Scenes page, one `name=scene` line each under a `[scenes]` header (such as `[scenes]` then `evening=static:ff8000`). Each save first copies the old file to `scenes.conf.bak`. A line that isn't valid is skipped with a warning; a line without `=` makes the whole file unreadable, and saved scenes then start empty.
- `$XDG_CONFIG_HOME/rgbgui/key-modes.conf`: the AK820 MAX keys this app put in a toggle, mod-tap or DKS mode, which the keyboard can't report back. Each save first copies the old file to `key-modes.conf.bak`. If it can't be read, the app refuses toggle, mod-tap and DKS, Fn remaps, and key-mode or switch changes on keys whose mode it can't tell or that it put in those modes; fix it or restore `key-modes.conf.bak` (removing it forgets which keys are in those modes). A fixed file counts without a restart.
- `$XDG_DATA_HOME/rgbgui/backup/` (default `~/.local/share/rgbgui/backup/`): before the first flash write of a session, the G502 driver saves all the mouse's profile sectors here, and the AK820 MAX driver saves each key layer and macro before its first change on each connection.

## How it works

- The drivers reach the devices through the kernel's `hidraw` and `i2c-dev` interfaces, and read sensors from its hwmon files.
- An NVIDIA GPU's temperature and fans are read through NVML (`libnvidia-ml.so.1`), the library that ships with NVIDIA's driver; on Arch it's in `nvidia-utils`, which every NVIDIA driver package pulls in. Without it the app still runs and says what to install. On a laptop, a sleeping GPU isn't woken for readings: the page says "GPU asleep". Once it's awake, the readings every 30 s, which go on while the window is hidden in the tray, can keep it from going back to sleep.
- Protocol facts come from the devices themselves, from public projects, and for the keyboard from a static analysis of the vendor's Windows app, which was never run. All of these were read for facts only, never copied.
- Each driver describes its device as a list of typed controls: choices, sliders, colours, toggles, readouts, LED strips, per-key colours, values and grids, button and key maps, macros, screen pictures and actions. One generic page renders them all, so a new device needs no UI code.
- Device I/O runs on a worker thread, so a slow or unplugged device never blocks the window.
- **Guards:**
  - The keyboard and RAM drivers send only the commands on their own allowlists and refuse everything else before it reaches the device. The keyboard's screen pictures go through one upload path of their own, which takes only a whole still picture. The Logitech drivers send a fixed set of HID++ calls.
  - The keyboard keeps 2 s of silence after each write and uploads at most one picture per 10 s: a per-key picture only when you press "Apply key colours", a screen picture only after you confirm it, its pages 20 ms apart.
  - The Steam Controller driver sends only the LED, auto power-off and haptics settings with their read-backs, one fixed test pulse (the kernel's own mode-switch pulse) as an output report, and one fixed turn-off command. It re-checks that Steam isn't running before it opens the controller and before each write, and once more before each refresh's read-backs.
  - Mouse profile edits stay staged until "Save to mouse", and the profile sectors are backed up before the first flash write. Switching to a disabled profile enables it in flash at once (one write, backed up first).

## Screenshots

All screenshots are of demo mode.

| | |
|---|---|
| ![Mouse page](docs/screenshots/mouse.png) | ![Per-key values](docs/screenshots/per-key-values.png) |
| Mouse: DPI, report rate, lighting, button bindings and "Restore on reconnect" | Per-key switch settings: select keys, then apply a value |
| ![ARGB strip](docs/screenshots/strip.png) | ![Unknown values](docs/screenshots/unknown-values.png) |
| An ARGB header: LED count and per-LED colours | Values the device can't report show as "—" |
| ![About dialog](docs/screenshots/about.png) | ![Key map](docs/screenshots/key-map.png) |
| The About dialog, with the Slint attribution | A key map: select keys, pick an action or a key combination, apply |
| ![Macro editor](docs/screenshots/macros.png) | ![Screen picture](docs/screenshots/screen-picture.png) |
| A macro: key presses, delays and mouse steps, with the device's byte limits | A screen picture: the file as it will be sent, and what was sent this session |
| ![Dynamic keystroke](docs/screenshots/dks.png) | ![Scenes page](docs/screenshots/scenes-page.png) |
| Dynamic keystroke: pick a key, then what it does at each stage of travel | The Scenes page: one look on every device, what each device did, and saved scenes |

## Development

The crate lives in `source/`. CI runs these three checks on every pull request:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

A second check, `linked-issue`, passes only if the pull request closes an open issue: put `Closes #12` in its description, with your issue's number.

Tests that need real hardware are `#[ignore]`d. A read-only hardware test runs with `--ignored`. **A test that writes to a device also needs `RGBGUI_LIVE_WRITE` set to that test's full path, as `cargo test` prints it**, so a plain `cargo test -- --ignored` can never write anything. While it runs, it holds `rgbgui-live.lock` in `$XDG_RUNTIME_DIR`, and the app restores no settings meanwhile. For example:

```sh
RGBGUI_LIVE_WRITE=devices::g733::live::sidetone_and_auto_off_round_trip \
  cargo test devices::g733::live::sidetone_and_auto_off_round_trip -- --ignored --exact --nocapture
```

`source/tests/sound-sandbox.sh` tests the headset equalizer with real PipeWire and WirePlumber processes and fake outputs, in a `bwrap` sandbox that can't reach your own sound session. It takes about a minute. CI doesn't run it.

### Releases

A release is started by hand: run the "Release" workflow from the Actions tab, on `main`. It releases the version in `source/Cargo.toml`, so first bump it in a normal pull request, together with `Cargo.lock` (`cargo update -p rgbgui`); the build uses `--locked`. The workflow refuses any other branch and a version whose tag already exists. It runs the CI checks, builds the package in an Ubuntu 22.04 container for the glibc floor, then tags `v<version>` on that commit and publishes a GitHub release. The release notes are the install steps plus the changes GitHub lists, grouped by label. With "dry run" ticked, it only uploads the package as a workflow artifact.

`packaging/build-release.sh` builds the package, and the workflow runs the same script. To check a package locally in Docker, with no devices passed in:

```sh
docker build -t rgbgui-release-builder packaging/check
git archive --prefix=w/ HEAD | docker run --rm -i rgbgui-release-builder \
  sh -c 'tar xf - -C / >&2 && cd /w && packaging/build-release.sh >&2 && tar cf - dist' | tar xf -
docker run --rm -e PREP='apt-get update && apt-get install -y libfontconfig1 desktop-file-utils systemd' \
  -v "$PWD/dist:/pkg:ro" -v "$PWD/packaging/check/install-test.sh:/t.sh:ro" ubuntu:22.04 sh /t.sh
```

The last command installs, reinstalls, uninstalls and purges inside a throwaway container, and lists the files each step adds or leaves behind. For Arch, whose base image lacks `cmp` and `diff`, use `-e PREP='pacman -Sy --noconfirm fontconfig desktop-file-utils diffutils'` and `archlinux:latest`.

Each driver's research, protocol notes and live test results are in its device issue. The development workflow (issues, branches, pull requests) is in [AGENTS.md](AGENTS.md).

## License

RGB GUI's own code is under the MIT licence ([LICENSE](LICENSE)).

The app icon (`packaging/rgbgui.svg`, `packaging/rgbgui-48.png` and the tray icon made from it) isn't covered by the MIT licence. It's based on Tux by Larry Ewing (lewing@isc.tamu.edu), created with The GIMP, and used under his terms: "Permission to use and/or modify this image is granted provided you acknowledge me lewing@isc.tamu.edu and The GIMP if someone asks." The About dialog and `THIRD-PARTY-LICENSES` carry the same credit.

Its interface uses [Slint](https://slint.dev), which is licensed separately: under GPLv3, the Slint Royalty-free Desktop, Mobile and Web Applications License 2.0, or a commercial licence. Anyone who distributes compiled binaries must meet the terms of the Slint licence they choose. For the royalty-free licence, that means showing the `AboutSlint` widget in an About screen, or the Slint badge on the download page. Whatever Slint licence they choose, distributors must also ship the dependencies' licence notices.

Release builds use Slint under its Royalty-free License 2.0. The required attribution, the `AboutSlint` badge, is in the app's About dialog: the "About RGB GUI" button at the foot of the device list. Each release package ships the dependencies' licence notices in `THIRD-PARTY-LICENSES`. These include Slint's licence and those of the Made with Slint logo (CC BY-ND 4.0), Microsoft's Fluent UI System Icons in the widgets (MIT), KDE's Wayland protocol files that the window system bindings are generated from (mostly LGPL-2.1-or-later, which the public source at each release tag satisfies), the Cantarell font that the Wayland window decorations embed (SIL Open Font License 1.1) and the Tux credit and terms above.
