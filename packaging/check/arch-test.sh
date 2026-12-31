#!/bin/sh
# Runs only inside a throwaway archlinux:base-devel container (see "Releases" in the README): installs,
# upgrades and removes the Arch package. Needs /dist with both packages, and /arch (packaging/arch).
# Ends with an error if anything is wrong, and lists that at the end.
set -eu
bad() { echo "BAD: $1" | tee -a /tmp/bad; }
# only a failure shows what it said
quiet() { "$@" >/tmp/quiet 2>&1 || { cat /tmp/quiet; bad "FAILED: $*"; exit 1; }; }
is() { if [ "$2" = "$3" ]; then echo "$1: $2"; else bad "$1: $2 (expected: $3)"; fi; }
# without the caches that desktop-file-utils writes, and what systemctl leaves without a running systemd
snap() { find / -xdev \( -name mimeinfo.cache -o -name intent.cache -o -path /run/systemd -o -path /proc -o -path /sys -o -path /dev -o -path /tmp -o -path /var/cache -o -path /var/lib/pacman -o -path /var/log -o -path /root \) -prune -o -print 2>/dev/null | sort; }
for pkg in /dist/rgbgui-*.pkg.tar.zst; do :; done
# The image leaves out /usr/share/doc and more, which a real system has.
sed -i '/^NoExtract/d' /etc/pacman.conf
quiet pacman -Syu --noconfirm --needed namcap desktop-file-utils
echo "== the package"; pacman -Qip "$pkg"
# shellcheck disable=SC2046 # one word each
quiet pacman -S --noconfirm --needed --asdeps $(bsdtar -xOf "$pkg" .PKGINFO | sed -n 's/^depend = //p')
echo "== namcap"; namcap "$pkg" >/tmp/namcap 2>&1 || true; cat /tmp/namcap
if grep -q " E: " /tmp/namcap; then bad "NAMCAP FOUND AN ERROR"; fi
mkdir /tmp/old /tmp/t && PKGREL=0.1 OUT=/tmp/old sh /arch/build-package.sh >/tmp/old.log 2>&1 || { bad "NO OLDER PACKAGE"; cat /tmp/old.log; }
tar xzf /dist/rgbgui-*-x86_64-linux.tar.gz -C /tmp/t && cd /tmp/t/rgbgui-*-x86_64-linux
useradd -m tester
# Notes what systemd is asked and whether the helper's program is still there, then asks the real one.
cat >/usr/local/bin/systemctl <<'STUB'
#!/bin/sh
echo "$* (program there: $([ -e /usr/lib/rgbgui/rgbgui-fand ] && echo yes || echo no))" >>/tmp/systemctl.log
# no systemd runs here: the helper counts as running when the test says so
if [ "$1" = is-active ]; then [ -e /tmp/active ]; exit; fi
exec /usr/bin/systemctl "$@"
STUB
# The scripts' own calls never try to reach the host's kernel or its udev.
for c in udevadm modprobe; do printf '#!/bin/sh\n' >/usr/local/bin/$c; done
chmod +x /usr/local/bin/systemctl /usr/local/bin/udevadm /usr/local/bin/modprobe
snap >/tmp/before

echo "== the checksum, and --destdir as an ordinary user: the files, and nothing else"
(cd /dist && sha256sum -c SHA256SUMS-arch) || bad "CHECKSUM"
runuser -u tester -- ./install.sh --prefix /usr --destdir /tmp/tester 2>&1 || bad "--destdir FAILED"
is "outside of it" "$(snap | comm -3 /tmp/before -)" ""
is "wrong paths" "$(grep -rlF /tmp/tester /tmp/tester || true)" ""

echo "== a copy from install.sh --prefix /usr: pacman refuses to write over it"
./install.sh --prefix /usr >/dev/null 2>&1; snap >/tmp/script
if pacman -U --noconfirm "$pkg" >/tmp/out 2>&1; then bad "INSTALLED OVER IT"; else grep -m 2 "exists in filesystem" /tmp/out || bad "ANOTHER ERROR: $(cat /tmp/out)"; fi
./uninstall.sh --prefix /usr --purge >/dev/null 2>&1
is "left by the script" "$(snap | comm -3 /tmp/before -)" ""

