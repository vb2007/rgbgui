#!/bin/sh
# Installs RGB GUI from the extracted release folder. Safe to run again, for example to upgrade.
set -eu
# A plain su keeps the user's PATH, which on Debian has no sbin: groupadd, modprobe and runuser are there.
PATH=$PATH:/usr/sbin:/sbin

usage() {
    echo "Usage: sudo ./install.sh [--prefix DIR] [--autostart | --no-autostart]"
    echo "Installs everything under DIR (default /usr/local). udev, modules-load.d and systemd"
    echo "read only /usr and /usr/local, so pick one of those for the device rules and the fan"
    echo "helper's units to work. The fan helper (rgbgui-fand) is installed but not enabled."
    echo "--autostart restores your saved device settings at login (rgbgui --apply), through"
    echo "your autostart folder; --no-autostart removes that. Without either it asks in a"
    echo "terminal, if run through sudo or doas, unless rgbgui-apply.service already does it, and"
    echo "otherwise leaves it as it was (off on a first install)."
    echo "--destdir DIR is for making packages: it only puts the files, under DIR, and stops."
}

prefix=/usr/local
autostart=
dest=
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        --destdir) dest=${2:?--destdir needs a directory}; shift 2 ;;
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
case $dest in
    "" | /*) ;;
    *) echo "--destdir must be an absolute path" >&2; exit 2 ;;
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
if [ -z "$dest" ] && [ "$(id -u)" -ne 0 ]; then
    echo "Run the same command again as root, for example with sudo." >&2
    exit 1
fi
cd "$(dirname "$0")"
# For the commands printed below: they run as they stand in the shell this runs from, also in a root
# shell without sudo (#932). In one from sudo -i, SUDO_USER is set too, but SUDO_COMMAND is the shell.
# shortcut: one from doas -s looks like doas itself, which sets nothing else.
case ${SUDO_COMMAND:-} in
    *install.sh*) sudo="sudo " ;;
    *) sudo=${DOAS_USER:+doas } ;;
esac

app=io.github.vb2007.rgbgui
# mkdir, not install's -D and -d (#518): on Ubuntu 26.04 (uutils) -D replaces a folder that is a link
# with an empty one, and -d resets the rights of a folder that exists. New folders are for everyone,
# whatever root's umask; the user's own files, below, follow it again. -T: never into a folder at $to.
put() {
    to=$dest$3
    mkdir -p "${to%/*}" && install -Tm "$1" "$2" "$to" || { echo "couldn't install $to" >&2; exit 1; }
}
umask=$(umask)
umask 022
# Edited texts go through a file of root's: a redirect to the target follows a link there, and
# empties the old file even if sed then fails (#530).
tmp=$(mktemp /tmp/rgbgui-install.XXXXXX)
trap 'rm -f "$tmp"' EXIT
put 755 rgbgui "$prefix/bin/rgbgui"
sed "s|^Exec=.*|Exec=$prefix/bin/rgbgui|" $app.desktop >"$tmp"
put 644 "$tmp" "$prefix/share/applications/$app.desktop"
put 644 rgbgui.svg "$prefix/share/icons/hicolor/scalable/apps/$app.svg"
put 644 rgbgui-48.png "$prefix/share/icons/hicolor/48x48/apps/$app.png"
for f in LICENSE THIRD-PARTY-LICENSES RUST-LIBRARY-LICENSES.html README.md; do
    put 644 "$f" "$prefix/share/doc/rgbgui/$f"
done
# Under lib/, not /etc, which stays the admin's (a file of the same name there wins).
put 644 udev/70-rgbgui.rules "$prefix/lib/udev/rules.d/70-rgbgui.rules"
put 644 udev/rgbgui-i2c.conf "$prefix/lib/modules-load.d/rgbgui-i2c.conf"
# GTK trusts an icon index that isn't older than this folder, and the new icons lie deeper (#649).
touch "$dest$prefix/share/icons/hicolor"

# The root fan helper (#195): installed, not enabled. The app sets its curves over the
# socket, and it controls no fan until one is set; the units run it from this prefix.
put 755 rgbgui-fand "$prefix/lib/rgbgui/rgbgui-fand"
# On Fedora, SELinux keeps a service with lib/'s label from the NVIDIA card (#532). Relabelling the
# whole system undoes this; installing again brings it back. Without SELinux it does nothing.
chcon -h -t bin_t "$dest$prefix/lib/rgbgui/rgbgui-fand" >/dev/null 2>&1 || true
for unit in rgbgui-fand.service rgbgui-fand.socket; do
    sed "s|/usr/lib/rgbgui/rgbgui-fand|$prefix/lib/rgbgui/rgbgui-fand|g" "systemd/$unit" >"$tmp"
    put 644 "$tmp" "$prefix/lib/systemd/system/$unit"
done
# For the login on desktops without XDG autostart (#756): installed, not enabled.
sed "s|/usr/bin/rgbgui|$prefix/bin/rgbgui|g" systemd/rgbgui-apply.service >"$tmp"
put 644 "$tmp" "$prefix/lib/systemd/user/rgbgui-apply.service"
rm -f "$tmp"
trap - EXIT
# The rest is about this system, not about the files (#708).
if [ -n "$dest" ]; then exit 0; fi
umask "$umask"
# The helper's socket is for this group; the user who ran sudo or doas joins it, below.
getent group rgbgui >/dev/null || groupadd --system rgbgui ||
    echo "warning: couldn't make the rgbgui group; to use the fan helper: ${sudo}/usr/sbin/groupadd --system rgbgui" >&2

# These fail inside a container; the files are in place, and a reboot applies them.
try() { "$@" || echo "warning: '$*' failed; reboot to apply the device rules" >&2; }
try modprobe i2c-dev
try udevadm control --reload
try udevadm trigger --subsystem-match=hidraw --subsystem-match=i2c-dev
try systemctl daemon-reload

# The login autostart belongs to the user who ran sudo (or doas), not root, and is written as
# that user, so a link planted in their folder can't make root overwrite another file. Plain
# root (su without -, or no sudo) writes only into root's own ~/.config, never a path from the
# environment: XDG_CONFIG_HOME counts only when the write drops to the user, and only inside
# their home (pam_env can set root's own under plain sudo).
user=${SUDO_USER:-${DOAS_USER:-root}}
# the fan helper's socket group (#195): the user joins it (from their next login)
if [ "$user" != root ]; then
    # a user usermod can't edit (LDAP, SSSD, homed) mustn't stop the install half-way
    usermod -aG rgbgui "$user" ||
        echo "warning: couldn't add $user to the rgbgui group; to use the fan helper: ${sudo}/usr/sbin/usermod -aG rgbgui $user" >&2
fi
home=$(getent passwd "$user" | cut -d: -f6)
config=$home/.config
if [ "$user" != root ] && [ -n "${XDG_CONFIG_HOME:-}" ] && [ "${XDG_CONFIG_HOME#/}" != "$XDG_CONFIG_HOME" ]; then
    case $(realpath -ms -- "$XDG_CONFIG_HOME") in
        "$home"/*) config=$XDG_CONFIG_HOME ;;
    esac
fi
entry=$config/autostart/rgbgui-apply.desktop
as_user() { if [ "$user" = root ]; then "$@"; else runuser -u "$user" -- "$@"; fi; }
# Turned off in the desktop's own settings (KDE and Xfce write Hidden=true, GNOME and MATE
# their Autostart-enabled=false), however it's spaced or line-ended: counts as off.
off_in_desktop() {
    as_user grep -qsE '^[[:space:]]*(Hidden[[:space:]]*=[[:space:]]*true|X-(GNOME|MATE)-Autostart-enabled[[:space:]]*=[[:space:]]*false)[[:space:]]*$' "$entry"
}
# One without an Exec line, as a full disk leaves it, starts nothing (#752).
enabled() {
    as_user test -f "$entry" && ! off_in_desktop &&
        as_user head -c 65536 -- "$entry" | grep -aqE '^[[:space:]]*Exec[[:space:]]*='
}
if [ "$user" != root ] && ! command -v runuser >/dev/null; then
    echo "warning: runuser (util-linux) isn't installed; skipped the login autostart" >&2
    home=
fi
for d in "$config" "$config/autostart"; do
    # -L: a link counts by what it points to, so a link into a user's folder isn't root's
    if [ "$user" = root ] && [ -e "$d" ] && [ "$(stat -L -c %u -- "$d")" != 0 ]; then
        echo "warning: $d isn't root's; skipped the login autostart" >&2
        home=
    fi
done
real=$(realpath -m -- "$prefix")
read_here=
if [ "$real" = "$(realpath -m /usr)" ] || [ "$real" = "$(realpath -m /usr/local)" ]; then read_here=1; fi
# Turned on by the user (#842); any copy's unit is started by that link. Only looked at, never changed.
unit_on=
if [ -n "$home" ] && [ "$user" != root ] && [ -n "$read_here" ]; then
    for d in "$home/.config" "$config"; do
        if as_user test -L "$d/systemd/user/graphical-session.target.wants/rgbgui-apply.service"; then unit_on=1; fi
    done
fi
option=$autostart
if [ -z "$home" ]; then
    autostart=
elif [ -z "$autostart" ] && [ "$user" != root ] && [ -t 0 ] && [ -t 1 ] && { [ -z "$unit_on" ] || enabled; }; then
    if enabled; then choices=Y/n; else choices=y/N; fi
    printf "Restore your saved device settings at login (rgbgui --apply)? [%s] " "$choices"
    read -r answer || answer=
    case $answer in
        [Yy]*) autostart=yes ;;
        [Nn]*) autostart=no ;;
    esac
fi
again="./install.sh --autostart"
if [ "$prefix" != /usr/local ]; then again="./install.sh --prefix $prefix --autostart"; fi
at_login="At login, $entry restores your saved device settings."
group=
if [ "$user" = root ]; then
    # after a plain su, say so instead of promising it to somebody else (#649)
    again="SUDO_USER=<your user name> $again"
    at_login="When root logs in, $entry restores root's saved device settings."
    group="
The installer doesn't know your user name, so it added nobody to the rgbgui group, which the fan
helper needs. To add yourself, run this before you log out:
/usr/sbin/usermod -aG rgbgui <your user name>"
else
    again="${sudo:-SUDO_USER=$user }$again"
fi
if [ -n "$unit_on" ]; then
    others="rgbgui-apply.service restores your saved device settings at login. To turn it off, run this as
yourself: systemctl --user disable rgbgui-apply.service
Xfce, MATE and LXQt don't start that unit: there, only the autostart entry restores them."
elif [ -n "$read_here" ]; then
    others="On desktops that don't run XDG autostart, such as Hyprland without uwsm, run this as yourself:
systemctl --user enable rgbgui-apply.service
Hyprland before 0.57 doesn't start that unit: there, use its own config (the README has the lines)."
else
    others="On desktops that don't run XDG autostart, such as Hyprland without uwsm, let your desktop's
config run this (the README has the lines for Hyprland): $prefix/bin/rgbgui --apply"
fi
at_login="$at_login Desktops that
follow XDG autostart (GNOME, KDE, Xfce, Cinnamon, MATE, LXQt, COSMIC, and Hyprland when started
with uwsm) run it.
$others"
off="No login autostart: run $again to restore saved settings at login."
if [ "$user" = root ]; then
    off="No login autostart for root. Your own, if you have one, stays as it is; to set it up anew:
$again"
fi
off="$off
$others"
if [ -n "$unit_on" ]; then off="$others To set that up, run:
$again"; fi
# The program of another copy in the entry, also inside another command; nothing if it names this one
# too, as the other path can be a folder or a log then. Read as the user, and only its start, as in
# uninstall.sh's starts_ours.
other_copy() {
    ours=$(realpath -m -- "$prefix/bin/rgbgui")
    first=
    for word in $(as_user head -c 65536 -- "$entry" | grep -aE '^(Try)?Exec[[:space:]]*=' |
        grep -aoE '[A-Za-z0-9._/-]+'); do
        case $word in
            /*/rgbgui)
                if [ "$(realpath -m -- "$word")" = "$ours" ]; then return 0; fi
                # a folder or a log file of that name (#752); a program that is gone still counts
                if [ -d "$word" ] || { [ -f "$word" ] && [ ! -x "$word" ]; }; then continue; fi
                first=${first:-$word} ;;
        esac
    done
    echo "$first"
}
# Without an option, an entry that's on stays as it is, with what the user changed in it, unless it
# starts another copy (#649). One turned off in the desktop is left alone too.
if [ -z "$option" ] && [ "$autostart" != no ] && [ -n "$home" ] && enabled; then
    other=$(other_copy)
    if [ -n "$other" ]; then
        autostart=yes
        at_login="The login autostart ran another copy, $other. It was written anew for this one.
