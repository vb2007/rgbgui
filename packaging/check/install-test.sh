#!/bin/sh
# Runs only inside a throwaway container (see "Releases" in the README): install, reinstall,
# uninstall and purge, listing the files each step adds or leaves behind. Needs $PREP and /pkg.
# Ends with an error if anything is wrong, and lists that at the end.
set -eu
trap 'rc=$?; if [ $rc != 0 ]; then echo "== stopped with exit code $rc"; cat /tmp/bad 2>/dev/null || true; fi' EXIT
# a file, because some checks run in a subshell
bad() { echo "BAD: $1" | tee -a /tmp/bad; }
is() { if [ "$2" = "$3" ]; then echo "$1: $2"; else bad "$1: $2 (expected: $3)"; fi; }
snap() { find / -xdev \( -path /proc -o -path /sys -o -path /dev -o -path /tmp -o -path /var/cache -o -path /var/lib/apt -o -path /var/lib/pacman -o -path /var/log -o -path /root \) -prune -o -print 2>/dev/null | sort; }
# Stubs, so nothing here even tries to reach the host kernel or its udev.
mkdir -p /tmp/stub && for c in udevadm modprobe systemctl; do printf "#!/bin/sh\necho stub: %s \"\$*\"\n" $c >/tmp/stub/$c; chmod +x /tmp/stub/$c; done
export PATH="/tmp/stub:$PATH"
useradd -m tester
mkdir -p /home/tester/.config/rgbgui && echo x >/home/tester/.config/rgbgui/calibration.conf
chown -R tester:tester /home/tester/.config # the user's own, as in a real home
mkdir /t && tar xzf /pkg/rgbgui-*-x86_64-linux.tar.gz -C /t && cd /t/rgbgui-*-x86_64-linux
echo "== ldd"; ldd ./rgbgui | sed 's/ (0x[0-9a-f]*)//'
echo "== ldd rgbgui-fand"; ldd ./rgbgui-fand | sed 's/ (0x[0-9a-f]*)//'
echo "== fan helper --restore with no state (nothing to hand back: exits 0 without loading NVML)"
./rgbgui-fand --restore --state /tmp/no-such-state --hwmon /tmp/no-such-hwmon 2>&1 && rc=0 || rc=$?; is "exit code" $rc 0
echo "== fan helper as at boot, no driver and no saved curve: stays up, writes nothing, stops cleanly"
mkdir -p /tmp/fand /tmp/no-hwmon
fand() { # runs the helper for 3 s on /tmp/fand/fans.conf
    ./rgbgui-fand --socket /tmp/fand/sock --state /tmp/fand/state --conf /tmp/fand/fans.conf --hwmon /tmp/no-hwmon 2>/tmp/fand/log &
    pid=$!; sleep 3
    if kill -TERM $pid 2>/dev/null; then echo "still running after 3 s"; else bad "HELPER STOPPED BY ITSELF"; fi
    wait $pid && rc=0 || rc=$?; is "exit code" $rc 0
    cat /tmp/fand/log; if test -e /tmp/fand/state; then bad "A FAN WAS TAKEN"; else echo "no fan taken"; fi
}
fand; if test -e /tmp/fand/fans.conf; then bad "WROTE A CURVES FILE"; else echo "no curves file"; fi
echo "-- with a saved GPU curve: kept until the driver comes"
printf 'nvml@0000:01:00.0/fan0\tnvml@0000:01:00.0/temp\t0\t40:30 60:40\n' >/tmp/fand/fans.conf
saved=$(cat /tmp/fand/fans.conf); fand
if [ "$(cat /tmp/fand/fans.conf)" = "$saved" ]; then echo "curve kept"; else bad "CURVE LOST"; fi
echo "== runtime packages"; sh -c "$PREP" >/tmp/prep.log 2>&1 || { tail -20 /tmp/prep.log; echo "couldn't install the test's own packages (PREP)"; exit 1; }
if ldd ./rgbgui | grep "not found"; then bad "A LIBRARY IS MISSING"; else echo "all libraries found"; fi
echo "== start (no display: expect a platform error, not a loader error)"; RGBGUI_MOCK=1 timeout 10 ./rgbgui >/tmp/out 2>&1 && rc=0 || rc=$?
head -3 /tmp/out; is "exit code" $rc 1 # 101: a panic, 124: it hangs, 127: the loader
snap >/tmp/before
echo "== install (as sudo from tester)"; SUDO_USER=tester ./install.sh >/tmp/install.log 2>&1; cat /tmp/install.log
if grep -q "^stub: systemctl.*enable" /tmp/install.log; then bad "ENABLED A UNIT BY ITSELF"; else echo "no unit enabled by itself"; fi
snap >/tmp/after1
echo "== added by install"; comm -13 /tmp/before /tmp/after1
grep -q "Rust Standard Library" /usr/local/share/doc/rgbgui/RUST-LIBRARY-LICENSES.html && echo "standard library notices: ok" || bad "NOTICES MISSING"
echo "== install again"; ./install.sh >/dev/null 2>&1; snap >/tmp/after2
if cmp -s /tmp/after1 /tmp/after2; then echo "idempotent: same files"; else bad "DIFFERENT after reinstall"; diff /tmp/after1 /tmp/after2 || true; fi
echo "== installed desktop entry"; is "Exec" "$(grep "^Exec=" /usr/local/share/applications/io.github.vb2007.rgbgui.desktop)" "Exec=/usr/local/bin/rgbgui"
echo "== fan helper units (paths point into the prefix)"; grep "^Exec" /usr/local/lib/systemd/system/rgbgui-fand.service
is "of these, from the prefix" "$(grep -c "^Exec[A-Za-z]*=/usr/local/lib/rgbgui/rgbgui-fand" /usr/local/lib/systemd/system/rgbgui-fand.service || true)" 2
grep "^ListenStream=\|^SocketGroup=\|^RemoveOnStop=" /usr/local/lib/systemd/system/rgbgui-fand.socket >/tmp/out || true
cat /tmp/out; is "of these three" "$(wc -l </tmp/out)" 3
if test -x /usr/bin/systemd-analyze; then
    echo "== fan helper units, systemd's own tools (no running systemd: files and links only)"
    # it exits 0 on an unknown key too: only silence is a pass
    out=$(systemd-analyze verify /usr/local/lib/systemd/system/rgbgui-fand.service /usr/local/lib/systemd/system/rgbgui-fand.socket 2>&1) || out="$out rc=$?"
    if [ -z "$out" ]; then echo "verify OK"; else bad "VERIFY FAILED: $out"; fi
    # the command the README gives, less --now
    /usr/bin/systemctl --root=/ enable rgbgui-fand.socket rgbgui-fand.service 2>&1
    find /etc/systemd/system -name 'rgbgui-fand*' | sort
    /usr/bin/systemctl --root=/ disable rgbgui-fand.socket rgbgui-fand.service 2>&1
    test -z "$(find /etc/systemd/system -name 'rgbgui-fand*')" && echo "disabled: no links left" || bad "LINKS LEFT"
    echo "-- the user unit for the login (#756): not on by itself, and the README's command turns it on"
    unit=/usr/local/lib/systemd/user/rgbgui-apply.service
    is "starts" "$(grep ^ExecStart= $unit)" "ExecStart=/usr/local/bin/rgbgui --apply"
    mkdir -p -m 700 /tmp/run; out=$(XDG_RUNTIME_DIR=/tmp/run systemd-analyze --user verify $unit 2>&1) || out="$out rc=$?"
    # Ubuntu 22.04's asks for the system's bus, which a container has not
    case $out in *"connect to system bus"*) echo "verify: not possible here" ;; *) is "verify" "$out" "" ;; esac
    link=/home/tester/.config/systemd/user/graphical-session.target.wants/rgbgui-apply.service
    is "links" "$(find /etc/systemd /home -name 'rgbgui-apply*')" ""
    turn_on() { runuser -u tester -- env HOME=/home/tester SYSTEMD_OFFLINE=1 /usr/bin/systemctl --user enable rgbgui-apply.service 2>&1; }
    turn_on; is "link" "$(readlink $link)" $unit
    echo "-- the installer sees that it's on, asks nothing and leaves it (#842)"
    said() { grep -c "^No login autostart\|^systemctl --user enable\|^Restore your saved" /tmp/out || true; }
    on_text() { grep -A1 "^rgbgui-apply.service restores" /tmp/out | grep "^yourself: systemctl --user disable rgbgui-apply" || bad "DOESN'T SAY IT'S ON"
        grep "^Xfce, MATE and LXQt don't start that unit" /tmp/out || bad "NOT A WORD ABOUT XFCE, MATE AND LXQT"; }
    SUDO_USER=tester ./install.sh >/tmp/out 2>&1; on_text; is "wrong words" "$(said)" 0
    is "the command for Xfce" "$(grep -A1 "To set that up, run:$" /tmp/out | tail -n 1)" "SUDO_USER=tester ./install.sh --autostart"
    SUDO_USER=tester ./install.sh --no-autostart >/tmp/out 2>&1; on_text; is "wrong words, --no-autostart" "$(said)" 0
    SUDO_USER=tester script -qec ./install.sh /dev/null </dev/null | tr -d '\r' >/tmp/out; on_text; is "wrong words, in a terminal" "$(said)" 0
    SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./install.sh >/tmp/out 2>&1; on_text
    SUDO_USER=tester ./install.sh --autostart >/tmp/out 2>&1; on_text; grep "^At login, /home/tester/.config/autostart" /tmp/out || bad "NO WORD ABOUT THE ENTRY"
    printf 'n\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | tr -d '\r' >/tmp/out; on_text; is "asked, as the entry is on too" "$(grep -c "^Restore your saved" /tmp/out || true)" 1
    is "link, untouched" "$(readlink $link)" $unit
    touch /usr/bin/rgbgui; SUDO_USER=tester ./uninstall.sh >/dev/null 2>&1; rm /usr/bin/rgbgui
    is "another copy is there, link" "$(readlink $link)" $unit
    runuser -u tester -- ln -sf /home/tester/mine.service $link; SUDO_USER=tester ./uninstall.sh >/dev/null 2>&1
    is "a unit of the user's own, link" "$(readlink $link)" /home/tester/mine.service
    runuser -u tester -- ln -sf $unit $link; SUDO_USER=tester ./install.sh >/dev/null 2>&1; SUDO_USER=tester ./uninstall.sh 2>&1 | grep "^Turned off rgbgui-apply" || bad "NO WORD THAT IT'S OFF"
    is "links after an uninstall" "$(find /home/tester -name 'rgbgui-apply*' -o -name '*.wants')" ""
    for other in $unit /usr/lib/systemd/user/rgbgui-apply.service; do # turned on with a copy that is gone (#850)
        runuser -u tester -- mkdir -p "${link%/*}"; runuser -u tester -- ln -s $other $link
        SUDO_USER=tester ./uninstall.sh --prefix /usr/local 2>&1 | grep "^Turned off rgbgui-apply" || bad "NOT TURNED OFF: $other"
        if test -L $link; then bad "STILL THERE: $other"; rm $link; fi
    done
    rm -rf /home/tester/.config/systemd /home/tester/.config/autostart; SUDO_USER=tester ./install.sh >/dev/null 2>&1
    # made by these tools, not by the install
    rm -rf /tmp/run /run/systemd/systemd-units-load; rmdir /run/systemd 2>/dev/null || true
