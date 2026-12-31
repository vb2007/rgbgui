#!/bin/sh
# Removes what install.sh installed. Keeps your settings unless you pass --purge.
set -eu
# A plain su keeps the user's PATH, which on Debian has no sbin: groupdel and runuser are there.
PATH=$PATH:/usr/sbin:/sbin

usage() {
    echo "Usage: sudo ./uninstall.sh [--prefix DIR] [--purge]"
    echo "Use the same --prefix as for install.sh (default /usr/local)."
    echo "It stops the fan helper first, which hands its fans back."
    echo "--purge also deletes your settings in ~/.config/rgbgui, the fan helper's curves in"
    echo "/etc/rgbgui and the rgbgui group, unless another install still uses them. If you set"
    echo "XDG_CONFIG_HOME, pass it on: sudo XDG_CONFIG_HOME=\"\$XDG_CONFIG_HOME\" ./uninstall.sh"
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
    echo "Run the same command again as root, for example with sudo." >&2
    exit 1
fi
# As in install.sh: the commands printed below run as they stand, also in a root shell (#932).
case ${SUDO_COMMAND:-} in
    *install.sh*) sudo="sudo " ;;
    *) sudo=${DOAS_USER:+doas } ;;
esac

# The fan helper first: stopping it hands every fan back (ExecStopPost runs --restore); the
# explicit --restore covers a helper that was started by hand. But the units can be those of
# another install (a second --prefix): its helper, curves and group stay (#428).
fand=$prefix/lib/rgbgui/rgbgui-fand
real=$(realpath -m -- "$prefix")
units="rgbgui-fand.socket rgbgui-fand.service"
# The helper that runs, as install.sh asks, else the one the unit starts: a second copy's unit can
# hide the running one's, and a unit edited by hand can start it through another program. Only an
# rgbgui-fand that is still there counts.
unit_program() {
    pid=$(systemctl show -p MainPID --value rgbgui-fand.service 2>/dev/null) || pid=
    program=$(readlink "/proc/$pid/exe" 2>/dev/null) || program=$(
        systemctl show -p ExecStart --value rgbgui-fand.service 2>/dev/null |
            sed -n 's/^{ path=\([^ ;]*\) .*/\1/p')
    program=${program% (deleted)} # updated since it started
    case $program in
        */rgbgui-fand) if [ -x "$program" ]; then echo "$program"; fi ;;
    esac
}
other=$(unit_program)
if [ -n "$other" ] && [ "$(realpath -m -- "$other")" != "$(realpath -m -- "$fand")" ]; then
    echo "The fan helper belongs to another install and was left alone: $other"
else
    other=
    if command -v systemctl >/dev/null; then
        # shellcheck disable=SC2086 # two names
        systemctl disable --now $units 2>/dev/null || true
    fi
    # Only from the folders systemd reads. The helper can't run from others, and there somebody else
    # can have put another program in its place (#752).
    case $real in
        "$(realpath -m /usr)" | "$(realpath -m /usr/local)")
            if [ -x "$real/lib/rgbgui/rgbgui-fand" ]; then
                "$real/lib/rgbgui/rgbgui-fand" --restore ||
                    echo "warning: the fan helper couldn't hand every fan back; reboot to reset them" >&2
            fi ;;
        *) if [ -s /run/rgbgui-fand/state ]; then # empty after a clean stop
            echo "warning: a fan helper that was started by hand can still hold fans; reboot to reset them" >&2
        fi ;;
    esac
    # v1.3.0-rc.1's socket unit leaves its file when it stops (#345).
    rm -f /run/rgbgui-fand.sock
fi
rm -f "$fand" "$prefix/lib/systemd/system/rgbgui-fand.service" \
    "$prefix/lib/systemd/system/rgbgui-fand.socket" "$prefix/lib/systemd/user/rgbgui-apply.service"
rmdir "$prefix/lib/rgbgui" 2>/dev/null || true

app=io.github.vb2007.rgbgui
if [ -e "$prefix/bin/rgbgui" ]; then found=1; else found=; fi
rm -f "$prefix/bin/rgbgui" \
    "$prefix/share/applications/$app.desktop" \
    "$prefix/share/icons/hicolor/scalable/apps/$app.svg" \
    "$prefix/share/icons/hicolor/48x48/apps/$app.png" \
    "$prefix/share/doc/rgbgui/LICENSE" \
    "$prefix/share/doc/rgbgui/THIRD-PARTY-LICENSES" \
    "$prefix/share/doc/rgbgui/RUST-LIBRARY-LICENSES.html" \
    "$prefix/share/doc/rgbgui/README.md" \
    "$prefix/lib/udev/rules.d/70-rgbgui.rules" \
    "$prefix/lib/modules-load.d/rgbgui-i2c.conf"