$at_login"
    else
        autostart=keep
    fi
fi
case $autostart in
    keep) login=$at_login ;;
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
            login=$at_login
        else
            echo "warning: couldn't write $entry as $user; no login autostart" >&2
            login=$off
        fi ;;
    no)
        as_user rm -f "$entry" || echo "warning: couldn't remove $entry as $user" >&2
        login=$off ;;
    *) if [ -z "$home" ] || [ ! -e "$entry" ]; then
        login=$off
    elif [ -d "$entry" ]; then
        echo "warning: $entry is a folder, not an autostart entry; left as it is" >&2
        login=$off
    elif off_in_desktop; then
        login="The login autostart $entry is turned off in your desktop's settings; kept as it is.${unit_on:+
$others}"
    else
        echo "warning: $entry can't be read as $user, or starts nothing; left as it is" >&2
        login=$off
    fi ;;
esac

# A running fan helper is still the old program: restart it, last of all (#353). Stopping hands
# its fans back, and the new one takes the saved curves again. But after an NVIDIA driver update
# the new one can't reach the GPU until a reboot, while the old one still can through the library
# it has loaded, now deleted: leave that one running, also when it isn't clear.
# With pipefail, the grep -q on the maps could miss a match (the printf's SIGPIPE): don't set it.
unit() { systemctl show -p "$1" --value "rgbgui-fand.$2" 2>/dev/null || true; }
units="rgbgui-fand.socket rgbgui-fand.service"
beside="It doesn't start while CoolerControl's or fancontrol's service runs."
# openSUSE mounts /usr/local by itself, after systemd and udev have read their folders at boot (#1031).
# Not where it's a link into /var: /usr is read-only there, and the README has another way.
late=
if [ "$real" = /usr/local ] && [ "$(stat -c %d /usr/local)" != "$(stat -c %d /usr)" ]; then late=1; fi
if [ -n "$late" ]; then
    fand="The fan helper (for NVIDIA graphics cards only) is installed but off."