fi
echo "== rgbgui group, tester in it"; id -nG tester; id -nG tester | grep -qw rgbgui || bad "TESTER ISN'T IN THE GROUP"
valid() { if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$1" && echo "desktop-file-validate OK" || bad "NOT VALID: $1"; fi; }
valid /usr/local/share/applications/io.github.vb2007.rgbgui.desktop
touch /run/rgbgui-fand.sock # as v1.3.0-rc.1's helper leaves it (#345)
echo "== uninstall (as sudo from tester)"; SUDO_USER=tester ./uninstall.sh 2>&1
snap >/tmp/after3
is "== left behind vs before" "$(comm -3 /tmp/before /tmp/after3)" ""
test -f /home/tester/.config/rgbgui/calibration.conf && echo "settings kept" || bad "SETTINGS GONE without --purge"
getent group rgbgui >/dev/null && echo "rgbgui group kept" || bad "GROUP REMOVED without --purge"
mkdir -p /etc/rgbgui && echo x >/etc/rgbgui/fans.conf  # curves the helper would have saved
echo "== uninstall --purge"; SUDO_USER=tester ./uninstall.sh --purge 2>&1
test -e /etc/rgbgui && bad "FAN CURVES STILL THERE" || echo "fan curves purged"
test -e /home/tester/.config/rgbgui && bad "SETTINGS STILL THERE" || echo "settings purged"
getent group rgbgui >/dev/null && bad "GROUP STILL THERE" || echo "rgbgui group purged"
echo "== --prefix /usr/ (normalised to /usr)"; ./install.sh --prefix /usr/ >/dev/null 2>&1; ls /usr/bin/rgbgui /usr/lib/udev/rules.d/70-rgbgui.rules /usr/lib/modules-load.d/rgbgui-i2c.conf /usr/lib/rgbgui/rgbgui-fand /usr/lib/systemd/system/rgbgui-fand.socket; grep -h "^ExecStart=" /usr/lib/systemd/system/rgbgui-fand.service; ./uninstall.sh --prefix /usr/ >/dev/null 2>&1; snap >/tmp/after4; is "left behind after prefix round, less the system's own folders" "$(comm -3 /tmp/after3 /tmp/after4 | grep -vE '/home/tester/.config|^	/usr/(share/icons(/hicolor(/(48x48|scalable)(/apps)?)?)?|lib/modules-load.d|share/doc)$' || true)" ""
echo "== a user usermod can't add to the group (SUDO_USER=ghost): warns, still installs"
if SUDO_USER=ghost ./install.sh >/tmp/ghost.log 2>&1; then echo "installed"; else bad "INSTALL FAILED rc=$?"; fi
grep "rgbgui group" /tmp/ghost.log || bad "NO WARNING ABOUT THE GROUP"
./uninstall.sh >/dev/null 2>&1
echo "== root with a user's PATH, as after a plain su on Debian: installs, and makes and removes the group"
groupdel rgbgui
if PATH=/tmp/stub:/usr/local/bin:/usr/bin:/bin ./install.sh >/tmp/su.log 2>&1; then echo "installed"; else bad "INSTALL FAILED rc=$?"; tail -3 /tmp/su.log; fi
getent group rgbgui >/dev/null && echo "rgbgui group made" || bad "NO GROUP"
PATH=/tmp/stub:/usr/local/bin:/usr/bin:/bin ./uninstall.sh --purge >/dev/null 2>&1
getent group rgbgui >/dev/null && bad "GROUP STILL THERE" || echo "rgbgui group purged"
echo "== the fan helper's SELinux label (#532)"
real=$(command -v chcon) || real=
./install.sh >/tmp/label.log 2>&1; echo "this system's chcon: ${real:-none}"
label() { # with the stand-in's script: the install goes on, and says the same as above
    printf '#!/bin/sh\n%s\n' "$2" >/tmp/stub/chcon; chmod +x /tmp/stub/chcon
    if ./install.sh >/tmp/out 2>&1 && cmp -s /tmp/label.log /tmp/out; then echo "$1: installed, no word about it"; else bad "INSTALL FAILED OR SAID MORE: $1"; fi
}
# shellcheck disable=SC2016 # the stand-in expands it
label "it works" 'echo "chcon $*" >>/tmp/chcon.log'; cat /tmp/chcon.log
label "it fails" 'echo half; echo "no SELinux" >&2; exit 1'
rm /tmp/stub/chcon; if test -n "$real"; then mv "$real" /tmp/chcon.away; fi
if ./install.sh >/tmp/out 2>&1 && cmp -s /tmp/label.log /tmp/out; then echo "it's missing: installed, no word about it"; else bad "INSTALL FAILED OR SAID MORE: it's missing"; fi
if test -n "$real"; then mv /tmp/chcon.away "$real"; fi
./uninstall.sh >/dev/null 2>&1
echo "== libxkbcommon-x11, which only X11 needs (#536)"
echo "this system: $(ldconfig -p | grep -c 'libxkbcommon-x11.so.0 (libc6,x86-64' || true) found, $(./install.sh 2>&1 | grep -c "libxkbcommon-x11 isn't installed" || true) warning"
xkb() { # with the stand-in's script, and how many warnings to expect
    printf '#!/bin/sh\n%s\n' "$2" >/tmp/stub/ldconfig; chmod +x /tmp/stub/ldconfig
    if ./install.sh >/tmp/out 2>&1; then is "$1: installed, warnings" "$(grep -c "libxkbcommon-x11 isn't installed" /tmp/out || true)" "$3"; else bad "INSTALL FAILED: $1"; fi
}
libc='libc.so.6 (libc6,x86-64) => /lib/libc.so.6'; x11='libxkbcommon-x11.so.0 (libc6'
xkb "it's there" "echo '$libc'; echo '$x11,x86-64) => /lib/libxkbcommon-x11.so.0'" 0
xkb "it's missing" "echo '$libc'" 1; grep -A6 "libxkbcommon-x11 isn't" /tmp/out
xkb "only for 32 bits" "echo '$libc'; echo '$x11) => /lib32/libxkbcommon-x11.so.0'" 1
xkb "an empty list" "echo '0 libs found in cache'" 0
xkb "ldconfig fails" "echo 'no cache' >&2; exit 1" 0
rm /tmp/stub/ldconfig; ./uninstall.sh >/dev/null 2>&1
echo "== /usr/local on a mount of its own, as on openSUSE: read too late at boot (#1031)"
boot() { is "$1: every boot, too late" "$(grep -c "at every boot:$" /tmp/out || true) $(grep -c "too late at boot" /tmp/out || true)" "$2"; }
./install.sh >/tmp/out 2>&1; boot "as it is here" "1 0"
printf '#!/bin/sh\nif [ "$*" = "-c %%d /usr/local" ]; then echo 99999; else exec %s "$@"; fi\n' "$(command -v stat)" >/tmp/stat
chmod +x /tmp/stat; mv /tmp/stat /tmp/stub/stat
./install.sh >/tmp/out 2>&1; boot "another device number" "0 1"
way() { is "$1" "$(tail -n 2 /tmp/out | tr '\n' ';')" "$2"; }
way "root" "SUDO_USER=<your user name> ./install.sh --prefix /usr &&;SUDO_USER=<your user name> ./uninstall.sh;"
is "still sends into a reboot" "$(grep -c "a reboot is surest" /tmp/out || true)" 0
SUDO_USER=tester SUDO_COMMAND=./install.sh ./install.sh >/tmp/out 2>&1; way "sudo" "sudo ./install.sh --prefix /usr &&;sudo ./uninstall.sh;"
echo "-- the printed commands, typed: what restores the settings at login stays (#1046)"
wants=/home/tester/.config/systemd/user/graphical-session.target.wants
runuser -u tester -- mkdir -p $wants; runuser -u tester -- ln -s /usr/local/lib/systemd/user/rgbgui-apply.service $wants/
SUDO_USER=tester ./install.sh --autostart >/tmp/out 2>&1; tail -n 2 /tmp/out >/tmp/typed; cat /tmp/typed; sh -e /tmp/typed >/tmp/out 2>&1 || bad "THEY FAILED"
is "told of the copy in /usr/local" "$(grep -c "it's the one that starts" /tmp/out || true)" 1
is "programs" "$(ls /usr/bin/rgbgui /usr/local/bin/rgbgui 2>/dev/null)" /usr/bin/rgbgui
is "entry" "$(grep ^Exec= /home/tester/.config/autostart/rgbgui-apply.desktop)" "Exec=/usr/bin/rgbgui --apply"
if test -L $wants/rgbgui-apply.service; then echo "the unit is still on"; else bad "THE UNIT IS OFF"; fi
./install.sh --prefix /usr >/tmp/out 2>&1; boot "in /usr" "1 0"; is "alone there, told of another copy" "$(grep -c "it's the one that starts" /tmp/out || true)" 0
SUDO_USER=tester ./uninstall.sh --prefix /usr >/dev/null 2>&1; is "links left" "$(find /home/tester/.config/systemd -name 'rgbgui*' 2>/dev/null)" ""
mv /usr/local /var/usrlocal; ln -s /var/usrlocal /usr/local; ./install.sh >/tmp/out 2>&1; boot "a link into /var" "1 0"
./uninstall.sh >/dev/null 2>&1; rm /usr/local /tmp/stub/stat; mv /var/usrlocal /usr/local
echo "== an app that is still running is the old version (#538)"
app() { # with the stand-in's script, and how often it should say so
    printf '#!/bin/sh\n%s\n' "$2" >/tmp/stub/pgrep; chmod +x /tmp/stub/pgrep
    if ./install.sh >/tmp/out 2>&1; then is "$1: installed, said" "$(grep -c "old version is still running" /tmp/out || true)" "$3"; is "the usual sentence" "$(grep -c "^Start it from your app menu" /tmp/out || true)" $((1 - $3)); else bad "INSTALL FAILED: $1"; fi
}
# shellcheck disable=SC2016 # the stand-in expands it
app "it runs" '[ "$*" = "-x rgbgui" ] && echo 4711' 1; grep -A1 "old version" /tmp/out
app "it doesn't" "exit 1" 0
app "no pgrep" "exit 127" 0
echo "-- and the uninstaller says that it still runs (#649)"
gone() { # with the stand-in's script, how often it should say so, then uninstall.sh's options
    printf '#!/bin/sh\n%s\n' "$2" >/tmp/stub/pgrep; name=$1; want=$3; shift 3
    SUDO_USER=tester ./uninstall.sh "$@" >/tmp/out 2>&1 || bad "UNINSTALL FAILED"
    is "$name: said" "$(grep -c "still running" /tmp/out || true)" "$want"; grep "can save settings" /tmp/out || true
}
gone "it runs" "echo 4711" 1; gone "nothing is left to remove" "echo 4711" 0; gone "the same with --purge" "echo 4711" 1 --purge
./install.sh >/dev/null 2>&1; gone "it doesn't" "exit 1" 0
./install.sh >/dev/null 2>&1; gone "no pgrep" "exit 127" 0
./install.sh >/dev/null 2>&1; ./install.sh --prefix /usr >/dev/null 2>&1; gone "another copy stays" "echo 4711" 0 --prefix /usr
rm /tmp/stub/pgrep; ./uninstall.sh >/dev/null 2>&1
echo "== GTK's icon index in /usr counts as outdated after an install (#649)"
hicolor=/usr/share/icons/hicolor; mkdir -p $hicolor/48x48/apps $hicolor/scalable/apps
touch -d '1 hour ago' $hicolor; touch -d '1 minute ago' $hicolor/icon-theme.cache
./install.sh --prefix /usr >/dev/null 2>&1
if test $hicolor -nt $hicolor/icon-theme.cache; then echo "outdated"; else bad "GTK STILL TRUSTS THE OLD INDEX"; fi
rm $hicolor/icon-theme.cache; ./uninstall.sh --prefix /usr >/dev/null 2>&1
echo "== bad args"; ./install.sh --prefix relative || echo "rc=$?"
echo "== without root: no command that leaves out the options (#956)"
for s in "install --prefix /opt/rgbgui" "uninstall --prefix /opt/rgbgui --purge"; do
    # shellcheck disable=SC2086 # one word each
    runuser -u tester -- ./${s%% *}.sh ${s#* } >/tmp/out 2>&1 && rc=0 || rc=$?
    is "$s" "$rc $(cat /tmp/out)" "1 Run the same command again as root, for example with sudo."
done
echo "== refused prefixes"
for p in / /. /usr/..; do
    for s in install uninstall; do
        if ./$s.sh --prefix "$p" >/dev/null 2>&1; then bad "ACCEPTED: $s --prefix $p"; else echo "refused: $s --prefix $p"; fi
    done
done
mkdir -p /etc/udev/rules.d; echo "== custom prefix /opt/rgbgui"; snap >/tmp/before5
touch /etc/udev/rules.d/70-rgbgui.rules
./install.sh --prefix /opt/rgbgui >/tmp/out 2>&1; grep -A1 "systemd reads only\|udev doesn't read\|^Start it" /tmp/out
if grep "can open the devices\|app menu\|delete it" /tmp/out; then bad "PROMISES TOO MUCH"; else echo "promises no access and no menu entry, and leaves the rules in /etc alone"; fi
SUDO_USER=tester ./install.sh >/tmp/out 2>&1; is "the same rules, installed in /usr/local, warnings" "$(grep -c "delete it" /tmp/out || true)" 1
SUDO_USER=tester SUDO_COMMAND=./uninstall.sh ./uninstall.sh >/tmp/out 2>&1; is "says that they stay" "$(grep "^If you put them" /tmp/out || true)" "If you put them there for RGB GUI: sudo rm /etc/udev/rules.d/70-rgbgui.rules"
if grep "lasts until a reboot" /tmp/out; then bad "SAYS THE ACCESS ENDS"; fi; rm /etc/udev/rules.d/70-rgbgui.rules
./uninstall.sh --prefix /opt/rgbgui >/dev/null 2>&1; snap >/tmp/after5
is "left behind, less the prefix itself" "$(comm -3 /tmp/before5 /tmp/after5 | grep -v '/home/tester/.config\|^	/opt/rgbgui$')" ""
echo "== folders that are links stay links, and new ones are open to everyone (#518)"
mkdir -p /opt/real/bin /opt/linked && echo mine >/opt/real/bin/mine && ln -s /opt/real/bin /opt/linked/bin
mkdir /opt/linked/share && ln -s ../../real /opt/linked/share/icons
mkdir /opt/linked/share/applications && chmod 2775 /opt/linked/share/applications
(umask 077; ./install.sh --prefix /opt/linked >/dev/null 2>&1)
for d in bin share/icons; do if test -L /opt/linked/$d; then echo "$d is still a link"; else bad "LINK REPLACED: $d"; fi; done
if cmp -s rgbgui /opt/real/bin/rgbgui && test -e /opt/real/hicolor/48x48/apps/io.github.vb2007.rgbgui.png; then echo "installed through them"; else bad "NOT INSTALLED THROUGH THEM"; fi
is "rights that were there" "$(stat -c %a /opt/linked/share/applications)" 2775
closed=$(find /opt/linked/ /opt/real/hicolor -type d ! -perm -755 2>/dev/null) || true; if test -z "$closed"; then echo "umask 077: no closed folder"; else bad "CLOSED FOLDERS: $closed"; fi
umask 077; SUDO_USER=tester ./install.sh --prefix /opt/linked --autostart >/dev/null 2>&1; umask 022
# 600, or what runuser sets for the user on this system (644 on Arch, by pam_umask)
(umask 077; runuser -u tester -- touch /home/tester/probe)
is "the user's entry, with umask 077" "$(stat -c %a /home/tester/.config/autostart/rgbgui-apply.desktop)" "$(stat -c %a /home/tester/probe)"
rm /home/tester/probe
SUDO_USER=tester ./uninstall.sh --prefix /opt/linked >/dev/null 2>&1
if test -L /opt/linked/bin && test -e /opt/real/bin/mine && ! test -e /opt/real/bin/rgbgui; then echo "uninstalled through them"; else bad "UNINSTALL BROKE A LINK"; fi
rm -rf /opt/linked /opt/real /home/tester/.config/autostart
echo "== another install's fan helper, its curves and the group stay (#428)"
cp /tmp/stub/systemctl /tmp/stub-systemctl
cat >/tmp/stub/systemctl <<'STUB'
#!/bin/sh
# finds the unit where systemd does, and names its program as systemd does
case $* in
    *ExecStart*) for d in /usr/local/lib /usr/lib; do
        f=$d/systemd/system/rgbgui-fand.service
        if [ -e $f ]; then sed -n 's/^ExecStart=\([^ ]*\).*/{ path=\1 ; argv[]=\1 }/p' $f; exit; fi
    done ;;
    *) echo "stub: systemctl $*" ;;