# Drop the folders install.sh made, if empty. Under /usr they belong to the system's packages,
# and so do /usr/local's bin, lib and share; compare the resolved path, symlinks included.
if [ "$real" = /usr ]; then
    rmdir "$prefix/share/doc/rgbgui" 2>/dev/null || true
else
    for d in share/doc/rgbgui share/doc share/applications \
        share/icons/hicolor/48x48/apps share/icons/hicolor/48x48 \
        share/icons/hicolor/scalable/apps share/icons/hicolor/scalable share/icons/hicolor share/icons \
        lib/udev/rules.d lib/udev lib/modules-load.d lib/systemd/system lib/systemd/user lib/systemd; do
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
try systemctl daemon-reload
if [ -z "$other" ]; then
    # a second copy's units, which this one's were hiding
    other=$(unit_program)
    if [ -n "$other" ]; then
        echo "The fan helper of another install, $other, is off now. To turn it on:"
        echo "${sudo}systemctl enable --now $units"
    fi
fi

# Another copy uses the settings also when systemd names no helper of it: v1.2.0 has none, and
# systemd may not be running (#476). This prefix's own program is gone by now.
for copy in /usr/local/bin/rgbgui /usr/bin/rgbgui; do
    if [ -e "$copy" ]; then other=$copy; fi
done

# Under sudo (or doas), ~ is root's home: the settings belong to the user who ran it. What's in
# their folder is removed as that user, so a link planted there can't make root delete
# something else.
user=${SUDO_USER:-${DOAS_USER:-root}}
home=$(getent passwd "$user" | cut -d: -f6)
as_user() { if [ "$user" = root ]; then "$@"; else runuser -u "$user" -- "$@"; fi; }