elif [ -n "$read_here" ]; then
    fand="The fan helper (for NVIDIA graphics cards only) is installed but off; to turn it on, now and at every boot:
${sudo}systemctl enable --now $units
$beside"
else
    fand="The fan helper can't run from $prefix: systemd reads only /usr and /usr/local."
fi
case $(unit ActiveState service) in
    active | activating | reloading)
        pid=$(unit MainPID service)
        exe=$(readlink "/proc/$pid/exe" 2>/dev/null) || exe=
        maps=$(cat "/proc/$pid/maps" 2>/dev/null) || maps=
        if [ -z "$exe" ] || [ -z "$maps" ]; then
            fand="The fan helper is on, but the installer couldn't check it, so it wasn't restarted. Reboot
to start the new version."
        elif [ "${exe% (deleted)}" != "$(realpath -m -- "$prefix/lib/rgbgui/rgbgui-fand")" ]; then
            fand="The fan helper that is running belongs to another install and was left alone:
${exe% (deleted)}"
        elif printf '%s\n' "$maps" | grep -q 'libnvidia-ml.*(deleted)$'; then
            fand="The fan helper is on, but wasn't restarted: the NVIDIA driver was updated since it started.
Reboot to start the new version. Until then the old one keeps your fan curves running."
        elif systemctl try-restart rgbgui-fand.service; then
            fand="The fan helper is on and was restarted, so the new version is running. Fans with a curve