esac
STUB
helper() { # what the last uninstall did, from its output: $1 to the helper, $2 with the curves, the group and the settings
    if grep -q "systemctl disable" /tmp/out; then did="turned off"; else did="left alone"; fi
    is "helper" "$did" "$1"
    if test -e /etc/rgbgui/fans.conf; then did=kept; else did=gone; fi; is "curves" $did "$2"
    if getent group rgbgui >/dev/null; then did=kept; else did=gone; fi; is "group" $did "$2"
    if test -e /home/tester/.config/rgbgui/scenes.conf; then did=kept; else did=gone; fi; is "settings" $did "$2"
    grep -E "another install|other install|no RGB GUI" /tmp/out || true
}
./install.sh >/dev/null 2>&1; ./install.sh --prefix /opt/rgbgui >/dev/null 2>&1
mkdir -p /etc/rgbgui && echo x >/etc/rgbgui/fans.conf
runuser -u tester -- sh -c 'mkdir -p ~/.config/rgbgui && echo x >~/.config/rgbgui/scenes.conf'
export SUDO_USER=tester
echo "-- a second copy goes"; ./uninstall.sh --prefix /opt/rgbgui --purge >/tmp/out 2>&1; helper "left alone" kept
echo "-- the wrong prefix"; ./uninstall.sh --prefix /usr >/tmp/out 2>&1; helper "left alone" kept
echo "-- moved to /usr, the old copy goes"
./install.sh --prefix /usr >/dev/null 2>&1; ./uninstall.sh --purge >/tmp/out 2>&1; helper "turned off" kept
echo "-- the last one goes"; ./uninstall.sh --prefix /usr --purge >/tmp/out 2>&1; helper "turned off" gone
echo "== --purge keeps the settings for a copy that systemd doesn't name (#476)"
both() { # a copy in each prefix, with settings and curves
    ./install.sh >/dev/null 2>&1; ./install.sh --prefix /usr >/dev/null 2>&1
    mkdir -p /etc/rgbgui && echo x >/etc/rgbgui/fans.conf
    runuser -u tester -- sh -c 'mkdir -p ~/.config/rgbgui && echo x >~/.config/rgbgui/scenes.conf'
}
for p in /usr/local /usr; do
    if [ $p = /usr ]; then q=/usr/local; else q=/usr; fi
    echo "-- one without a helper, as v1.2.0, stays in $p"
    both; rm -r $p/lib/rgbgui $p/lib/systemd/system/rgbgui-fand.*
    ./uninstall.sh --prefix $q --purge >/tmp/out 2>&1; helper "turned off" kept
    ./uninstall.sh --prefix $p --purge >/tmp/out 2>&1; echo "then it goes too:"; helper "turned off" gone