echo "== install, an older pkgrel"
: >/tmp/systemctl.log
pacman -U --noconfirm /tmp/old/*.pkg.tar.zst >/tmp/out 2>&1 || bad "INSTALL FAILED"
cat /tmp/out
# "$1" comes before "$2" in what it said, also where a line ends inside one of them (#871)
order() { if tr '\n' ' ' </tmp/out | grep -qi "$1.*$2"; then echo "$1, then $2"; else bad "NOT IN THIS ORDER: $1, $2"; fi; }
if grep "sudo\|doas" /tmp/out; then bad "SUDO IN A ROOT SHELL"; fi # (#932)
order "systemctl --user enable" "On Xfce, MATE and LXQt.* rgbgui --apply"
order "run this as root:" usermod; order usermod "log out"; is "times it says to log out" "$(tr '\n' ' ' </tmp/out | grep -oi "log out" | wc -l)" 1
if grep -q enable /tmp/systemctl.log; then bad "ENABLED A UNIT BY ITSELF"; else echo "no unit enabled by itself"; fi
snap >/tmp/package
echo "-- against install.sh --prefix /usr: only the group's file, and the licences in Arch's folder"
comm -3 /tmp/script /tmp/package | tee /tmp/difference
is "files that differ" "$(tr -d '\t' </tmp/difference | sort | tr '\n' ' ')" "/usr/lib/sysusers.d/rgbgui.conf /usr/share/doc/rgbgui/LICENSE /usr/share/doc/rgbgui/RUST-LIBRARY-LICENSES.html /usr/share/doc/rgbgui/THIRD-PARTY-LICENSES /usr/share/licenses/rgbgui /usr/share/licenses/rgbgui/LICENSE /usr/share/licenses/rgbgui/RUST-LIBRARY-LICENSES.html /usr/share/licenses/rgbgui/THIRD-PARTY-LICENSES "
getent group rgbgui || bad "NO GROUP"
for f in rgbgui:/usr/bin/rgbgui rgbgui-fand:/usr/lib/rgbgui/rgbgui-fand; do
    if cmp "${f%%:*}" "${f#*:}"; then echo "${f#*:}: the release's own program"; else bad "ANOTHER PROGRAM: ${f#*:}"; fi
done
if [ -z "$(find $(pacman -Qlq rgbgui) -maxdepth 0 \( ! -user root -o ! -group root -o -perm /022 \) ! -type l)" ]; then echo "all root's, nobody else can write"; else bad "WRONG OWNER OR RIGHTS"; fi
is "Exec" "$(grep "^Exec=" /usr/share/applications/io.github.vb2007.rgbgui.desktop)" "Exec=/usr/bin/rgbgui"
desktop-file-validate /usr/share/applications/io.github.vb2007.rgbgui.desktop || bad "MENU ENTRY"
units="rgbgui-fand.socket rgbgui-fand.service"
out=$(cd /usr/lib/systemd/system && systemd-analyze verify $units 2>&1) || out="$out rc=$?"
is "systemd-analyze verify" "$out" ""
echo "-- the user unit for the login (#756)"
is "starts" "$(grep ^ExecStart= /usr/lib/systemd/user/rgbgui-apply.service)" "ExecStart=/usr/bin/rgbgui --apply"
mkdir -p -m 700 /tmp/run; out=$(XDG_RUNTIME_DIR=/tmp/run systemd-analyze --user verify /usr/lib/systemd/user/rgbgui-apply.service 2>&1) || out="$out rc=$?"
is "verify" "$out" ""
is "links" "$(find /etc/systemd /home -name 'rgbgui-apply*')" ""
runuser -u tester -- env HOME=/home/tester SYSTEMD_OFFLINE=1 /usr/bin/systemctl --user enable rgbgui-apply.service 2>&1 || bad "THE COMMAND FAILS"

echo "== libraries: those it's linked with, and those it loads itself"
if ldd /usr/bin/rgbgui /usr/lib/rgbgui/rgbgui-fand | grep "not found"; then bad "A LIBRARY IS MISSING"; fi
ldconfig -p >/tmp/libs
for lib in $(grep -aoE 'lib[A-Za-z0-9_+-]+\.so\.[0-9]+' /usr/bin/rgbgui | sort -u); do
    case $lib in libnvidia-ml.so.1) continue ;; esac # optional
    if grep -qF "$lib (libc6,x86-64" /tmp/libs; then echo "$lib"; else bad "NOT IN THE DEPENDENCIES: $lib"; fi
done
echo "-- start (no display: a platform error, not a loader error)"
RGBGUI_MOCK=1 timeout 10 runuser -u tester -- /usr/bin/rgbgui >/tmp/out 2>&1 && rc=0 || rc=$?
head -3 /tmp/out; is "exit code" $rc 1 # 101: a panic, 124: it hangs, 127: the loader

echo "== upgrade, with the fan helper turned on"
/usr/bin/systemctl enable $units 2>&1
find /etc/systemd/system -name 'rgbgui-fand*' | sort >/tmp/links; is "links" "$(wc -l </tmp/links)" 2
touch /tmp/active
pacman -U --noconfirm "$pkg" >/tmp/out 2>&1 || bad "UPGRADE FAILED"
cat /tmp/out; grep -q "^The fan helper keeps running as the old version" /tmp/out || bad "NO WORD ABOUT THE OLD HELPER"
is "installed" "$(pacman -Q rgbgui)" "rgbgui $(bsdtar -xOf "$pkg" .PKGINFO | sed -n 's/^pkgver = //p')"
is "links kept" "$(find /etc/systemd/system -name 'rgbgui-fand*' | sort)" "$(cat /tmp/links)"
is "altered files" "$(pacman -Qkk rgbgui 2>&1 | grep -v ' 0 altered files')" ""

echo "== remove"
: >/tmp/systemctl.log
pacman -R --noconfirm rgbgui >/tmp/out 2>&1 || bad "REMOVE FAILED"
cat /tmp/out
grep fand /tmp/systemctl.log || true
grep -q '^stop .*program there: yes' /tmp/systemctl.log || bad "THE HELPER WASN'T STOPPED BEFORE ITS PROGRAM WENT"
echo "-- the user unit, turned on before: the command it names removes the link"
link=/home/tester/.config/systemd/user/graphical-session.target.wants/rgbgui-apply.service
test -L $link || bad "IT WASN'T ON"
runuser -u tester -- env HOME=/home/tester sh -c "$(sed -n 's/^yourself: //p' /tmp/out)" || bad "THE COMMAND FAILS"
if test -L $link; then bad "THE LINK IS STILL THERE"; fi; rm -rf /home/tester/.config
is "left behind" "$(snap | comm -3 /tmp/before -)" ""
getent group rgbgui >/dev/null && echo "rgbgui group kept, as it says"

echo "== with the rules in /etc, copied there by hand (#850)"
rules=/etc/udev/rules.d/70-rgbgui.rules; touch $rules
for step in "-U $pkg" "-U $pkg" "-R rgbgui"; do # the second one runs post_upgrade
    # shellcheck disable=SC2086 # two words
    pacman --noconfirm $step >/tmp/out 2>&1 || bad "FAILED: $step"
    grep "^$rules " /tmp/out || bad "DOESN'T NAME THE FILE: $step"
done
rm $rules
if grep "modules-load.d" /tmp/out; then bad "NAMES A FILE THAT ISN'T THERE"; fi

echo "== with a login unit in /usr/local whose program is gone (#890)"
unit=/usr/local/lib/systemd/user/rgbgui-apply.service; mkdir -p "${unit%/*}"; touch $unit
pacman -U --noconfirm "$pkg" >/dev/null 2>&1; pacman -R --noconfirm rgbgui >/tmp/out 2>&1
grep "^yourself: rm" /tmp/out || bad "TAKES A LEFTOVER UNIT FOR ANOTHER COPY"
rm $unit; rmdir -p --ignore-fail-on-non-empty "${unit%/*}"

echo "== next to a copy from install.sh in /usr/local"
SUDO_USER=tester ./install.sh --autostart >/dev/null 2>&1; snap >/tmp/local
pacman -U --noconfirm "$pkg" >/tmp/out 2>&1 || bad "INSTALL FAILED"
grep -A 4 "^warning: another copy" /tmp/out || bad "NO WORD ABOUT THE OTHER COPY"
order uninstall.sh "systemctl enable"
is "starts" "$(command -v rgbgui)" /usr/local/bin/rgbgui
printf '#!/bin/sh\n' >/usr/local/bin/pgrep; chmod +x /usr/local/bin/pgrep # "it runs"
SUDO_COMMAND="/usr/bin/pacman -U" pacman -U --noconfirm "$pkg" >/tmp/out 2>&1 || bad "INSTALL AGAIN FAILED" # runs post_upgrade
grep "that release: sudo ./uninstall.sh" /tmp/out || bad "NO SUDO AFTER SUDO" # (#932)
rm /usr/local/bin/pgrep; if grep "running as the old version" /tmp/out; then bad "TAKES THE OTHER COPY FOR ITS OWN"; fi
if grep "fan helper keeps running" /tmp/out; then bad "SPOKE FOR THE OTHER COPY'S HELPER"; fi
: >/tmp/systemctl.log
pacman -R --noconfirm rgbgui >/tmp/out 2>&1; grep "fan helper" /tmp/out || bad "NO WORD ABOUT ITS HELPER"
if grep -q "fand" /tmp/systemctl.log; then bad "TOUCHED THE OTHER COPY'S HELPER"; fi
if grep "^yourself: rm" /tmp/out; then bad "TURNS OFF THE OTHER COPY'S RESTORE"; fi
is "the other copy" "$(snap | comm -3 /tmp/local -)" ""
echo "-- the other copy goes, as the message says: the package stays whole"
pacman -U --noconfirm "$pkg" >/dev/null 2>&1; SUDO_USER=tester ./uninstall.sh 2>&1
is "altered files" "$(pacman -Qkk rgbgui 2>&1 | grep -v ' 0 altered files')" ""
hash -r; is "starts" "$(realpath "$(command -v rgbgui)")" /usr/bin/rgbgui
if test -e /home/tester/.config/autostart/rgbgui-apply.desktop; then bad "AUTOSTART OF THE OTHER COPY LEFT"; fi

if [ -e /tmp/bad ]; then echo; echo "== WRONG:"; cat /tmp/bad; exit 1; fi
echo "== all as expected"
