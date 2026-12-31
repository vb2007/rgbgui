# RGB GUI

A Linux desktop app that controls the lighting and settings of the devices [listed below](#what-it-can-do): keyboard, mouse, headset, RAM, the motherboard's RGB Fusion 2 lighting, the graphics card's logo lighting and the Steam Controller. It also shows temperatures and fan speeds, and can run an NVIDIA graphics card's fans on a curve.

It talks to each device directly, through its own drivers. It needs no OpenRGB or vendor software, only NVIDIA's own driver for an NVIDIA card's temperature, fans and logo lighting ([How it works](#how-it-works)).

![The keyboard page in demo mode, with the colour picker open](docs/screenshots/keyboard-and-picker.png)

## What it can do

The app reads each device's settings back where the device allows it. A value the device can't report shows as "—" until you set it; the app never invents one.

| Device | What you can control |
|---|---|
| [AJAZZ AK820 MAX](#keyboard-ajazz-ak820-max) keyboard | Lighting, per-key colours, key actions, macros, switch settings, screen pictures, animations and clock |
| [Logitech G502 LIGHTSPEED](#mouse-logitech-g502-lightspeed) mouse | DPI, report rate, lighting, buttons, macros, profiles |
| [Logitech G733](#headset-logitech-g733) headset | Lighting, sidetone, auto power-off, an equalizer; shows the battery |
| [Kingston FURY DDR4 RGB](#ram-kingston-fury-ddr4-rgb) RAM | Effects and colours, down to each LED |
| [Gigabyte Z790 AORUS ELITE DDR4](#motherboard-gigabyte-z790-aorus-elite-ddr4) motherboard | Lighting of each zone and ARGB header, white balance |
| [Gigabyte GeForce RTX 4060 Ti Gaming OC 16G](#graphics-card-gigabyte-geforce-rtx-4060-ti-gaming-oc-16g) graphics card | Logo lighting, saved to the card if you want |
| [Valve Steam Controller](#steam-controller) | Button light, haptics, auto power-off, turning it off; shows the battery |
| [Fans and temperatures](#fans-and-temperatures) | Speed curves for NVIDIA GPU fans; shows temperatures and fan speeds |

Each name leads to the details: every setting, the limits and what's still planned. The Xbox 360 wireless receiver was evaluated and set aside ([#13](https://github.com/vb2007/rgbgui/issues/13)).

## Install from a release

Each [release](https://github.com/vb2007/rgbgui/releases) has a prebuilt package for x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36, Arch and later). It needs fontconfig and the usual desktop libraries (Wayland or X11, xkbcommon, OpenGL), which any desktop already has. In an X11 session it also needs libxkbcommon-x11, which Xfce and MATE desktops don't always have: install `libxkbcommon-x11-0` on Debian, Ubuntu and openSUSE, or `libxkbcommon-x11` on Fedora and Arch. The installer says so if it's missing. The latest release is [v1.2.0](https://github.com/vb2007/rgbgui/releases/tag/v1.2.0). On GitHub, this page follows the `main` branch and can describe things the latest release doesn't have yet; the README of the version you installed is in `/usr/local/share/doc/rgbgui/README.md` (with the Arch package: `/usr/share/doc/rgbgui/README.md`).

To download, check and install it, run the commands below in a new, empty folder of your own, not in a shared one such as `/tmp`. They need curl (Debian and Ubuntu: `sudo apt install curl`). If one fails, the ones after it don't run.

```sh
v=1.2.0
curl -LO "https://github.com/vb2007/rgbgui/releases/download/v$v/rgbgui-$v-x86_64-linux.tar.gz" &&
curl -LO "https://github.com/vb2007/rgbgui/releases/download/v$v/SHA256SUMS" &&
sha256sum -c SHA256SUMS &&
tar xzf "rgbgui-$v-x86_64-linux.tar.gz" &&
cd "rgbgui-$v-x86_64-linux" &&
sudo ./install.sh
```

Then reboot, or log out and back in, so your user can open the devices, and open RGB GUI from your app menu. A reboot is surest: permissions set by other tools' rules, such as OpenRGB's, stay until the device node is recreated.

The installer puts the app in `/usr/local/bin`, its menu entry and icon in `/usr/local/share`, and the [device rules](#device-permissions) in `/usr/local/lib/udev/rules.d` and `/usr/local/lib/modules-load.d`, leaving `/etc` to you. Then it loads `i2c-dev` and reloads the udev rules. `--prefix /usr` installs under `/usr` instead; any other prefix works for the app, but udev, modules-load.d and systemd read only `/usr` and `/usr/local`. Use a prefix that belongs to root or to you: in another account's folder, that account can redirect or replace what gets installed. To upgrade, quit the app and run the new release's installer, with the same `--prefix` if you gave one: it replaces the files in place, and restarts the [fan helper](#fan-helper) if it's running. After an NVIDIA driver update it leaves the old helper running instead, until you reboot.

If devices are missing or show "No permission" after a reboot on a system where `/usr/local` is a link into `/var` (Fedora Silverblue, Kinoite), on openSUSE MicroOS and Kalpa, or without systemd (Void), copy the two rule files to `/etc` as well ([Device permissions](#device-permissions)). Keep them there, and copy the new ones over them after each upgrade. The app and the fan helper weren't tried on those systems.

On openSUSE Tumbleweed and Leap, install with `sudo ./install.sh --prefix /usr`: `/usr/local` is a separate mount there by default, and at boot it comes too late for the device rules and the fan helper in it. If you already installed it without that, do the same, then run `sudo ./uninstall.sh`, which removes the copy in `/usr/local`. In that order your settings stay, and restoring them at login stays on. If you use the [fan helper](#fan-helper), turn it on again afterwards.

It also installs the [fan helper](#fan-helper), turned off.

Run in a terminal through `sudo` or `doas`, the installer also asks whether to restore your saved device settings at login, unless `rgbgui-apply.service` already does it. Yes puts `rgbgui-apply.desktop`, which runs `rgbgui --apply`, in `~/.config/autostart` of the user who ran `sudo` (or in `$XDG_CONFIG_HOME/autostart`, if you pass that variable through `sudo`). The file is written as that user. GNOME, KDE, Xfce, Cinnamon, MATE, LXQt and COSMIC run it, and so does Hyprland when started with uwsm; for other desktops there is a systemd unit ([Restoring settings at login](#restoring-settings-at-login)). `--autostart` or `--no-autostart` answers without asking. Without a terminal or either option, it's off on a first install, and a reinstall keeps your choice, including an entry you turned off in your desktop's settings. An entry you edited by hand stays as it is, unless it starts a copy in another folder or you give `--autostart`, which writes it anew.

RGB GUI runs once per user, so your own copies never drive the same devices at the same time. It doesn't notice another user's copy: quit it from the tray before you switch users, or both copies can write to the same devices. Starting it again, from the app menu or a terminal, brings the running window forward instead of opening a second one. On Wayland the compositor decides whether that focuses the window or only marks it as wanting attention. If a marked window is out of sight, on another workspace for example, RGB GUI hides and shows it once to bring it to you. It does that only while its tray icon is there. Hyprland 0.57 only marks a window that is in sight, even with `misc:focus_on_activate` on. On GNOME without a tray extension, starting it again from a terminal or a script only shows the notification "RGB GUI is ready"; a click on it brings the window forward. Demo mode (`RGBGUI_MOCK=1`) doesn't take part.

Close other programs that control the same devices, such as OpenRGB, Solaar or Piper, and take them out of your autostart: each can overwrite what the other set.

RGB GUI looks for devices only when it starts, so quit it and start it again after you plug in a new device or move one to another USB port. A device plugged back into the same port is found again by itself.

To remove it, run `sudo ./uninstall.sh` from the same folder, with the same `--prefix` if you gave one. If you no longer have the folder, download and extract the same or a newer release; its `uninstall.sh` does the same. It stops the fan helper first, which hands its fans back, and removes the login autostart, unless that starts another copy that is still installed in `/usr/local` or `/usr`. If no copy is left there, it also turns off `rgbgui-apply.service`. It keeps your settings in `~/.config/rgbgui` unless you add `--purge`, which also deletes the fan helper's curves in `/etc/rgbgui` and the `rgbgui` group. If another copy is still installed in `/usr/local` or `/usr`, `--purge` keeps all of these for it. The backups of the keyboard's and the mouse's memory in `~/.local/share/rgbgui/backup` stay even then; delete that folder yourself if you don't need them. If you copied the two rule files to `/etc`, delete them yourself too.

To go back to an older version, first run the newer one's `sudo ./uninstall.sh`; an older one doesn't know all of its files.

### Arch Linux package

From v1.4.0 on, releases also have a package for pacman. If you used the install script before, first run its `sudo ./uninstall.sh`: a copy in `/usr/local` would still be the one that starts, and pacman refuses to write over one in `/usr`. That keeps your settings and fan curves, but turns off the fan helper and restoring at login: if you used them, set them up again after installing the package. Download `rgbgui-<version>-1-x86_64.pkg.tar.zst` and `SHA256SUMS-arch` from the [release](https://github.com/vb2007/rgbgui/releases) into a new, empty folder of your own, not a shared one such as `/tmp`. Then run this in it:

```sh
sha256sum -c SHA256SUMS-arch &&
sudo pacman -U "./$(cut -c67- SHA256SUMS-arch)"
```

pacman doesn't take it straight from a link, because it isn't signed. The package doesn't know your user, so the [fan helper](#fan-helper) also needs `sudo usermod -aG rgbgui <your user name>`, and [restoring settings at login](#restoring-settings-at-login) needs `systemctl --user enable rgbgui-apply.service` (on Xfce, MATE and LXQt, an entry in the desktop's own autostart settings instead). Then log out and back in, or reboot. To update, quit the app and do the same, again in a new folder. `sudo pacman -R rgbgui` removes the package and keeps your settings and fan curves. It names what else is left.

### Fan helper

The app itself never controls a fan. A small service that runs as root, `rgbgui-fand`, does it, so your curves keep running when the app is closed. To use it:

1. Turn it on, now and at every boot:

   ```sh
   sudo systemctl enable --now rgbgui-fand.socket rgbgui-fand.service
   ```

2. Log out and back in. The installer added your user to the `rgbgui` group, which may use the helper (with the [Arch package](#arch-linux-package) you do that yourself), and that counts from your next login. If the app still asks you to join the group, reboot.
3. In the app, open "Fans and temperatures" and pick a curve under "GPU fan 1" (each fan has its own heading).

Good to know:

- It leaves every fan alone until you pick a curve. Each fan's "State" in the app says if another program has set it, or why it isn't following its curve and what you can do. Picking "Automatic" hands the fan back to the card. A curve never goes below a minimum speed, and if the graphics card gets too hot, its fan runs at full speed.
- Your curves are saved and run from boot, without the app. After a boot, and when you pick a curve for a fan on Automatic, the fan runs at full speed for about 5 s, as the helper checks that it obeys.
- They are in `/etc/rgbgui/fans.conf`. After you change a line there by hand, run `sudo systemctl restart rgbgui-fand.service` before you pick anything for a fan in the app: until then, the next pick writes the old curves back over your change. If the helper can't read or use a fan's line, that fan stays on automatic. The next curve you pick for any fan writes the file anew, without the lines that can't be read.
- If the card can't be read for a moment, it controls its fan itself meanwhile. The helper takes the fan back once the card can be read again and has been at 75 °C or less for 30 s, three times at most (each time with the 5 s at full speed again); after that, pick the curve again. Once a fan has kept its curve for an hour, the count starts anew.
- When the helper stops, it hands every fan back to its firmware. After an NVIDIA driver update, reboot before the helper starts again: until then it can't hand the GPU's fans back.
- It reads the GPU's temperature every second, which can keep a laptop's NVIDIA GPU awake. To turn the helper off, run `sudo systemctl disable --now rgbgui-fand.socket rgbgui-fand.service`. Your curves stay saved.
- It doesn't start while CoolerControl's or fancontrol's service (`coolercontrold`, `fancontrol`) runs, so that two programs never drive the same fan. To use it, turn the other one off, for example with `sudo systemctl disable --now coolercontrold` (or `fancontrol`), then repeat step 1. It doesn't notice one that you start by hand as root, in a container, or as a service moved to another slice: don't use both then.
- On Fedora, `install.sh` gives the helper an SELinux label that lets it open the NVIDIA card. If you relabel the whole system, install RGB GUI again.
- With only `rgbgui-fand.socket` enabled, it starts when you first open the app, not at boot, and then runs until you shut down.

## Scenes

The **Scenes** page, at the top of the device list, shows one lighting look on every device at once: off, one colour, a rainbow or two colours. Each device shows it the closest way it can, and the page lists what each one did. On the G502 a scene is an [unsaved change](#mouse-logitech-g502-lightspeed). The Steam Controller doesn't take part: its light has only a brightness, no colour. Up to 20 scenes can be saved under a name; saved scenes also show in the tray menu (the first 10) and work from the command line.

## Scenes from the command line

`rgbgui --scene <scene>` shows a lighting scene on every device through the running app, then exits. It never starts the app or drives a device itself. The scene is one of:

- `off`, `white` or `rainbow`
- `static:RRGGBB`: one colour in hex, such as `static:ff0000`
- `two:RRGGBB,RRGGBB`: two colours
- the name of a scene saved on the Scenes page (lower-case letters from a to z, digits and dashes, such as `evening`).

Its exit code is:

- 0 once the app has queued the scene
- 1 if the app isn't running, didn't take it or has no saved scene of that name, and always in [demo mode](#demo-mode)
- 2 for something that is neither a scene nor a name

To bind it to keys in Hyprland, use the config file you already have in `~/.config/hypr`:

- `hyprland.conf` (up to Hyprland 0.56): add `bind = SUPER, F9, exec, rgbgui --scene off`, for example. Don't create a `hyprland.lua` beside it: from 0.55 on, Hyprland then ignores `hyprland.conf`, and all your key binds are gone at the next login.
- `hyprland.lua` (Hyprland 0.55 and later): add this, for example:

```lua
hl.bind("SUPER + F9", hl.dsp.exec_cmd("rgbgui --scene off"))
hl.bind("SUPER + F10", hl.dsp.exec_cmd("rgbgui --scene static:ff0000"))
hl.bind("SUPER + F11", hl.dsp.exec_cmd("rgbgui --scene rainbow"))
```

## Restoring settings at login

`rgbgui --apply` writes back the saved settings of each device whose "Restore on reconnect" switch is on, then exits. So far that's the G733's lighting. Run it at login to get your settings back after a cold boot without opening the window.

- If the app runs, it asks the app to do it. Otherwise it does it itself, with no window.
- A device that is off when asked is left alone. While the app runs, its settings come back when it comes back on.
- The app also writes them back when it starts, and after a suspend. It learns of the wake-up from logind, or, without logind, from the clocks within 30 s.
- Its exit code is 0 once it has tried or the app has queued it, even if a device couldn't be restored; 1 if the running app didn't take it or `--apply` couldn't start; and 2 for any other arguments.

There are two ways to set it up, and you need only one:

- **An autostart entry**, for desktops that run XDG autostart (GNOME, KDE, Xfce, Cinnamon, MATE, LXQt, COSMIC, and Hyprland when started with uwsm): `sudo ./install.sh --autostart`, with the same `--prefix` if you gave one ([Install from a release](#install-from-a-release)).
- **A systemd user unit**, from v1.4.0 on, for other desktops, such as Hyprland 0.57 and later without uwsm, and for the Arch package on any desktop but Xfce, MATE and LXQt. Run `systemctl --user enable rgbgui-apply.service` as yourself, without `sudo`; nothing else is needed, unless you set `XDG_CONFIG_HOME` in your shell's profile or your desktop's config: systemd doesn't read those, so set it in `~/.config/environment.d/rgbgui.conf` as well (`XDG_CONFIG_HOME=/path/to/folder`), then log in again. It works if your session starts `graphical-session.target`: `systemctl --user is-active graphical-session.target` says "active" while you're logged in. `systemctl --user disable rgbgui-apply.service` turns it off.

If both are on, nothing breaks: the later one leaves the work to the first, or writes the same settings once more.

If your session doesn't start that target, let your desktop's config run the command. Xfce 4.20, MATE 1.28 and LXQt 2.5 don't start it: use the autostart entry there or, with the Arch package, add `rgbgui --apply` in the desktop's own settings:

- Xfce: Session and Startup > Application Autostart.
- MATE: System > Preferences > Personal > Startup Applications, with "Custom Add".
- LXQt: LXQt Settings > Session Settings > Autostart, with "Add". Then click "Close", which saves it.

In Hyprland, use the config file you already have in `~/.config/hypr`:

- `hyprland.conf` (up to Hyprland 0.56): add `exec-once = rgbgui --apply`. Don't create a `hyprland.lua` beside it: from 0.55 on, Hyprland then ignores `hyprland.conf`, and all your key binds are gone at the next login.
- `hyprland.lua` (Hyprland 0.55 and later): add this:

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("rgbgui --apply")
end)
```

`rgbgui --version` prints the version and `rgbgui --help` lists the options. Any other option is refused with exit code 2, without opening the app.

## Tray and notifications

On a desktop with a tray (a StatusNotifierItem host, such as KDE's, Xfce's, Cinnamon's, MATE's, LXQt's, COSMIC's or waybar's), RGB GUI shows an icon. Its tooltip counts the devices and those that need attention, and says what the last scene did. Its menu has three quick scenes (Rainbow, All white and All off), the first 10 saved scenes, Show window, "Keep running when the window closes: on" (or off) and Quit. A click on the icon also shows the window; if the window is open and another one covers it, the desktop may only mark it. Closing the window leaves the app running in the tray; choose that menu item to switch it off, and closing the window then quits. The choice is kept for the next launch. If the tray starts after the app, the icon appears then. With no tray, the app runs as usual. GNOME has no tray of its own: there, closing the window quits the app, unless an extension such as AppIndicator and KStatusNotifierItem Support adds a tray. With that extension, a click on the icon opens the menu and a double click shows the window.

When closing quits the app while device writes are still queued, the window stays open with "Finishing device writes…" until they're sent; "Close anyway" drops them. The tray's Quit does the same. When the display goes away, the app has up to 15 seconds for them, after a shutdown or Ctrl+C up to 3 seconds; then it finishes only the one in progress. A scene stops after the device it's at, and the devices after it stay as they were. A second Ctrl+C ends it at once.

Before it quits from the tray's Quit or a closed window, the app asks if something you changed would be lost: mouse settings not saved to the mouse, key colours not applied, or an open macro or dynamic keystroke with changes. It also asks while an animation uploads, as quitting leaves that incomplete. The question lists all of it. Unsaved mouse lighting doesn't count, and "Close anyway", a shutdown and Ctrl+C don't ask.

When a wireless device's battery stays below 15 % for a minute, RGB GUI shows a desktop notification. It shows it once, and again only after the device charges or climbs back to 25 %; when a device that warned starts charging, it says so once. That covers the G733 and the Steam Controller. The G502 is supported only on its cable, where it reports external power ([#136](https://github.com/vb2007/rgbgui/issues/136)).

## Headset equalizer

The entry "G733 sound (on this PC)" is there if the G733's receiver was plugged in when the app started, or if the equalizer is on. It has an equalizer (off by default) with four presets, Flat, Warm, Bright and Voice, and a bass boost of 0 to 6 dB. It needs PipeWire and WirePlumber 0.5 or newer; otherwise the page says what's missing.

While it's on, RGB GUI runs PipeWire's own filter as a child process, and WirePlumber puts it in front of the headset's output only. The default output and your volume settings stay as they are. The sound gets up to 10 dB quieter, so that nothing distorts. If you turned the volume up, turn it down before you switch the equalizer off. It works while RGB GUI runs, also in the tray. When RGB GUI ends, even by a crash, the headset plays as usual again. A filter that ends, freezes or hangs is replaced, and after three failures within 10 minutes it stays off and the page says why. If PipeWire itself restarts, the equalizer comes back with it, within about half a minute.

![The headset equalizer's page in demo mode](docs/screenshots/headset-equalizer.png)

## Devices in detail

### Keyboard: AJAZZ AK820 MAX

The version with magnetic switches, on its cable (USB `3151:4015`). Other keyboards use the same USB number; the app says that they aren't supported and changes nothing on them.

**Lighting**

- 19 effects, with brightness, speed, direction and colour (7 presets, custom or rainbow)
- A colour for each key, saved to the keyboard with "Apply key colours", and the choice of per-key picture 1, 2 or 3. Unsaved colours are kept for each picture until you apply them or press "Discard key colours". If another program changed the picture, the app says so before it replaces it.
- Backlight on or off

**Screen**

- A still picture for the small screen, from a PNG or JPEG file, or the first frame of a GIF. It overwrites one of the screen's own five stored pictures, and those can't be read back. On the keyboard, each stored picture is a page of its own (Fn + knob), and an empty slot has no page.
- An animation from a GIF, of up to 25 frames, spread evenly over a longer GIF. It replaces the animation on the keyboard, and the stored pictures stay. Fn + B on the keyboard switches between the time and the animation. A frame takes about 12 s to upload, and the keyboard's other settings wait meanwhile.
- The clock, set to this PC's time

**Switches**

- A preset: comfort, sensitive, gaming or custom
- In the Custom preset, for each key: actuation point, release point and rapid trigger
- In the Custom preset, a key mode for each key but Esc and Fn: toggle ("hold" keeps the key pressed until you press it again, "connect the dots" taps it over and over until then), mod-tap (one action when held, another when tapped, and the hold time) or DKS, dynamic keystroke (up to 4 actions along the key's travel, and its start point). Switching a key to another mode clears the extra actions (mod-tap's tap, DKS actions 2 to 4) that the new mode doesn't use.

**Keys and macros**

- Key maps for key layers 1 and 2, the Fn layer and the extra actions that mod-tap and DKS use. A key can be a key or a combination of up to 3 keys, a mouse button, Fn, power or sleep, a macro (repeat, toggle or while held) and more. Esc and Fn keep their own actions on key layers 1 and 2, as Fn and the knob's turns do on the Fn layer. "The key's own function" undoes a change on layers 1 and 2, for one key or many. The Fn layer has no such entry: there, look for "Fn + Q function" (with your key's name), or for "Win key lock" (Win), "Backlight on/off" (X), "Screen: time or animation" (B) or "Factory reset (hold)" (Space); ordinary and media keys, as on F1 to F12, are under "A key combination" (with firmware 1.13; tried on a simulated keyboard only).
- A search in the app's lists of keys and actions. It also knows other words for them, such as "backspace", "super" or "volume", and Enter takes the first match.
- 50 macros of key presses, mouse buttons, delays and mouse moves, up to 248 bytes each, with a repeat count. "Record keys" adds the keys you press to a macro, with or without the pauses between them. It only sees keys pressed in the app's window, and no shortcuts your desktop keeps to itself. These macros can't hold media keys.

**Other settings**

- Active key layer (1 or 2), Windows-key lock, debounce, and light-sleep times for Bluetooth and 2.4 GHz
- Factory reset, after a backup of the keymaps, macros, settings and current lighting. The backup takes about a minute; once started, closing the app doesn't stop the reset. "Restore from backup" asks first, then reads the keyboard again, which takes about another minute. It writes back what differs, a few seconds for each change, and names anything from the backup that it leaves out.
- Read-only: firmware, deep-sleep times, report rate and automatic OS detection

**Good to know**

- The keyboard can't report the switch values of single keys, so the app shows the ones it last set. A key it never set shows "—", and changing one of its values sets the others to the defaults. If they were changed in any other way (a factory reset on the keyboard itself, another program, another PC, or RGB GUI 1.2.0), quit the app and delete the sections ending in `/values` and `/values2` (key layer 2) from [`key-modes.conf`](#files-the-app-writes). Until then it shows the old values, and changing one value of a key writes that key's other old values back. With two AK820 MAX on one PC, the app can't tell them apart and shows the values it last set on either: before you use the other keyboard, quit the app and delete those sections too.
- The per-key switch values are set for the active key layer. On layer 2 only Normal and rapid trigger can be chosen; the actuation point was tried there on the keyboard, rapid trigger wasn't yet.
- The preset and the key modes toggle, mod-tap and DKS are set on key layer 1. The backlight and the Windows-key lock are one setting for both key layers.
- The four presets, the actuation point, rapid trigger (by feel, on one key) and the three key modes were tried on the keyboard's key layer 1 and work.
- A factory reset loses the pairings, the key modes with their extra actions (mod-tap's tap, DKS actions 2 to 4), the Custom preset's switch values, the other effects' colours and the per-key pictures that aren't shown. It may also reset the report rate and automatic OS detection, and those two aren't restored. The one screen picture that was checked stayed on the keyboard; an animation may be erased. "Restore from backup" was tried with a changed lighting only, not yet with changed keys or macros ([#183](https://github.com/vb2007/rgbgui/issues/183)).
- A second reset waits until the last backup is restored.

### Mouse: Logitech G502 LIGHTSPEED

On its cable (USB `046d:c08d`).

- The active onboard profile: 5 DPI levels, the default and sniper level, report rate, the lighting of the DPI lights and the logo (effect, colour, period, brightness) and the 11 buttons (left click stays left click; only its G-Shift action can change)
- "G-Shift buttons": what each button does while a button set to G-Shift is held, where the mouse reports them
- Button actions: mouse buttons, DPI and profile functions, G-Shift, media, browser and system keys (such as browser back, calculator and lock screen), shortcuts (such as copy, Alt+Tab and new tab), a key with modifiers, or one of the macros 1–10. "The button's own function" puts a button back to what the mouse's factory settings have for it.
- Macros of keys, media keys, mouse buttons, delays, scrolling (also sideways) and pointer moves. Keys can be recorded, as in the keyboard's macros; media keys aren't recorded, so add them by hand. All were tried on the mouse; of the mouse buttons, only the left one.
- The current DPI level, switching profiles and loading the factory settings
- Read-only: battery and firmware

**Good to know**

- Changes to the profile, scenes included, wait until you press "Save to mouse"; "Discard changes" drops them.
- They stay on the page if the mouse is unplugged and plugged back in, but until you save, its lights may be the saved ones again.
- After a restart of the app the mouse may still show an unsaved look, such as a scene. "Discard changes" shows the saved lighting again.
- If the connection is lost in the middle of a Save, press "Save to mouse" again to repair the profile. This was tried on a simulated mouse only.
- Picking a profile marked "(off)" turns it on in the mouse's memory at once. The app can't turn it off again.
- The current DPI level and the macros don't wait: each is written to the mouse as soon as you apply it. If another program changed the macro meanwhile, the app says so before it replaces it.

### Headset: Logitech G733

Through its receiver (USB `046d:0afe`).

- Lighting for each of the two zones: effect, colour, period and brightness
- Sidetone and auto power-off
- An equalizer and a bass boost that run on this PC, not in the headset ([Headset equalizer](#headset-equalizer))
- Read-only: battery, the headset's own equalizer and firmware

**Good to know**

- With "Restore on reconnect" on, the lighting comes back as soon as the headset reports that it's on again. Turning it on saves only what you set since the app started, scenes included, so if your lighting is older, set it once more. After the receiver was unplugged, the app looks for it every 30 s and at each change you make, and hears the headset again from then on.
- The headset can't report what each zone shows, so a zone shows "—" while the app doesn't know its effect, until you pick one ([#290](https://github.com/vb2007/rgbgui/issues/290)).
- The headset's own equalizer can't be changed: it refuses every known write format ([#37](https://github.com/vb2007/rgbgui/issues/37)).

### RAM: Kingston FURY DDR4 RGB

HyperX Fury and FURY Beast DDR4 RGB sticks (SMBus address `0x27`), on a board with an Intel 700-series chipset.

- Effects: static, blink, heartbeat, comet, bounce, cycle, rainbow or off, with colour, brightness and timings. Blink, comet and bounce also come in random colours
- A colour for each LED of each stick: steady, blinking, or moving down or up the stick
- Reset to factory

**Good to know**

- The sticks don't keep their lighting: after a full power-off they start in the factory rainbow ([#43](https://github.com/vb2007/rgbgui/issues/43)). Restoring it is planned ([#287](https://github.com/vb2007/rgbgui/issues/287)).
- Each change is sent twice, because one stick sometimes misses part of a write ([#64](https://github.com/vb2007/rgbgui/issues/64)).
- FURY Beast DDR4 without lights looks the same to the PC, so it's listed too; its page then says that no lights were found. Other Kingston models, such as Predator, aren't listed, as they were never tried.

### Motherboard: Gigabyte Z790 AORUS ELITE DDR4

Its RGB Fusion 2 lighting (USB `048d:5702`).

- For each zone (LED_C1, LED_C2, D_LED1, D_LED2 and the chipset accent): the effect with its own options, colour, brightness and speed
- Effects: off, static, pulse, flash, double flash, colour cycle, random and, on the ARGB headers, per LED
- For the ARGB headers: LED count and colour order, with a calibration ruler and a colour-order test. They're kept in [`calibration.conf`](#files-the-app-writes). The board's own effects use the colour order stored on the board, which "Use this order for hardware effects too" changes.
- White balance for each zone: None, Light, Medium or Strong
- Reset lighting
- Read-only: firmware

**Good to know**

- With the effect per LED, an LED that shows "—" is off. The colours you paint aren't kept when the app quits.
- White balance doesn't correct colours the board picks itself: in colour cycle and random, and in other effects with "Palette colours" above 0.
- The two zones that could be checked don't keep their lighting: after a full power-off, the D_LED2 header came back white and the chipset accent orange-ish ([#74](https://github.com/vb2007/rgbgui/issues/74)). Restoring it is planned ([#287](https://github.com/vb2007/rgbgui/issues/287)).

### Graphics card: Gigabyte GeForce RTX 4060 Ti Gaming OC 16G

Its RGB Fusion logo (I2C `0x71` on the NVIDIA adapter; PCI `10de:2805`, subsystem `1458:4112`). It needs NVIDIA's own driver: with the kernel's nouveau driver the card isn't listed.

- Effect (static, pulse, flash, double flash, cycle or off), colour, brightness and speed, all tried on the card
- "Save to card", which keeps the lighting through a full power-off; the Status line above it says whether the current look is saved
- A raw-colour switch: without it, colours are scaled the way Gigabyte's own app does it
- Read-only: controller firmware

**Good to know**

- Changes you don't save to the card are lost at power-off.
- The card can't report its lighting, so each value shows "—" until your first change; the colour does until you pick one. The first change also sets the effect to static and the brightness to full, unless you set those yourself.

Its temperature and fans are under [Fans and temperatures](#fans-and-temperatures).

### Steam Controller

Valve's Steam Controller from 2026, through its wireless puck (USB `28de:1304`). The first one, from 2015, isn't supported.

- Brightness of the light in the Steam button
- Auto power-off after a time without use, in minutes
- The trackpads' haptic ticks, on or off
- A test buzz on the right trackpad
- Turning the controller off, after a confirmation
- Read-only: battery, connection and whether Steam is running

**Good to know**

- It needs Linux 7.3 or newer: the `hid-steam` driver of older kernels doesn't know this controller, so the page shows it as not connected unless Steam runs.
- Nothing is sent to the controller while Steam runs or another program has it open.
- Outside Steam the controller is also a mouse: the right trackpad moves the pointer. That needs no switch in the app.
- To change the light, the auto power-off or the haptic ticks, turn on "Hold the controller". They last while it's on and RGB GUI runs, until the controller powers off or Steam starts. Meanwhile the controller isn't a gamepad outside Steam, only a mouse.
- To keep them until then without holding, the page's "Advanced: mouse mode" section has commands that turn off the controller's mouse mode (`lizard_mode`), and then the ones that turn it on again. You run those yourself; the app never asks for root.

### Fans and temperatures

- Temperatures of the CPU, motherboard, NVMe drives and network adapter, fan speeds, and fan outputs with their mode, wherever the kernel has a driver for them
- The temperature and fan speeds of an NVIDIA graphics card, through NVIDIA's driver
- A curve for each NVIDIA GPU fan: Automatic, Quiet, Balanced, Performance, Full speed or Custom. Custom starts from the curve that was on before (from Automatic: Balanced), and has a slider for the speed at 40, 50, 60, 70 and 80 °C; from 85 °C on it's always full speed. Picking another curve replaces your own speeds. It needs the optional [fan helper](#fan-helper).

**Good to know**

- **Only NVIDIA GPU fans can be controlled.** CPU and case fans on the motherboard's headers are read-only; controlling them is still open ([#75](https://github.com/vb2007/rgbgui/issues/75)).
- RGB GUI changes no fan until you pick something for it.
- The presets were tried on one card, the Gigabyte RTX 4060 Ti Gaming OC: Quiet and Full speed on both of its fan controls, and Balanced during a game. A Custom curve goes to the card the same way, but wasn't tried on one yet. Automatic and stopping the helper hand the fans back to the card.
- A card can have fewer fan controls than fans. On the Gigabyte RTX 4060 Ti Gaming OC, GPU fan 1 is the right fan, and GPU fan 2 is the middle and left ones together.
- A blocked GPU fan may go unnoticed: NVIDIA documents the speed it reports as the intended one, not a measurement.

## Accessibility

The window follows the desktop's light or dark scheme, its font size and GNOME's Large Text where the desktop offers them through `xdg-desktop-portal`. Xfce 4.20, MATE 1.28 and LXQt 2.5 don't, so the window stays light there and keeps its own font size. It doesn't follow Xfce's 2x window scaling either: for that, quit RGB GUI and run `SLINT_SCALE_FACTOR=2 rgbgui` in a terminal. It works from the keyboard: Tab goes to the device list, the About button and then through the page from top to bottom. The arrow keys pick a device, and move in a key layout or an LED strip, where Space or Enter selects or paints. Page Up and Page Down scroll the page, a focus ring shows where you are, and popups close with Escape. Controls have names for screen readers, and a readout's name says what it shows, such as "Battery: 85 %". A "State" or "Status" line on the open page, and the Steam Controller's "Steam client" and "Controller", are spoken when they change, also when they are scrolled out of sight, and so are a refused or failed change, a scene's result, a saved or deleted scene, a changed key combination, what "Apply" did to the selected keys or buttons, a saved or recorded macro, a new LED count and how a restore or another action ended. Known gaps: Linux screen readers get colours, key actions and choices in each control's description rather than as its value, since AccessKit, the library that talks to them, doesn't pass text values yet; and the device list keeps its width at large fonts, though names wrap rather than being cut.

## Build from source

You need Linux, a current stable [Rust](https://www.rust-lang.org/learn/get-started) toolchain, Git, a C compiler, `pkg-config` and the fontconfig development files:

- Debian and Ubuntu: `sudo apt install git gcc pkg-config libfontconfig-dev`
- Fedora: `sudo dnf install git gcc pkgconf-pkg-config fontconfig-devel`
- Arch: `sudo pacman -S --needed git gcc pkgconf fontconfig`

In an X11 session the app also needs libxkbcommon-x11, which Xfce and MATE desktops don't always have ([package names](#install-from-a-release)).

```sh
git clone https://github.com/vb2007/rgbgui.git
cd rgbgui/source
cargo run --release
```

The app can open the devices only after you set up the [device permissions](#device-permissions), once. [Demo mode](#demo-mode) works without them.

This doesn't set up the [fan helper](#fan-helper), which fan curves need: it comes with the release package, or with one you build yourself ([Releases](#releases)).

### Demo mode

`RGBGUI_MOCK=1` shows a set of simulated devices instead of the real ones, covering every kind of control. It needs no hardware and no permissions, and it keeps whatever it saves in a temporary directory, never in your `~/.config/rgbgui`.

Run it in `source/`:

```sh
RGBGUI_MOCK=1 cargo run
```

### Device permissions

By default only root can open the device nodes. The release installer sets this up; for a build from source, do it by hand. The rules in [`udev/`](udev/) give the logged-in user access to the devices the app drives. For the keyboard and the mouse, that's only their configuration interface, so the interfaces that carry keystrokes and pointer movement stay root-only. The I2C rule is broader: it opens the whole chipset SMBus, including the RAM sticks' SPD EEPROMs, to any program you run. The NVIDIA I2C line is for the graphics card's logo lighting. The Steam Controller has no line here: Steam's own rules (the `steam-devices` package on most distributions) already open it to the logged-in user. `i2c-dev` is loaded at boot so that the RAM and GPU buses get device nodes.

Run these in the repository's top folder, or in the folder of the release you extracted:

```sh
sudo install -m 644 udev/70-rgbgui.rules /etc/udev/rules.d/
sudo install -m 644 udev/rgbgui-i2c.conf /etc/modules-load.d/
sudo modprobe i2c-dev
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev
```

Then reboot, or log out and back in. A reboot is [surest](#install-from-a-release); replugging helps only with USB devices. To check, run `getfacl /dev/hidraw* /dev/i2c-*`: your user should be listed for some of them, the devices the app drives. A device the app can't open shows "No permission", with the reason and what to do; the graphics card's lighting shows it only at your first change. If you later install a release, delete the two files from `/etc` first, because files there override the installer's copies, unless you need them there ([Install from a release](#install-from-a-release)).

![A device without permission](docs/screenshots/permission.png)

### Files the app writes

Each save of a `.conf` file first copies the old one to `<file>.bak`, and doesn't keep comments you added. If a file is damaged or can't be read, the app uses its `.bak` instead (`key-modes.conf` is different, see below), and the window says so and where the file is. The next save keeps a damaged file as `<file>.bad.<number>`. An empty file, or one with only comments, is not damaged: it means nothing is saved. A file can be a link, into a dotfiles folder for example: a save then replaces the link's target, and `.bak` stays beside the link. If the target is missing or can't be written, nothing is saved, and the app says why. If `settings.conf` can't be saved, the window says why, and the switch goes back to what the next start will use.

The app reads `calibration.conf`, `settings.conf` and `sound.conf` only when it starts. Quit it before you edit or restore one of them, or the next change of such a setting in the app replaces that device's section.

- `$XDG_CONFIG_HOME/rgbgui/calibration.conf` (default `~/.config/rgbgui/calibration.conf`): settings the hardware can't detect or store (the LED count of each motherboard ARGB header and each motherboard zone's white balance), and each header's colour order.
- `$XDG_CONFIG_HOME/rgbgui/settings.conf`: for each device whose "Restore on reconnect" switch is on, the settings it forgets when it powers off (so far the G733's lighting), as you last set them in the app while the switch was on, or before that in the same run. They're written back when the app starts, when the device comes back on, after a suspend and by `rgbgui --apply`, never on a timer. While the app runs, a write-back that didn't take is tried once more 3 s later. `rgbgui --apply` with no app running tries once. Its `[app]` section keeps app settings, so far `keep_running=off` once you switch off the tray's "Keep running when the window closes".
- `$XDG_CONFIG_HOME/rgbgui/sound.conf`: the [headset equalizer](#headset-equalizer)'s switch, preset and bass boost. While the equalizer is on, its filter's configuration and log are in `$XDG_RUNTIME_DIR/rgbgui/`.
- `$XDG_CONFIG_HOME/rgbgui/scenes.conf`: the scenes saved on the Scenes page, one `name=scene` line each under a `[scenes]` header (such as `[scenes]` then `evening=static:ff8000`). A scene the app can't use (an invalid name or scene, or more than 20) is named in a notice at the start and stays in the file; a line without `=` makes the whole file count as damaged. If two lines have the same name, the last one counts and the next save removes the other. A scene deleted there by hand while the app runs comes back at the next save: delete it on the page, or quit the app first.
- `$XDG_CONFIG_HOME/rgbgui/key-modes.conf`: the AK820 MAX keys this app put in a toggle, mod-tap or DKS mode, and the switch values it last set for each key. The keyboard can't report either back. If it can't be read, the app refuses toggle, mod-tap and DKS, Fn remaps, and key-mode or switch changes on keys whose mode it can't tell or that it put in those modes; fix it or restore `key-modes.conf.bak` (removing it forgets which keys are in those modes). A fixed file counts without a restart.
- `$XDG_DATA_HOME/rgbgui/backup/` (default `~/.local/share/rgbgui/backup/`): before the first flash write of a session, the G502 driver saves all the mouse's profile sectors here, and later in the session whatever is about to be replaced (a profile, the profile list or a macro) if that backup doesn't hold it. Its page then shows the folder under "Macros". The AK820 MAX driver saves each key layer before its first change on each connection and again if something else changed it since or before a restore replaces keys in it, and a macro or a per-key picture each time before it is replaced. Before a factory reset it saves the keymaps, macros, current lighting and the settings it can restore in `ak820max-reset-<time>/`; a restore that runs to the end leaves a `restored` mark there, and lists what it left out in `not-restored.txt`. Until the newest of these folders has that mark, a new reset is refused, as its backup of the factory state would hide yours: restore it, or move the folder elsewhere to reset anyway. The app can load back only a factory reset's backup, with "Restore from backup"; the other files are raw copies of the device's memory.

## How it works

- The drivers reach the devices through the kernel's `hidraw` and `i2c-dev` interfaces, and read sensors from its hwmon files.
- An NVIDIA GPU's temperature and fans are read through NVML (`libnvidia-ml.so.1`), the library that ships with NVIDIA's driver; on Arch it's in `nvidia-utils`, which every NVIDIA driver package pulls in. Without it the app still runs and says what to install; restart the app after that. On a laptop, a sleeping GPU isn't woken for readings: the page says "GPU asleep". Once it's awake, the app's readings every 30 s, also from the tray, can keep it awake.
- Protocol facts come from the devices themselves, from public projects, and for the keyboard and the graphics card's lighting from a static analysis of the vendors' Windows apps, which were never run. All of these were read for facts only, never copied.
- Each driver describes its device as a list of typed controls: choices, sliders, colours, toggles, readouts, LED strips, per-key colours, values and grids, button and key maps, macros, screen pictures, animations and actions. One generic page renders them all, so a new device needs no UI code.
- Device I/O runs on a worker thread, so a slow or unplugged device never blocks the window.
- **Guards:**
  - The keyboard and RAM drivers send only the commands on their own allowlists and refuse everything else before it reaches the device. Three keyboard actions have upload or command paths of their own: a screen picture (only a whole still picture), an animation (only a whole one of 2 to 25 frames) and the factory reset (only after its backup is written). The Logitech drivers send a fixed set of HID++ calls.
  - The keyboard keeps 2 s of silence after each write and uploads at most one picture per 10 s: a per-key picture only when you press "Apply key colours" or "Restore from backup" (and then only if it differs), a screen picture or animation only after you confirm it, its pages 20 ms apart. An animation goes out in the background while the other devices keep working, and nothing else is sent to the keyboard until it ends. If it's cancelled or interrupted, the app says that the animation on the keyboard is incomplete.
  - The Steam Controller driver sends only the LED, auto power-off and haptics settings with their read-backs, one fixed test pulse (the kernel's own mode-switch pulse) as an output report, and one fixed turn-off command. It re-checks that Steam isn't running before it opens the controller and before each write, and once more before each refresh's read-backs.
  - Mouse profile edits stay staged until "Save to mouse", and the profile sectors are backed up before the first flash write. Switching to a disabled profile enables it in flash at once (one write, backed up first).

## Screenshots

All screenshots are of demo mode, except the last one: demo mode has no fans page, so that one is of a test build with simulated devices.

| | |
|---|---|
| ![Mouse page](docs/screenshots/mouse.png) | ![Per-key values](docs/screenshots/per-key-values.png) |
| Mouse: DPI, report rate, lighting and button bindings | Per-key switch settings: select keys, then apply a value |
| ![ARGB strip](docs/screenshots/strip.png) | ![Unknown values](docs/screenshots/unknown-values.png) |
| An ARGB header: LED count and per-LED colours | Values the device can't report show as "—" |
| ![About dialog](docs/screenshots/about.png) | ![Key map](docs/screenshots/key-map.png) |
| The About dialog, with the Slint attribution | A key map: select keys, pick an action or a key combination, apply |
| ![Macro editor](docs/screenshots/macros.png) | ![Screen picture](docs/screenshots/screen-picture.png) |
| A macro: key presses, delays and mouse steps, with the device's byte limits | A screen picture: the file as it will be sent, and what was sent this session |
| ![DKS actions](docs/screenshots/dks.png) | ![Scenes page](docs/screenshots/scenes-page.png) |
| DKS (dynamic keystroke): pick a key, then what it does at each stage of travel | The Scenes page: one look on every device, what each device did, and saved scenes |
| ![Screen animation](docs/screenshots/screen-animation.png) | ![Fans and temperatures page](docs/screenshots/fans.png) |
| A screen animation uploading: the frames it uses, how far it is, and a cancel | Fans and temperatures: a Custom curve for one GPU fan, with the other on Automatic |

## Development

The crate lives in `source/`; run cargo there. CI runs these three checks on every pull request:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

A second check, `linked-issue`, passes only if the pull request closes an open issue with a template's label, so make the issue from a template. Put `Closes #12` in the pull request's description, with your issue's number.

Tests that need real hardware are `#[ignore]`d. A read-only hardware test runs with `--ignored`. **A test that writes to a device also needs `RGBGUI_LIVE_WRITE` set to that test's full path, as `cargo test` prints it**, so a plain `cargo test -- --ignored` can never write anything. While it runs, it holds `rgbgui-live.lock` in `$XDG_RUNTIME_DIR`, and the app restores no settings meanwhile. For example:

```sh
RGBGUI_LIVE_WRITE=devices::g733::live::sidetone_and_auto_off_round_trip \
  cargo test devices::g733::live::sidetone_and_auto_off_round_trip -- --ignored --exact --nocapture
```

`source/tests/sound-sandbox.sh` tests the headset equalizer with real PipeWire and WirePlumber processes and fake outputs, in a `bwrap` sandbox that can't reach your own sound session. It takes about two minutes. CI doesn't run it.

### Releases

A release is started by hand: run the "Release" workflow from the Actions tab, on `main` or on a branch named `release-*`, such as `release-1.3`. It releases the version in `source/Cargo.toml`, so first bump it in a normal pull request, together with `Cargo.lock` (`cargo update -p rgbgui`); the build uses `--locked`. The workflow refuses any other branch and a version whose tag already exists. It runs the CI checks, builds the package in an Ubuntu 22.04 container for the glibc floor, then tags `v<version>` on that commit and publishes a GitHub release. A version with a hyphen, such as `1.4.0-rc.1`, becomes a pre-release and never the latest one. The release notes are the install steps plus the changes GitHub lists, grouped by label. With "dry run" ticked, it only uploads the package as a workflow artifact.

`packaging/build-release.sh` builds the package, and the workflow runs the same script. To check a package locally in Docker, with no devices passed in, run this in the repository's top folder:

```sh
docker build -t rgbgui-release-builder packaging/check
git archive --prefix=w/ HEAD | docker run --rm -i rgbgui-release-builder \
  sh -c 'tar xf - -C / >&2 && cd /w && packaging/build-release.sh >&2 && tar cf - dist' | tar xf -
docker run --rm -e PREP='apt-get update && apt-get install -y libfontconfig1 desktop-file-utils systemd' \
  -v "$PWD/dist:/pkg:ro" -v "$PWD/packaging/check/install-test.sh:/t.sh:ro" ubuntu:22.04 sh /t.sh
```

The last command installs, reinstalls, uninstalls and purges inside a throwaway container, lists the files each step adds or leaves behind, and ends with an error if anything is wrong. The workflow runs it too, on Ubuntu 22.04 and 26.04, before it releases anything. For Arch, whose base image lacks `cmp` and `diff`, use `-e PREP='pacman -Sy --noconfirm fontconfig desktop-file-utils diffutils'` and `archlinux:latest`. Run it with `ubuntu:26.04` too: since 25.10, Ubuntu's basic tools are the Rust versions (uutils), and `install` works differently there.

The Arch package is made from that tar.gz and tested the same way, which the workflow does too:

```sh
docker run --rm -v "$PWD/dist:/dist" -v "$PWD/packaging/arch:/arch:ro" \
  archlinux:base-devel sh /arch/build-package.sh
docker run --rm -v "$PWD/dist:/dist:ro" -v "$PWD/packaging/arch:/arch:ro" \
  -v "$PWD/packaging/check/arch-test.sh:/t.sh:ro" archlinux:base-devel sh /t.sh
```

Each driver's research, protocol notes and live test results are in its device issue. The development workflow (issues, branches, pull requests) is in [AGENTS.md](AGENTS.md).

## License

RGB GUI's own code is under the MIT licence ([LICENSE](LICENSE)).

The app icon (`packaging/rgbgui.svg`, `packaging/rgbgui-48.png` and the tray icon made from it) isn't covered by the MIT licence. It's based on Tux by Larry Ewing (lewing@isc.tamu.edu), created with The GIMP, and used under his terms: "Permission to use and/or modify this image is granted provided you acknowledge me lewing@isc.tamu.edu and The GIMP if someone asks." The About dialog and `THIRD-PARTY-LICENSES` carry the same credit.

Its interface uses [Slint](https://slint.dev), which is licensed separately: under GPLv3, the Slint Royalty-free Desktop, Mobile and Web Applications License 2.0, or a commercial licence. Anyone who distributes compiled binaries must meet the terms of the Slint licence they choose. For the royalty-free licence, that means showing the `AboutSlint` widget in an About screen, or the Slint badge on the download page. Whatever Slint licence they choose, distributors must also ship the dependencies' licence notices.

Release builds use Slint under its Royalty-free License 2.0. The required attribution, the `AboutSlint` badge, is in the app's About dialog: the "About RGB GUI" button at the foot of the device list. Each release package ships the dependencies' licence notices in `THIRD-PARTY-LICENSES`. These include Slint's licence and those of the Made with Slint logo (CC BY-ND 4.0), Microsoft's Fluent UI System Icons in the widgets (MIT), KDE's Wayland protocol files that the window system bindings are generated from (mostly LGPL-2.1-or-later, which the public source at each release tag satisfies), the Cantarell font that the Wayland window decorations embed (SIL Open Font License 1.1) and the Tux credit and terms above. Those of Rust's standard library are in `RUST-LIBRARY-LICENSES.html`.