done
mv /tmp/stub-systemctl /tmp/stub/systemctl # names no unit's program, as without a running systemd
for p in /usr/local /usr; do
    if [ $p = /usr ]; then q=/usr/local; else q=/usr; fi
    echo "-- no systemd, the copy in $p stays"
    both; ./uninstall.sh --prefix $q --purge >/tmp/out 2>&1; helper "turned off" kept
    ./uninstall.sh --prefix $p --purge >/tmp/out 2>&1; echo "then it goes too:"; helper "turned off" gone
done
unset SUDO_USER
echo "== login autostart (#257)"
a=/home/tester/.config/autostart/rgbgui-apply.desktop
on() { # says $1 if the entry is there, else $2; the wrong one is in capitals
    if test -e "$a"; then said=$1; else said=$2; fi
    case $said in *[A-Z][A-Z][A-Z]*) bad "$said" ;; *) echo "$said" ;; esac
}
prompt() { grep -ao 'Restore your saved[^]]*]' || echo "(no question)"; }
SUDO_USER=tester ./install.sh >/dev/null 2>&1; on "CREATED WITHOUT ASKING" "no terminal, no flag: off"
SUDO_USER=tester ./install.sh --autostart 2>&1 | grep -A2 "^At login"
is "owner" "$(stat -c %U:%G /home/tester/.config/autostart "$a" | sort -u)" tester:tester
grep -E '^(Try)?Exec=' "$a"
valid "$a"
SUDO_USER=tester ./install.sh >/dev/null 2>&1; on "kept on reinstall" "LOST ON REINSTALL"
SUDO_USER=tester ./install.sh --prefix /usr >/dev/null 2>&1; is "reinstalled under /usr" "$(grep '^Exec=' "$a")" "Exec=/usr/bin/rgbgui --apply"
SUDO_USER=tester ./uninstall.sh --prefix /usr >/dev/null 2>&1; on "LEFT BY UNINSTALL" "removed by uninstall"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
SUDO_USER=tester ./install.sh --no-autostart 2>&1 | grep "login autostart"; on "LEFT BY --no-autostart" "removed by --no-autostart"
SUDO_USER=tester ./install.sh --prefix /opt/rgbgui 2>&1 | grep "login autostart"; ./uninstall.sh --prefix /opt/rgbgui >/dev/null 2>&1
echo "-- two copies: the entry goes with the copy it starts (#478)"
export SUDO_USER=tester
entry() { if test -e "$a"; then grep "^Exec=" "$a"; else echo "no entry"; fi; }
drop() { # $1: the entry's command afterwards, or nothing; then uninstall.sh's options
    want=${1:+Exec=$1}; shift
    ./uninstall.sh "$@" 2>&1 | grep -E "autostart" || true; is "then" "$(entry)" "${want:-no entry}"
}
edit() { runuser -u tester -- sed -i "s|^Exec=.*|Exec=$1|; /^TryExec=/d" "$a"; }
echo "a trial without autostart goes:"
./install.sh --prefix /usr >/dev/null 2>&1; ./install.sh --autostart >/dev/null 2>&1; drop "/usr/local/bin/rgbgui --apply" --prefix /usr
echo "a trial that took the entry over goes:"
./install.sh --prefix /usr >/dev/null 2>&1; drop "" --prefix /usr
echo "edited by hand, for the copy that stays:"
./install.sh --prefix /usr >/dev/null 2>&1; ./install.sh --autostart >/dev/null 2>&1
for exec in '"/usr/local/bin/rgbgui" --apply' 'rgbgui --apply' '/opt/usr/bin/rgbgui --apply' '/usr/bin/rgbgui-mine'; do
    edit "$exec"; drop "$exec" --prefix /usr; install -Dm755 rgbgui /usr/bin/rgbgui