run at full speed for a few seconds first."
        else
            fand="The fan helper is on, but its new version didn't start. Your fans should be on automatic; if
one stays loud or the PC gets hot, reboot. To see why it didn't start:
${sudo}journalctl -b -u rgbgui-fand.service"
        fi ;;
    # its socket may be stopping too, still "active" until then
    deactivating) [ -z "$read_here" ] || fand="The fan helper is stopping. The next time it starts, it's the new version." ;;
    *) if [ -z "$read_here" ]; then
        : # what systemd knows is another install's helper
    elif [ "$(unit ActiveState socket)" = active ]; then
        fand="The fan helper isn't running; the new version starts when the app next asks for it."
    elif [ "$(unit UnitFileState service)" = enabled ] || [ "$(unit UnitFileState socket)" = enabled ]; then
        fand="The fan helper is stopped$([ -n "$late" ] || echo ", but turned on for the next boot"). To start it now:
${sudo}systemctl start $units
$beside"
    fi ;;
esac

if [ -n "$read_here" ]; then
    for f in /etc/udev/rules.d/70-rgbgui.rules /etc/modules-load.d/rgbgui-i2c.conf; do
        if [ -e "$f" ]; then
            echo "warning: $f overrides the installed copy. If you put it there because devices showed" >&2
            echo "\"No permission\", copy this release's file over it; otherwise delete it." >&2
        fi
    done
    next="Next: log out and back in, or reboot, so your user can open the devices. Access goes
