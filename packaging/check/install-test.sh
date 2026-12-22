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