done
echo "edited by hand, for the copy that goes:"
for exec in '"/usr/bin/rgbgui" --apply' 'env A=1 /usr/bin/rgbgui --apply --quiet' "sh -c 'sleep 5; /usr/bin/rgbgui'"; do
    ./install.sh --autostart >/dev/null 2>&1; install -Dm755 rgbgui /usr/bin/rgbgui; edit "$exec"; drop "" --prefix /usr
done
echo "through a link to the copy that goes, then to the one that stays:"
ln -s /usr /tmp/link; ln -s /usr/local /tmp/link2
for l in /tmp/link /tmp/link2; do
    if [ $l = /tmp/link ]; then left=; else left="$l/bin/rgbgui --apply"; fi
    ./install.sh --autostart >/dev/null 2>&1; install -Dm755 rgbgui /usr/bin/rgbgui; edit "$l/bin/rgbgui --apply"; drop "$left" --prefix /usr
done
rm /tmp/link /tmp/link2
echo "/usr/local/bin is a link, and its copy goes:"
mv /usr/local/bin /opt/bin; ln -s /opt/bin /usr/local/bin
./install.sh --prefix /usr >/dev/null 2>&1; ./install.sh --autostart >/dev/null 2>&1; drop ""
rm /usr/local/bin; mv /opt/bin /usr/local/bin
echo "one entry for each copy, the second in XDG_CONFIG_HOME:"
./install.sh --autostart >/dev/null 2>&1; XDG_CONFIG_HOME=/home/tester/xdg ./install.sh --prefix /usr --autostart >/dev/null 2>&1
XDG_CONFIG_HOME=/home/tester/xdg; export XDG_CONFIG_HOME; drop "/usr/local/bin/rgbgui --apply" --prefix /usr; unset XDG_CONFIG_HOME
echo "no Exec=, a named pipe, a huge file:"
# shellcheck disable=SC2016 # the inner sh expands it
for make in 'echo x >"$1"' 'mkfifo "$1"' 'truncate -s 20G "$1"'; do
    rm -f "$a"; runuser -u tester -- sh -c "$make" sh "$a"; install -Dm755 rgbgui /usr/bin/rgbgui
    timeout 20 ./uninstall.sh --prefix /usr 2>&1 | grep autostart || bad "HUNG OR FAILED"