to the user logged in at the seat (logind's uaccess), and access set by other software,
such as OpenRGB's rules, stays until the device node is recreated: a reboot is surest."
    if [ -n "$late" ]; then next="Next: do what the warning below says."; fi
    next="$next
Note: the I2C rule gives the logged-in user the whole chipset SMBus, including the
RAM sticks' SPD EEPROMs, as the README explains."
    run="from your app menu, or run: rgbgui"
else
    next="Next: udev doesn't read the device rules in $prefix. Unless they are already installed
somewhere else, copy them to /etc as the README's \"Device permissions\" describes, then reboot."
    run="with: $prefix/bin/rgbgui"
fi

# A start only brings the running app's window forward, so the old version would show again (#538).
start="Start it $run"
if pgrep -x rgbgui >/dev/null 2>&1; then
    start="The old version is still running: quit it (in its tray menu, if there is one) or log out.
Then start RGB GUI $run"
fi

cat <<MSG

RGB GUI is installed in $prefix/bin/rgbgui.
$next
$start
$login
$fand$group
MSG
# The app loads this one itself, so ldd doesn't show it, and Xfce and MATE often come without it (#536).
# No ldconfig, or a list without even libc: nobody knows, so not a word.
case $(ldconfig -p 2>/dev/null || true) in
    *"libxkbcommon-x11.so.0 (libc6,x86-64"*) ;;
    *"libc.so.6 (libc6,x86-64"*) cat >&2 <<MSG ;;

warning: libxkbcommon-x11 isn't installed. In an X11 session RGB GUI doesn't open without it;
on Wayland it isn't needed. To install it:
  Debian, Ubuntu: ${sudo}apt install libxkbcommon-x11-0
  Fedora:         ${sudo}dnf install libxkbcommon-x11
  Arch:           ${sudo}pacman -S libxkbcommon-x11
  openSUSE:       ${sudo}zypper install libxkbcommon-x11-0
MSG
esac
as="${sudo:-SUDO_USER=$user }"
if [ "$user" = root ]; then as="SUDO_USER=<your user name> "; fi
if [ -n "$late" ]; then
    # In this order uninstall.sh sees the other copy, and keeps what restores the settings at login (#1046).
    # `&&`: pasted together, the first one's question would take the second line as its answer (#1079).
    way="Install RGB GUI in /usr as well, then remove this copy:
${as}./install.sh --prefix /usr &&
${as}./uninstall.sh"
    # openSUSE MicroOS and Kalpa: root can't write there either
    if [ ! -w /usr ]; then
        way="For the devices, copy the two rule files to /etc, then reboot: see \"Device permissions\" in the
README."
    fi
    cat >&2 <<MSG

warning: this system (openSUSE, for example) mounts /usr/local too late at boot. After a reboot,
devices can be missing and the fan helper doesn't run.
$way
MSG
fi
if [ "$real" = /usr ] && [ -e /usr/local/bin/rgbgui ] &&
    [ "$(realpath /usr/local/bin/rgbgui)" != "$(realpath /usr/bin/rgbgui)" ]; then
    cat >&2 <<MSG

warning: another copy of RGB GUI is in /usr/local, and it's the one that starts, with its own
device rules and fan helper. To use the one in /usr, remove the other:
${as}./uninstall.sh
MSG
fi
