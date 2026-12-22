#!/bin/sh
# Installs RGB GUI from the extracted release folder. Safe to run again, for example to upgrade.
set -eu

usage() {
    echo "Usage: sudo ./install.sh [--prefix DIR]"
    echo "Installs everything under DIR (default /usr/local). udev and modules-load.d read"
    echo "only /usr and /usr/local, so pick one of those for the device rules to work."
}

prefix=/usr/local
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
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

cat <<MSG

RGB GUI is installed in $prefix/bin/rgbgui.
Next: log out and back in, or reboot, so your user can open the devices. Access goes
to the user logged in at the seat (logind's uaccess), and access set by other software,
such as OpenRGB's rules, stays until the device node is recreated: a reboot is surest.
Note: the I2C rule gives the logged-in user the whole chipset SMBus, including the
RAM sticks' SPD EEPROMs, as the README explains.
Start it from your app menu, or run: rgbgui
MSG