done
rm -f "$a"
echo "the last copy goes, the entry starts a program that is gone:"
./install.sh --autostart >/dev/null 2>&1; edit "/opt/gone/bin/rgbgui --apply"; drop ""
unset SUDO_USER
echo "-- at the prompt (a terminal through script)"
printf 'y\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | prompt; on "y: on" "Y DIDN'T TURN IT ON"
printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | prompt; on "Enter: kept on" "ENTER TURNED IT OFF"
printf 'n\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; on "N LEFT IT ON" "n: off"
printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; on "ENTER TURNED IT ON" "Enter: kept off"
printf 'y\n' | SUDO_USER=tester script -qec './install.sh >/tmp/out 2>&1' /dev/null >/dev/null
prompt </tmp/out; on "ASKED WITH OUTPUT REDIRECTED" "output to a file: not asked, off"
echo "-- turned off in the desktop (Hidden=true)"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
runuser -u tester -- sh -c "echo Hidden=true >>$a"
SUDO_USER=tester ./install.sh 2>&1 | grep "is turned off in your desktop" || bad "DOESN'T SAY THAT IT'S OFF"
grep -q '^Hidden=true$' "$a" && echo "still Hidden=true" || bad "TURNED BACK ON"
printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | prompt
grep -q '^Hidden=true$' "$a" && echo "Enter: still Hidden=true" || bad "ENTER TURNED IT BACK ON"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; grep -q Hidden "$a" && bad "STILL HIDDEN" || echo "--autostart: on again"
rm -f "$a"
echo "-- on, and edited by hand: a reinstall keeps the edit (#649)"
mkdir -p /opt/src/rgbgui; touch /opt/src/rgbgui/rgbgui # a folder and a log file, not another copy (#752)
for exec in "sh -c 'sleep 5; /usr/local/bin/rgbgui --apply'" 'rgbgui --apply' "sh -c 'cd /opt/rgbgui; /usr/local/bin/rgbgui --apply'" \
    "sh -c 'cd /opt/src/rgbgui; rgbgui --apply'" "sh -c 'rgbgui --apply >/opt/src/rgbgui/rgbgui'"; do
    SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; edit "$exec"
    SUDO_USER=tester ./install.sh >/tmp/out 2>&1; is "said to be on" "$(grep -c "^At login" /tmp/out || true)" 1; is "no terminal" "$(entry)" "Exec=$exec"
    printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; is "Enter" "$(entry)" "Exec=$exec"
    printf 'y\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; is "y" "$(entry)" "Exec=$exec"
done
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; is "--autostart" "$(entry)" "Exec=/usr/local/bin/rgbgui --apply"
edit "sh -c 'sleep 5; /usr/bin/rgbgui --apply'"
SUDO_USER=tester ./install.sh 2>&1 | grep "another copy"; is "it ran another copy" "$(entry)" "Exec=/usr/local/bin/rgbgui --apply"
rm -r /opt/src
echo "-- an entry that starts nothing: said, and a yes writes it anew (#752)"
for line in '' '#Exec=rgbgui --apply'; do
    runuser -u tester -- sh -c 'printf "%s\n" "$1" >"$2"' sh "$line" "$a"
    SUDO_USER=tester ./install.sh >/tmp/out 2>&1; grep "starts nothing" /tmp/out || bad "NO WORD ABOUT IT"
    if grep "^At login" /tmp/out; then bad "SAYS IT'S ON"; fi; is "no terminal" "$(cat "$a")" "$line"
    printf 'y\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | prompt; is "y" "$(entry)" "Exec=/usr/local/bin/rgbgui --apply"
done
rm -f "$a"
echo "-- a link planted in the user's folder isn't followed as root"
echo original >/etc/rgbgui-victim
runuser -u tester -- ln -s /etc/rgbgui-victim "$a"
SUDO_USER=tester ./install.sh --autostart 2>&1 | grep -E "warning|autostart"
is "victim" "$(cat /etc/rgbgui-victim)" original
echo "-- nor as plain root with the user's XDG_CONFIG_HOME (su without -)"
XDG_CONFIG_HOME=/home/tester/.config ./install.sh >/dev/null 2>&1
XDG_CONFIG_HOME=/home/tester/.config ./install.sh --autostart 2>&1 | grep "^When root logs in"
XDG_CONFIG_HOME=/home/tester/.config ./uninstall.sh 2>&1 | grep autostart
is "victim" "$(cat /etc/rgbgui-victim)" original; is "link still there" "$(test -L "$a" && echo yes || echo no)" yes
rm -f "$a"
echo "-- nor one at the menu entry or a unit, in a prefix of the user's"
p=/home/tester/.local
runuser -u tester -- mkdir -p $p/share/applications $p/lib/systemd/system
for f in share/applications/io.github.vb2007.rgbgui.desktop lib/systemd/system/rgbgui-fand.service lib/systemd/system/rgbgui-fand.socket; do
    echo original >/etc/rgbgui-victim; chmod 600 /etc/rgbgui-victim
    rm -f $p/$f; runuser -u tester -- ln -s /etc/rgbgui-victim $p/$f
    ./install.sh --prefix $p >/dev/null 2>&1 || bad "INSTALL FAILED"
    is "$f: victim" "$(stat -c %a /etc/rgbgui-victim) $(cat /etc/rgbgui-victim)" "600 original"
    is "$f" "$(stat -c '%F %a' $p/$f)" "regular file 644"
