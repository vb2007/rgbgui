#!/bin/sh
# Removes what install.sh installed. Keeps your settings unless you pass --purge.
set -eu

usage() {
    echo "Usage: sudo ./uninstall.sh [--prefix DIR] [--purge]"
    echo "Use the same --prefix as for install.sh (default /usr/local)."
    echo "--purge also deletes your settings in ~/.config/rgbgui."
}

prefix=/usr/local
purge=
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        --purge) purge=1; shift ;;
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

app=io.github.vb2007.rgbgui
rm -f "$prefix/bin/rgbgui" \
    "$prefix/share/applications/$app.desktop" \
    "$prefix/share/icons/hicolor/scalable/apps/$app.svg" \
    "$prefix/share/icons/hicolor/48x48/apps/$app.png" \
    "$prefix/share/doc/rgbgui/LICENSE" \
    "$prefix/share/doc/rgbgui/THIRD-PARTY-LICENSES" \
    "$prefix/share/doc/rgbgui/README.md" \
    "$prefix/lib/udev/rules.d/70-rgbgui.rules" \
    "$prefix/lib/modules-load.d/rgbgui-i2c.conf"
# Drop the folders install.sh made, if empty. Under /usr they belong to the system's packages,
# and so do /usr/local's bin, lib and share; compare the resolved path, symlinks included.
real=$(realpath -m -- "$prefix")
if [ "$real" = /usr ]; then
    rmdir "$prefix/share/doc/rgbgui" 2>/dev/null || true
else
    for d in share/doc/rgbgui share/doc share/applications \
        share/icons/hicolor/48x48/apps share/icons/hicolor/48x48 \
        share/icons/hicolor/scalable/apps share/icons/hicolor/scalable share/icons/hicolor share/icons \
        lib/udev/rules.d lib/udev lib/modules-load.d; do
        rmdir "$prefix/$d" 2>/dev/null || true
    done
    if [ "$real" != /usr/local ]; then
        for d in bin lib share; do
            rmdir "$prefix/$d" 2>/dev/null || true
        done
    fi
fi

try() { "$@" || echo "warning: '$*' failed; reboot to drop the device access" >&2; }
try udevadm control --reload
try udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev

# Under sudo, ~ is root's home: the settings belong to the user who ran sudo.
user=${SUDO_USER:-root}
home=$(getent passwd "$user" | cut -d: -f6)

# install.sh --autostart's entry, removed as that user, like it was written.
case ${XDG_CONFIG_HOME:-} in
    /*) entry=$XDG_CONFIG_HOME/autostart/rgbgui-apply.desktop ;;
    *) entry=$home/.config/autostart/rgbgui-apply.desktop ;;
esac
if [ -n "$home" ] && [ -e "$entry" ]; then
    if [ "$user" = root ]; then rm -f "$entry"; else runuser -u "$user" -- rm -f "$entry"; fi
    echo "Removed the login autostart $entry."
fi

config=$home/.config/rgbgui
if [ -n "$purge" ]; then
    if [ -n "$home" ] && [ -d "$config" ]; then
        rm -rf -- "$config"
        echo "Deleted your settings in $config."
    fi
elif [ -n "$home" ] && [ -d "$config" ]; then
    echo "Kept your settings in $config; run with --purge to delete them."
fi
echo "RGB GUI is uninstalled. The device access it gave lasts until a reboot (or a replug, for USB"
echo "devices), and i2c-dev stays loaded until the next reboot."