# Whether the entry $1 starts this prefix's program, also quoted, inside another command or through
# a link. Read as the user, and only the start of a plain file: it's theirs, so it can be anything.
starts_ours() {
    as_user test -f "$1" || return 1
    ours=$(realpath -m -- "$prefix/bin/rgbgui")
    for word in $(as_user head -c 65536 -- "$1" | grep -aE '^(Try)?Exec[[:space:]]*=' |
        grep -aoE '[A-Za-z0-9._/-]+'); do
        case $word in
            /*) if [ "$(realpath -m -- "$word")" = "$ours" ]; then return 0; fi ;;
        esac
    done
    return 1
}
# install.sh --autostart's entry: in ~/.config, and in XDG_CONFIG_HOME when it was passed through
# to the user's own write, inside their home. As root, only from folders that are root's.
remove_entry() {
    entry=$1/autostart/rgbgui-apply.desktop
    [ -e "$entry" ] || [ -L "$entry" ] || return 0
    for d in "$1" "$1/autostart"; do
        if [ "$user" = root ] && [ "$(stat -L -c %u -- "$d" 2>/dev/null)" != 0 ]; then
            echo "warning: $d isn't root's; left $entry" >&2
            return 0
        fi
    done
    if [ -n "$other" ] && ! starts_ours "$entry"; then
        echo "Kept the login autostart $entry for another install: $other"
        return 0
    fi
    if as_user rm -f "$entry"; then
        echo "Removed the login autostart $entry."
        removed=1
    else
        echo "warning: couldn't remove $entry as $user" >&2
    fi
}
# What systemctl --user enable made: with it, a later install would be on by itself (#756). Another
# copy's unit is started by the same link, whichever of our folders it names: with no copy left, it
# goes too (#850). A unit of the user's own stays.
remove_link() {
    wants=$1/systemd/user/graphical-session.target.wants
    link=$wants/rgbgui-apply.service
    if [ "$user" = root ] || [ -n "$other" ] || ! as_user test -L "$link"; then return 0; fi
    unit=lib/systemd/user/rgbgui-apply.service
    case $(as_user realpath -m -- "$link") in
        "$real/$unit" | "$(realpath -m /usr/$unit)" | "$(realpath -m /usr/local/$unit)") ;;
        *) return 0 ;;
    esac
    if as_user rm -f "$link"; then
        as_user rmdir "$wants" 2>/dev/null || true
        echo "Turned off rgbgui-apply.service, which restored your settings at login."
    else
        echo "warning: couldn't remove $link as $user" >&2
    fi
}
removed=
xdg=
if [ -n "$home" ]; then
    # an absolute path only, as in the app, and not ~/.config again, also through a link
    if [ "$user" != root ] && [ -n "${XDG_CONFIG_HOME:-}" ] && [ "${XDG_CONFIG_HOME#/}" != "$XDG_CONFIG_HOME" ] &&
        [ "$(realpath -m -- "$XDG_CONFIG_HOME")" != "$(realpath -m -- "$home/.config")" ]; then
        case $(realpath -ms -- "$XDG_CONFIG_HOME") in
            "$home"/*) xdg=$XDG_CONFIG_HOME ;;
        esac
    fi
    remove_entry "$home/.config"
    remove_link "$home/.config"
    if [ -n "$xdg" ]; then
        remove_entry "$xdg"
        remove_link "$xdg"
    fi
fi
login_with_other() {
    no_unit="On Xfce, MATE and LXQt, which don't start that unit, add this to the autostart programs in the
desktop's own settings instead: rgbgui --apply"
    echo "To restore your settings at login with the other install, $other,"
    # never install.sh over pacman's files
    if pacman -Qqo "$other" >/dev/null 2>&1; then
        echo "run this as yourself: systemctl --user enable rgbgui-apply.service"
        echo "$no_unit"
        return 0
    fi
    # the program's path, or its fan helper's
    dir=${other%/bin/rgbgui}
    run="./install.sh --prefix ${dir%/lib/rgbgui/rgbgui-fand} --autostart"
    # after a plain su, install.sh would set it up for root (#910)
    if [ "$user" = root ]; then run="SUDO_USER=<your user name> $run"; else run="${sudo:-SUDO_USER=$user }$run"; fi
    echo "if it came as a package, run this as yourself: systemctl --user enable rgbgui-apply.service"
    echo "$no_unit"
    echo "If you installed it with install.sh, run this in the folder of its release:"
    echo "$run"
}
if [ -n "$removed" ] && [ -n "$other" ]; then
    echo "It started this copy."
    login_with_other
fi

# The app's settings under the config folder $1.
settings() {
    config=$1/rgbgui
    [ -d "$config" ] || return 0
    seen=1
    if [ -n "$purge" ]; then
        if as_user rm -rf -- "$config"; then
            echo "Deleted your settings in $config."
        else
            # no command: the path can have a space in it (#956)
            echo "warning: couldn't delete $config as $user; if it's really yours, delete that folder as root" >&2
        fi
    elif [ -n "$other" ]; then
        echo "Kept your settings in $config."
    else
        echo "Kept your settings in $config; run with --purge to delete them."
    fi
}
seen=
if [ -n "$purge" ] && [ -n "$other" ]; then
    echo "Kept your settings, the fan curves and the rgbgui group for another install: $other"
else
    if [ -n "$purge" ]; then
        groupdel rgbgui 2>/dev/null || true
        # the helper's curves and state: a reinstall would otherwise bring old curves back
        if [ -d /etc/rgbgui ]; then
            rm -rf /etc/rgbgui /run/rgbgui-fand
            echo "Deleted the fan helper's curves in /etc/rgbgui."
        fi
    fi
    if [ -n "$home" ]; then
        settings "$home/.config"
        if [ -n "$xdg" ]; then settings "$xdg"; fi
    fi
    if [ -n "$purge" ] && [ -z "$seen" ] && [ "$user" != root ]; then
        echo "No settings found${home:+ in $home/.config/rgbgui}. If you set XDG_CONFIG_HOME, delete the rgbgui folder in it yourself."
    fi
fi
if [ -z "$found" ]; then
    echo "There is no RGB GUI in $prefix. If yours is somewhere else, use the --prefix you installed"
    echo "it with."
elif [ -n "$other" ]; then
    echo "RGB GUI is uninstalled from $prefix. Another install is still there: $other"
    if [ "$user" = root ]; then
        echo "The uninstaller doesn't know your user name, so it looked only for root's login autostart."
        echo "If yours, ~/.config/autostart/rgbgui-apply.desktop, started this copy, delete it."
        if [ -z "$removed" ]; then login_with_other; fi
    fi
else
    # copied there by hand, as the README says for some systems: theirs, so only named (#752)
    left=
    for f in /etc/udev/rules.d/70-rgbgui.rules /etc/modules-load.d/rgbgui-i2c.conf; do
        if [ -e "$f" ]; then left="$left $f"; fi
    done
    if [ -n "$left" ]; then
        echo "RGB GUI is uninstalled, but these are still there and count at every boot:$left"
        echo "If you put them there for RGB GUI: ${sudo}rm$left"
    else
        echo "RGB GUI is uninstalled. The device access it gave lasts until a reboot (or a replug, for USB"
        echo "devices), and i2c-dev stays loaded until the next reboot."
    fi
fi
# What this run left behind (#649).
if [ -z "$other" ] && [ -n "$found$purge" ]; then
    if [ "$user" = root ]; then
        echo "The uninstaller doesn't know your user name, so it looked only for root's own settings and"
        echo "login autostart. Yours are in ~/.config/rgbgui and ~/.config/autostart/rgbgui-apply.desktop."
        echo "If you turned on rgbgui-apply.service, a later install turns it on again, unless you run this as"
        echo "yourself: rm ~/.config/systemd/user/graphical-session.target.wants/rgbgui-apply.service"
    fi
    if pgrep -x rgbgui >/dev/null 2>&1; then
        echo "RGB GUI is still running: quit it (in its tray menu, if there is one) or log out. Until then it"
        echo "can save settings again.${purge:+ If it does, run this again with --purge.}"
    fi
fi