done
echo "-- a link to a folder there: replaced (GNU) or refused (uutils), nothing put into the folder"
mkdir /etc/rgbgui-victimdir2
for f in bin/rgbgui share/applications/io.github.vb2007.rgbgui.desktop lib/systemd/system/rgbgui-fand.service; do
    rm -f $p/$f; ln -s /etc/rgbgui-victimdir2 $p/$f
    ./install.sh --prefix $p >/dev/null 2>&1 || true
    is "$f: put into the folder" "$(ls /etc/rgbgui-victimdir2)" ""
    rm -f $p/$f /etc/rgbgui-victimdir2/*
done
rmdir /etc/rgbgui-victimdir2; ./install.sh --prefix $p >/dev/null 2>&1
echo "-- nor is a fan helper that the user put there run as root (#752)"
runuser -u tester -- sh -c 'mv "$1/rgbgui" "$1/old" && mkdir "$1/rgbgui" && printf "#!/bin/sh\nid -u >>/tmp/ran-as\n" >"$1/rgbgui/rgbgui-fand" && chmod +x "$1/rgbgui/rgbgui-fand"' sh $p/lib
./uninstall.sh --prefix $p >/dev/null 2>&1; if test -e /tmp/ran-as; then bad "RUN AS $(cat /tmp/ran-as)"; else echo "not run"; fi
rm -r $p/lib/old
mkdir -p /run/rgbgui-fand; for state in '' 'a fan'; do
    ./install.sh --prefix $p >/dev/null 2>&1; printf '%s' "$state" >/run/rgbgui-fand/state
    ./uninstall.sh --prefix $p >/tmp/out 2>&1; is "fans held: ${state:-none}, warnings" "$(grep -c "can still hold fans" /tmp/out || true)" "$(printf '%s' "$state" | grep -c . || true)"
done
rm -r /run/rgbgui-fand; ./install.sh --prefix $p >/dev/null 2>&1
echo "-- a failing sed (a full disk) stops the install and leaves the old menu entry"
printf '#!/bin/sh\necho half; exit 4\n' >/tmp/stub/sed; chmod +x /tmp/stub/sed
./install.sh --prefix $p >/dev/null 2>&1 && bad "INSTALL WENT ON" || echo "stopped: rc=$?"
rm /tmp/stub/sed
grep "^Exec=" $p/share/applications/io.github.vb2007.rgbgui.desktop || bad "OLD ENTRY LOST"
./uninstall.sh --prefix $p >/dev/null 2>&1; rm -rf $p /etc/rgbgui-victim
./install.sh --prefix /etc/passwd >/dev/null 2>&1 && bad "INSTALLED INTO A FILE"
ls /tmp/rgbgui-install.* 2>/dev/null && bad "LEFT A TEMPORARY FILE" || echo "no temporary file left, also after a failed install"
echo "-- doas: DOAS_USER"
DOAS_USER=tester ./install.sh --autostart >/dev/null 2>&1; is "owner" "$(stat -c %U:%G "$a")" tester:tester
DOAS_USER=tester ./uninstall.sh 2>&1 | grep autostart
echo "-- XDG_CONFIG_HOME passed through sudo"
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./install.sh --autostart >/dev/null 2>&1
is "owner" "$(stat -c %U:%G /home/tester/xdg/autostart/rgbgui-apply.desktop)" tester:tester
on "ALSO IN ~/.config" "not in ~/.config"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./uninstall.sh 2>&1 | grep autostart
echo "-- uninstall --purge with settings in XDG_CONFIG_HOME (#649)"
runuser -u tester -- mkdir -p /home/tester/.config/rgbgui /home/tester/xdg/rgbgui
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./uninstall.sh --purge 2>&1 | grep settings
ls -d /home/tester/.config/rgbgui /home/tester/xdg/rgbgui 2>/dev/null && bad "SETTINGS STILL THERE" || echo "both gone"
runuser -u tester -- mkdir -p /home/tester/xdg/rgbgui
SUDO_USER=tester ./uninstall.sh --purge 2>&1 | grep settings
if test -d /home/tester/xdg/rgbgui; then echo "not passed on: still there"; else bad "NOT PASSED ON, AND GONE"; fi
echo "a relative one, which the app ignores, and a link to ~/.config:"
runuser -u tester -- mkdir -p /home/tester/rel/rgbgui /home/tester/.config/rgbgui
runuser -u tester -- ln -s .config /home/tester/linked
from=$PWD; cd /home/tester
SUDO_USER=tester XDG_CONFIG_HOME=rel "$from/uninstall.sh" --purge >/dev/null 2>&1
test -d rel/rgbgui && echo "rel/rgbgui is still there" || bad "DELETED A RELATIVE FOLDER"
runuser -u tester -- mkdir -p .config/rgbgui
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/linked "$from/uninstall.sh" >/tmp/out 2>&1; is "kept, times said" "$(grep -c "Kept your settings" /tmp/out || true)" 1
rm -r rel linked; cd "$from"
echo "-- uninstall --purge"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
runuser -u tester -- mkdir -p /home/tester/.config/rgbgui
SUDO_USER=tester ./uninstall.sh --purge 2>&1 | grep -E "autostart|settings"
on "LEFT BY --purge" "removed by --purge"
echo "-- an entry the user can't remove: a warning, and --purge still runs"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
runuser -u tester -- sh -c 'mkdir -p ~/.config/rgbgui && chmod 555 ~/.config/autostart'
if SUDO_USER=tester ./uninstall.sh --purge >/tmp/out 2>&1; then echo "uninstall finished"; else bad "UNINSTALL STOPPED: rc=$?"; fi
grep -E "warning|settings" /tmp/out
runuser -u tester -- chmod 755 /home/tester/.config/autostart; rm -f "$a"
echo "-- --purge removes as the user: a linked ~/.config isn't followed"
useradd -m tester2; mkdir -p /etc/rgbgui-victimdir/rgbgui && echo keep >/etc/rgbgui-victimdir/rgbgui/keep
runuser -u tester2 -- ln -s /etc/rgbgui-victimdir /home/tester2/.config
SUDO_USER=tester2 ./uninstall.sh --purge 2>&1 | grep -E "warning|settings"
is "victim dir" "$(cat /etc/rgbgui-victimdir/rgbgui/keep)" keep
echo "-- as root without sudo: root's own folder"
./install.sh --autostart >/dev/null 2>&1; is "owner" "$(stat -c %U:%G /root/.config/autostart/rgbgui-apply.desktop)" root:root
./uninstall.sh >/dev/null 2>&1; test -e /root/.config/autostart/rgbgui-apply.desktop && bad "LEFT FOR ROOT" || echo "removed for root"
echo "-- as root without sudo, in a terminal: no question, and it says what is left to do (#649)"
printf 'y\n' | script -qec ./install.sh /dev/null | tr -d '\r' >/tmp/out; is "asked" "$(prompt </tmp/out)" "(no question)"
grep -A3 "<your user name>\|doesn't know" /tmp/out
grep "^No login autostart for root" /tmp/out || bad "SAYS THERE IS NONE AT ALL"
grep "^SUDO_USER=.* --autostart$" /tmp/out || bad "THE COMMAND ISN'T ALONE ON ITS LINE" # (#820)
if grep "sudo \|doas " /tmp/out; then bad "SUDO IN A ROOT SHELL"; fi # (#932)
is "in the text of every case" "$(grep -n "sudo [a-z./]" install.sh uninstall.sh | grep -v ":[0-9]*: *#\|Usage: \|pass it on: \|through sudo or doas" || true)" ""
for how in "sudo SUDO_USER=tester SUDO_COMMAND=./install.sh" "doas DOAS_USER=tester"; do
    # shellcheck disable=SC2086 # one word each
    env ${how#* } ./install.sh >/tmp/out 2>&1; is "commands with ${how%% *}" "$(grep -c "^${how%% *} systemctl enable\| run ${how%% *} ./install.sh --autostart" /tmp/out || true)" 2
done
test -e /root/.config/autostart/rgbgui-apply.desktop && bad "SET UP FOR ROOT" || echo "nothing set up for root"
runuser -u tester -- mkdir -p /home/tester/.config/rgbgui
./uninstall.sh --purge >/tmp/out 2>&1; grep -A1 "doesn't know\|No settings" /tmp/out
grep "^yourself: rm .*/graphical-session.target.wants/rgbgui-apply.service" /tmp/out || bad "DOESN'T NAME THE UNIT'S LINK"
if test -d /home/tester/.config/rgbgui; then echo "the user's settings are still there"; else bad "THE USER'S SETTINGS ARE GONE"; fi; rm -r /home/tester/.config/rgbgui
echo "-- the same with another copy left: it names the user's entry, but not the unit's link (#890)"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; ./install.sh --prefix /usr >/dev/null 2>&1
./uninstall.sh >/tmp/out 2>&1; grep -A4 "doesn't know" /tmp/out || bad "DOESN'T SAY WHOSE AUTOSTART IT LOOKED FOR"
grep -q "^If yours, ~/.config/autostart/rgbgui-apply.desktop" /tmp/out || bad "DOESN'T NAME THE USER'S ENTRY"
is "how to restore with the other copy, times said" "$(grep -c "^To restore your settings at login with the other install, /usr/bin/rgbgui" /tmp/out || true)" 1
if grep "wants/rgbgui-apply.service" /tmp/out; then bad "NAMES A LINK THE OTHER COPY CAN USE"; fi
rm -f "$a"; run=$(sed -n "s/^SUDO_USER=<your user name> \(.* --autostart\)$/SUDO_USER=tester \1/p" /tmp/out)
eval "${run:-false}" >/dev/null 2>&1 || bad "NO COMMAND FOR A PLAIN SU, OR IT FAILED: $run"
is "that command's entry" "$(stat -c %U "$a" 2>&1) $(entry)" "tester Exec=/usr/bin/rgbgui --apply"
if test -e /usr/local/bin/rgbgui; then bad "THE COMMAND BROUGHT THE REMOVED COPY BACK"; fi # (#932)
echo "-- the same by sudo, from its root shell, and by doas; and with the other copy from pacman (#932)"
for how in "sudo SUDO_USER=tester SUDO_COMMAND=./uninstall.sh" "SUDO_USER=tester SUDO_USER=tester SUDO_COMMAND=/bin/bash" "doas DOAS_USER=tester"; do
    SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
    # shellcheck disable=SC2086 # one word each
    env ${how#* } ./uninstall.sh >/tmp/out 2>&1; run=$(grep -- "--autostart$" /tmp/out || true); is "its command" "$run" "${how%% *} ./install.sh --prefix /usr --autostart"
done
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; printf '#!/bin/sh\n[ "$*" = "-Qqo /usr/bin/rgbgui" ]\n' >/tmp/stub/pacman; chmod +x /tmp/stub/pacman
SUDO_USER=tester ./uninstall.sh >/tmp/out 2>&1; rm /tmp/stub/pacman; grep "^run this as yourself: systemctl --user enable rgbgui-apply.service" /tmp/out || bad "NO COMMAND FOR THE PACKAGE"
grep "^On Xfce, MATE and LXQt" /tmp/out || bad "NOT A WORD ABOUT XFCE, MATE AND LXQT"
if grep "install.sh --" /tmp/out; then bad "INSTALLS OVER PACMAN'S FILES"; fi
if test -e /root/.config/autostart/rgbgui-apply.desktop; then bad "SET UP FOR ROOT"; fi
./install.sh --autostart >/dev/null 2>&1; ./uninstall.sh >/tmp/out 2>&1
is "root's own entry went too, times said" "$(grep -c "^To restore your settings at login with the other" /tmp/out || true)" 1
./uninstall.sh --prefix /usr >/dev/null 2>&1; rm -f "$a"
echo "-- a link at root's autostart into a user's folder"
rm -rf /root/.config/autostart && runuser -u tester -- mkdir -p /home/tester/.config/autostart
ln -s /home/tester/.config/autostart /root/.config/autostart
./install.sh --autostart 2>&1 | grep warning
on "ROOT WROTE THROUGH THE LINK" "nothing written through the link"
runuser -u tester -- sh -c 'echo x >~/.config/autostart/rgbgui-apply.desktop'
./uninstall.sh 2>&1 | grep warning
on "kept: root removes nothing through the link" "ROOT REMOVED THROUGH THE LINK"
rm -f /root/.config/autostart "$a"
echo "-- XDG_CONFIG_HOME with a space"
SUDO_USER=tester XDG_CONFIG_HOME="/home/tester/my config" ./install.sh --autostart >/dev/null 2>&1
is "owner" "$(stat -c %U "/home/tester/my config/autostart/rgbgui-apply.desktop")" tester
SUDO_USER=tester XDG_CONFIG_HOME="/home/tester/my config" ./uninstall.sh 2>&1 | grep autostart
test -e "/home/tester/my config/autostart/rgbgui-apply.desktop" && bad "LEFT WITH A SPACE" || echo "removed with a space"
mkdir -p "/home/tester/my config/rgbgui/root's"
SUDO_USER=tester SUDO_COMMAND=./uninstall.sh XDG_CONFIG_HOME="/home/tester/my config" ./uninstall.sh --purge >/tmp/out 2>&1
grep "^warning: couldn't delete /home/tester/my config/rgbgui as tester" /tmp/out || bad "DOESN'T NAME THE FOLDER IT COULDN'T DELETE" # (#956)
if grep "rm -" /tmp/out; then bad "A COMMAND THAT DELETES ANOTHER FOLDER"; fi; rm -r "/home/tester/my config/rgbgui"
echo "-- other spellings of off"
for off in 'Hidden = true' "$(printf 'Hidden=true\r')" 'X-MATE-Autostart-enabled=false' ' X-GNOME-Autostart-enabled = false'; do
    SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
    runuser -u tester -- sh -c 'printf "%s\n" "$1" >>"$2"' sh "$off" "$a"
    SUDO_USER=tester ./install.sh >/dev/null 2>&1
    shown=$(printf '%s' "$off" | awk '{gsub(/\r/, "<CR>")} 1')
    if grep -qF -- "$off" "$a"; then echo "kept off: $shown"; else bad "TURNED BACK ON: $shown"; fi
done
rm -f "$a"
echo "-- a folder at the entry's path"
runuser -u tester -- mkdir -p "$a"
SUDO_USER=tester ./install.sh 2>&1 | grep -E "warning|turned off"
rmdir "$a"
echo "-- pam_env's XDG_CONFIG_HOME=/root/.config under sudo"
SUDO_USER=tester XDG_CONFIG_HOME=/root/.config ./install.sh --autostart >/dev/null 2>&1
on "made in the user's ~/.config" "NOT MADE"
test -e /root/.config/autostart/rgbgui-apply.desktop && bad "WRITTEN TO ROOT'S" || echo "nothing in root's"
SUDO_USER=tester XDG_CONFIG_HOME=/root/.config ./uninstall.sh 2>&1 | grep autostart
echo "== result"
if test -e /tmp/bad; then exit 1; fi # the trap lists it
echo "all as expected"
