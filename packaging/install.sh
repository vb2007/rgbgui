#!/bin/sh
# Installs RGB GUI from the extracted release folder. Safe to run again, for example to upgrade.
set -eu

usage() {
    echo "Usage: sudo ./install.sh [--prefix DIR] [--autostart | --no-autostart]"
    echo "Installs everything under DIR (default /usr/local). udev and modules-load.d read"
    echo "only /usr and /usr/local, so pick one of those for the device rules to work."
    echo "--autostart restores your saved device settings at login (rgbgui --apply), through"
    echo "your autostart folder; --no-autostart removes that. Without either it asks in a"
    echo "terminal, and otherwise leaves it as it was (off on a first install)."
}

prefix=/usr/local
autostart=
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        --autostart) autostart=yes; shift ;;
        --no-autostart) autostart=no; shift ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
case $prefix in
    /*) ;;
    *) echo "--prefix must be an absolute path" >&2; exit 2 ;;
esac
# One spelling per folder (/usr/, //usr and /usr/. are /usr), and nothing sed or Exec= would misread.
prefix=$(realpath -ms -- "$prefix")
case $prefix in
    *[!A-Za-z0-9._/-]*) echo "--prefix may hold only letters, digits and . _ / -" >&2; exit 2 ;;
esac
# "/" would scatter files over the root, and reach /usr's folders through merged-usr links.
if [ "$(realpath -m -- "$prefix")" = / ]; then
    echo "--prefix / is not supported; use /usr or /usr/local" >&2
    exit 2
fi
if [ "$(id -u)" -ne 0 ]; then
    echo "Run it as root: sudo $0" >&2
    exit 1
fi
cd "$(dirname "$0")"

app=io.github.vb2007.rgbgui
install -Dm755 rgbgui "$prefix/bin/rgbgui"
install -d "$prefix/share/applications"
sed "s|^Exec=.*|Exec=$prefix/bin/rgbgui|" $app.desktop >"$prefix/share/applications/$app.desktop"
chmod 644 "$prefix/share/applications/$app.desktop"
install -Dm644 rgbgui.svg "$prefix/share/icons/hicolor/scalable/apps/$app.svg"
install -Dm644 rgbgui-48.png "$prefix/share/icons/hicolor/48x48/apps/$app.png"
for f in LICENSE THIRD-PARTY-LICENSES README.md; do
    install -Dm644 "$f" "$prefix/share/doc/rgbgui/$f"
done
# Under lib/, not /etc, which stays the admin's (a file of the same name there wins).
install -Dm644 udev/70-rgbgui.rules "$prefix/lib/udev/rules.d/70-rgbgui.rules"
install -Dm644 udev/rgbgui-i2c.conf "$prefix/lib/modules-load.d/rgbgui-i2c.conf"

# These fail inside a container; the files are in place, and a reboot applies them.
try() { "$@" || echo "warning: '$*' failed; reboot to apply the device rules" >&2; }
try modprobe i2c-dev
try udevadm control --reload
try udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev

for f in /etc/udev/rules.d/70-rgbgui.rules /etc/modules-load.d/rgbgui-i2c.conf; do
    if [ -e "$f" ]; then
        echo "warning: $f, from an earlier setup by hand, overrides the installed copy; delete it to use this release's." >&2
    fi
done

# The login autostart belongs to the user who ran sudo (or doas), not root, and is written as
# that user, so a link planted in their folder can't make root overwrite another file. Plain
# root (su without -, or no sudo) writes only into root's own ~/.config, never a path from the
# environment: XDG_CONFIG_HOME counts only when the write drops to the user.
user=${SUDO_USER:-${DOAS_USER:-root}}
home=$(getent passwd "$user" | cut -d: -f6)
config=$home/.config
case ${XDG_CONFIG_HOME:-} in
    /*) if [ "$user" != root ]; then config=$XDG_CONFIG_HOME; fi ;;
esac
entry=$config/autostart/rgbgui-apply.desktop
as_user() { if [ "$user" = root ]; then "$@"; else runuser -u "$user" -- "$@"; fi; }
# Turned off in the desktop's own settings (KDE and Xfce write Hidden=true): counts as off.
enabled() { as_user test -f "$entry" && ! as_user grep -qsxE 'Hidden=true|X-GNOME-Autostart-enabled=false' "$entry"; }
for d in "$config" "$config/autostart"; do
    if [ "$user" = root ] && [ -e "$d" ] && [ "$(stat -c %u -- "$d")" != 0 ]; then
        echo "warning: $d isn't root's; skipped the login autostart" >&2
        home=
    fi
done
if [ -z "$home" ]; then
    autostart=
elif [ -z "$autostart" ] && [ -t 0 ] && [ -t 1 ]; then
    if enabled; then choices=Y/n; else choices=y/N; fi
    printf "Restore your saved device settings at login (rgbgui --apply)? [%s] " "$choices"
    read -r answer || answer=
    case $answer in
        [Yy]*) autostart=yes ;;
        [Nn]*) autostart=no ;;
    esac
fi
again="sudo ./install.sh --autostart"
if [ "$prefix" != /usr/local ]; then again="sudo ./install.sh --prefix $prefix --autostart"; fi
off="No login autostart: run $again to restore saved settings at login."
# Kept as it was: an entry that's on is rewritten so it runs this install's copy, and one turned
# off in the desktop is left alone.
if [ -z "$autostart" ] && [ -n "$home" ] && enabled; then autostart=yes; fi
case $autostart in
    yes)
        if as_user mkdir -p "$config/autostart" && as_user sh -c 'cat >"$1"' sh "$entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=RGB GUI: restore settings
Comment=Writes back the saved settings of devices whose "Restore on reconnect" is on
TryExec=$prefix/bin/rgbgui
Exec=$prefix/bin/rgbgui --apply
Icon=$app
Terminal=false
ENTRY
        then
            login="At login, $entry restores your saved device settings. Desktops that
follow XDG autostart (GNOME, KDE, Xfce, and Hyprland when started with uwsm) run it; on
other compositors add exec-once = rgbgui --apply to their config, or use --no-autostart."
        else
            echo "warning: couldn't write $entry as $user; no login autostart" >&2
            login=$off
        fi ;;
    no)
        as_user rm -f "$entry" || echo "warning: couldn't remove $entry as $user" >&2
        login=$off ;;
    *) if [ -n "$home" ] && [ -e "$entry" ]; then
        login="The login autostart $entry is turned off in your desktop's settings; kept as it is."
    else
        login=$off
    fi ;;
esac

cat <<MSG

RGB GUI is installed in $prefix/bin/rgbgui.
Next: log out and back in, or reboot, so your user can open the devices. Access goes
to the user logged in at the seat (logind's uaccess), and access set by other software,
such as OpenRGB's rules, stays until the device node is recreated: a reboot is surest.
Note: the I2C rule gives the logged-in user the whole chipset SMBus, including the
RAM sticks' SPD EEPROMs, as the README explains.
Start it from your app menu, or run: rgbgui
$login
MSG
