#!/bin/sh
# Runs only inside a throwaway container (see "Releases" in the README): install, reinstall,
# uninstall and purge, listing the files each step adds or leaves behind. Needs $PREP and /pkg.
set -eu
snap() { find / -xdev \( -path /proc -o -path /sys -o -path /dev -o -path /tmp -o -path /var/cache -o -path /var/lib/apt -o -path /var/lib/pacman -o -path /var/log -o -path /root \) -prune -o -print 2>/dev/null | sort; }
# Stubs, so nothing here even tries to reach the host kernel or its udev.
mkdir -p /tmp/stub && for c in udevadm modprobe; do printf "#!/bin/sh\necho stub: %s \"\$*\"\n" $c >/tmp/stub/$c; chmod +x /tmp/stub/$c; done
export PATH="/tmp/stub:$PATH"
useradd -m tester
mkdir -p /home/tester/.config/rgbgui && echo x >/home/tester/.config/rgbgui/calibration.conf
mkdir /t && tar xzf /pkg/rgbgui-*-x86_64-linux.tar.gz -C /t && cd /t/rgbgui-*-x86_64-linux
echo "== ldd"; ldd ./rgbgui | sed 's/ (0x[0-9a-f]*)//'
echo "== runtime packages"; sh -c "$PREP" >/dev/null 2>&1; ldd ./rgbgui | grep "not found" || echo "all libraries found"
echo "== start (no display: expect a platform error, not a loader error)"; RGBGUI_MOCK=1 timeout 10 ./rgbgui 2>&1 | head -3 || true
snap >/tmp/before
echo "== install"; ./install.sh 2>&1
snap >/tmp/after1
echo "== added by install"; comm -13 /tmp/before /tmp/after1
echo "== install again"; ./install.sh >/dev/null 2>&1; snap >/tmp/after2
if cmp -s /tmp/after1 /tmp/after2; then echo "idempotent: same files"; else echo "DIFFERENT after reinstall"; diff /tmp/after1 /tmp/after2 || true; fi
echo "== installed desktop entry"; cat /usr/local/share/applications/io.github.vb2007.rgbgui.desktop | grep Exec
command -v desktop-file-validate >/dev/null && desktop-file-validate /usr/local/share/applications/io.github.vb2007.rgbgui.desktop && echo desktop-file-validate OK
echo "== uninstall (as sudo from tester)"; SUDO_USER=tester ./uninstall.sh 2>&1
snap >/tmp/after3
echo "== left behind vs before"; comm -3 /tmp/before /tmp/after3
test -f /home/tester/.config/rgbgui/calibration.conf && echo "settings kept"
echo "== uninstall --purge"; SUDO_USER=tester ./uninstall.sh --purge 2>&1
test -e /home/tester/.config/rgbgui && echo "SETTINGS STILL THERE" || echo "settings purged"
echo "== --prefix /usr/ (normalised to /usr)"; ./install.sh --prefix /usr/ >/dev/null 2>&1; ls /usr/bin/rgbgui /usr/lib/udev/rules.d/70-rgbgui.rules /usr/lib/modules-load.d/rgbgui-i2c.conf; ./uninstall.sh --prefix /usr/ >/dev/null 2>&1; snap >/tmp/after4; echo "left behind after prefix round:"; comm -3 /tmp/after3 /tmp/after4 | grep -v '/home/tester/.config' || true
echo "== bad args"; ./install.sh --prefix relative || echo "rc=$?"
echo "== refused prefixes"
for p in / /. /usr/..; do
    for s in install uninstall; do
        if ./$s.sh --prefix "$p" >/dev/null 2>&1; then echo "ACCEPTED: $s --prefix $p"; else echo "refused: $s --prefix $p"; fi
    done
done
echo "== custom prefix /opt/rgbgui"; snap >/tmp/before5
./install.sh --prefix /opt/rgbgui >/dev/null 2>&1; ./uninstall.sh --prefix /opt/rgbgui >/dev/null 2>&1; snap >/tmp/after5
echo "left behind:"; comm -3 /tmp/before5 /tmp/after5 | grep -v '/home/tester/.config' || true
echo "== login autostart (#257)"
a=/home/tester/.config/autostart/rgbgui-apply.desktop
chown -R tester:tester /home/tester/.config # as a real home has it (the setup above made it as root)
on() { if test -e "$a"; then echo "$1"; else echo "$2"; fi; }
SUDO_USER=tester ./install.sh >/dev/null 2>&1; on "CREATED WITHOUT ASKING" "no terminal, no flag: off"
SUDO_USER=tester ./install.sh --autostart 2>&1 | tail -4
stat -c '%U:%G %a %n' /home/tester/.config/autostart "$a"
grep Exec "$a"
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$a" && echo "desktop-file-validate OK"; fi
SUDO_USER=tester ./install.sh >/dev/null 2>&1; on "kept on reinstall" "LOST ON REINSTALL"
SUDO_USER=tester ./install.sh --prefix /usr >/dev/null 2>&1; echo "reinstalled under /usr: $(grep Exec "$a")"
SUDO_USER=tester ./uninstall.sh --prefix /usr >/dev/null 2>&1; on "LEFT BY UNINSTALL" "removed by uninstall"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
SUDO_USER=tester ./install.sh --no-autostart 2>&1 | tail -1; on "LEFT BY --no-autostart" "removed by --no-autostart"
echo "-- at the prompt (a terminal through script)"
printf 'y\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | grep -ao 'Restore your saved[^]]*]'
on "y: on" "Y DIDN'T TURN IT ON"
printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null | grep -ao 'Restore your saved[^]]*]'
on "Enter: kept on" "ENTER TURNED IT OFF"
printf 'n\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; on "N LEFT IT ON" "n: off"
printf '\n' | SUDO_USER=tester script -qec ./install.sh /dev/null >/dev/null; on "ENTER TURNED IT ON" "Enter: kept off"
echo "-- a link planted in the user's folder isn't followed as root"
echo original >/etc/rgbgui-victim
runuser -u tester -- ln -s /etc/rgbgui-victim "$a"
SUDO_USER=tester ./install.sh --autostart 2>&1 | grep -E "warning|autostart"
echo "victim: $(cat /etc/rgbgui-victim)"
rm -f "$a" /etc/rgbgui-victim
echo "-- XDG_CONFIG_HOME"
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./install.sh --autostart >/dev/null 2>&1
stat -c '%U:%G %n' /home/tester/xdg/autostart/rgbgui-apply.desktop
on "ALSO IN ~/.config" "not in ~/.config"
SUDO_USER=tester XDG_CONFIG_HOME=/home/tester/xdg ./uninstall.sh 2>&1 | grep autostart
test -e /home/tester/xdg/autostart/rgbgui-apply.desktop && echo "LEFT IN XDG_CONFIG_HOME" || echo "removed from XDG_CONFIG_HOME"
echo "-- uninstall --purge"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1
SUDO_USER=tester ./uninstall.sh --purge 2>&1 | grep -E "autostart|settings"
on "LEFT BY --purge" "removed by --purge"
echo "-- as root without sudo: root's own folder"
./install.sh --autostart >/dev/null 2>&1; stat -c '%U:%G %a %n' /root/.config/autostart/rgbgui-apply.desktop
./uninstall.sh >/dev/null 2>&1; test -e /root/.config/autostart/rgbgui-apply.desktop && echo "LEFT FOR ROOT" || echo "removed for root"
