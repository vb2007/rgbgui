#!/bin/sh
# Builds dist/rgbgui-<version>-x86_64-linux.tar.gz, dist/SHA256SUMS and dist/release-notes.md.
# release.yml runs it, and so can you, to check a release locally (the README says how).
# Needs: Rust, cargo-about, libfontconfig-dev, strip (binutils), sha256sum.
set -eu
cd "$(dirname "$0")/.."

id=$(cargo pkgid --offline --manifest-path source/Cargo.toml)
version=${id##*[#@]}
name=rgbgui-$version-x86_64-linux
out=dist/$name

target=${CARGO_TARGET_DIR:-source/target}
triple=x86_64-unknown-linux-gnu
# An explicit target dir and triple, so the copy below always finds the binary just built.
cargo build --manifest-path source/Cargo.toml --release --locked --target "$triple" --target-dir "$target"

rm -rf dist
mkdir -p "$out/udev" "$out/systemd"
# the app, the root fan helper (#195) with its units, and the user unit for the login (#756)
for bin in rgbgui rgbgui-fand; do
    cp "$target/$triple/release/$bin" "$out/"
    strip "$out/$bin"
done
cp packaging/rgbgui-fand.service packaging/rgbgui-fand.socket packaging/rgbgui-apply.service "$out/systemd/"
cp packaging/install.sh packaging/uninstall.sh packaging/io.github.vb2007.rgbgui.desktop \
    packaging/rgbgui.svg packaging/rgbgui-48.png LICENSE README.md "$out/"
cp udev/70-rgbgui.rules udev/rgbgui-i2c.conf "$out/udev/"
# cargo-about doesn't know the standard library, which is in both programs: the toolchain has its
# notices.
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$out/RUST-LIBRARY-LICENSES.html"

# Licence notices: every bundled crate, then Slint's licence and the embedded Cantarell font.
# The only warnings allowed are the Slint texts appended below. A bare template text means a
# crate's real notice is missing: give it a clarification in about.toml. If all that's wrong is
# that texts couldn't be fetched (GitHub answers 503 at times), it tries again (#526).
for try in 1 2 3 4; do
    rc=0
    (cd source && cargo about generate --locked --fail -c ../packaging/about.toml ../packaging/about.hbs) \
        >"$out/THIRD-PARTY-LICENSES" 2>dist/about.log || rc=$?
    wrong=$(grep -E 'WARN|ERROR' dist/about.log | grep -v 'LicenseRef-Slint-Royalty-free-2.0 has no license file') || true
    if [ $rc = 0 ] && [ -z "$wrong" ]; then break; fi
    cat dist/about.log >&2
    if [ $try = 4 ] || [ -z "$wrong" ] || printf '%s\n' "$wrong" | grep -qv 'failed to send request'; then
        exit 1
    fi
    echo "Licence texts couldn't be fetched; trying again in 30 s ($try of 3)." >&2
    sleep 30
done
rm dist/about.log
slint=$(awk '/^name = "slint"$/ { getline; gsub(/"/, "", $3); print $3 }' source/Cargo.lock)

# winit links bindings that wayland-protocols-plasma generates from KDE's protocol files, most of
# them LGPL-2.1-or-later. Treated as LGPL (the conservative reading): each file's own notice, the
# licence texts, and where the corresponding source is (LGPL-2.1 section 6).
plasma=$(awk '/^name = "wayland-protocols-plasma"$/ { getline; gsub(/"/, "", $3); print $3 }' source/Cargo.lock)
for pdir in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"wayland-protocols-plasma-$plasma"; do :; done
[ -d "$pdir" ] || { echo "wayland-protocols-plasma $plasma: source not found" >&2; exit 1; }
xmls=$(grep -o 'plasma-wayland-protocols/src/protocols/[A-Za-z0-9_.-]*\.xml' "$pdir/src/lib.rs" | sort -u)
[ -n "$xmls" ] || { echo "wayland-protocols-plasma $plasma: no protocol files found in src/lib.rs" >&2; exit 1; }
# Every licence token of every file must be one the notice carries; a file with no licence line
# must be a known one (fullscreen-shell.xml has none upstream).
unknown=$(for x in $xmls; do
    ids=$(awk '/SPDX-License-Identifier:/ { sub(/.*SPDX-License-Identifier:[ \t]*/, ""); print }' "$pdir/$x" | tr -d '()')
    if [ -z "$ids" ]; then
        case ${x##*/} in
            fullscreen-shell.xml) ;;
            *) echo "${x##*/}: no licence line" ;;
        esac
    fi
    for t in $ids; do
        case $t in
            LGPL-2.1-or-later | MIT-CMU | BSD-3-Clause | MIT | OR | AND) ;;
            *) echo "${x##*/}: $t" ;;
        esac
    done
done)
if [ -n "$unknown" ]; then
    echo "wayland-protocols-plasma $plasma has protocol files the notice doesn't cover:" >&2
    echo "$unknown" >&2
    exit 1
fi
plasma_notice() {
    lic=$pdir/plasma-wayland-protocols/LICENSES
    printf '\n================================================================================\n'
    printf 'GNU Lesser General Public License 2.1 or later (LGPL-2.1-or-later), with MIT-CMU, BSD-3-Clause and MIT\n\n'
    printf 'Used by: protocol bindings that wayland-protocols-plasma %s generates from KDE'"'"'s\n' "$plasma"
    printf 'plasma-wayland-protocols XML files, linked through winit. Each file'"'"'s own notice:\n\n'
    for x in $xmls; do
        printf -- '- %s\n' "${x##*/}"
        awk '/SPDX-/ { sub(/^[ \t]+/, ""); print "    " $0; n++ } END { if (!n) print "    (no copyright or licence line in the file)" }' "$pdir/$x"
    done
    printf '\nSource: the complete corresponding source is RGB GUI at its release tag,\n'
    printf 'https://github.com/vb2007/rgbgui/tree/v%s, and wayland-protocols-plasma %s on\n' "$version" "$plasma"
    printf 'crates.io. The README'"'"'s "Build from source" section rebuilds the program, also against a\n'
    printf 'modified copy of that crate (for example through a [patch] entry in source/Cargo.toml).\n\n'
    printf -- '--- LGPL-2.1-or-later ---\n\n'
    cat "$lic/LGPL-2.1-or-later.txt"
    printf -- '\n--- MIT-CMU (copyright: the lines listed above for each file) ---\n\n'
    sed 's/<copyright notice>/(the copyright lines listed above)/' "$lic/MIT-CMU.txt"
    printf -- '\n--- BSD-3-Clause (copyright: the lines listed above for each file) ---\n\n'
    sed '/^Copyright (c) <year> <owner>/d' "$lic/BSD-3-Clause.txt"
    printf -- '\n--- MIT (copyright: the lines listed above for each file) ---\n\n'
    sed 's/^MIT License Copyright (c) <year> <copyright holders>$/MIT License/' "$lic/MIT.txt"
}
{
    printf '\n================================================================================\n'
    printf 'Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0 (LicenseRef-Slint-Royalty-free-2.0)\n\n'
    printf 'Used by: slint %s and its i-slint-* and slint-macros crates.\n\n' "$slint"
    cat packaging/LicenseRef-Slint-Royalty-free-2.0.md
    printf '\n================================================================================\n'
    printf 'Creative Commons Attribution-NoDerivatives 4.0 International (CC-BY-ND-4.0)\n\n'
    printf 'Used by: the "Made with Slint" logos (MadeWithSlint-logo-dark.svg and -light.svg from\n'
    printf 'i-slint-compiler %s), shown unmodified in the About dialog.\n' "$slint"
    printf 'Copyright © SixtyFPS GmbH <info@slint.dev>\n\n'
    cat packaging/CC-BY-ND-4.0.txt
    printf '\n================================================================================\n'
    printf 'MIT License (MIT)\n\n'
    printf 'Used by: the Fluent UI System Icons (widgets/fluent/_*.svg from i-slint-compiler %s),\n' "$slint"
    printf 'embedded by the Fluent style widgets.\n\n'
    cat packaging/fluentui-system-icons-MIT.txt
    plasma_notice
    printf '\n================================================================================\n'
    printf 'SIL Open Font License 1.1 (OFL-1.1)\n\n'
    cat packaging/cantarell-OFL-1.1.txt
    printf '\n================================================================================\n'
    printf 'Tux by Larry Ewing (lewing@isc.tamu.edu), created with The GIMP\n\n'
    printf 'Used by: the app icon (rgbgui.svg, rgbgui-48.png) and the tray icon built into the\n'
    printf 'binary, which are based on Tux. Larry Ewing'"'"'s terms:\n\n'
    printf 'Permission to use and/or modify this image is granted provided you acknowledge me\n'
    printf 'lewing@isc.tamu.edu and The GIMP if someone asks.\n'
} >>"$out/THIRD-PARTY-LICENSES"
if grep -nE '<copyright holders>|<owner>|<copyright notice>' "$out/THIRD-PARTY-LICENSES" >&2; then
    echo "THIRD-PARTY-LICENSES has a bare licence template; clarify that crate in packaging/about.toml" >&2
    exit 1
fi

# Fixed owner, order and dates, so the same commit packs to the same bytes.
# safe.directory: in release.yml's container the checkout belongs to another user.
mtime=$(git -c safe.directory='*' log -1 --format=%cI 2>/dev/null || date -u +%FT%TZ)
tar -C dist --sort=name --owner=0 --group=0 --numeric-owner --mtime="$mtime" -cf "$out.tar" "$name"
gzip -nf "$out.tar" # not through a pipe, which would hide that tar failed (#678)
rm -r "$out"
(cd dist && sha256sum "$name.tar.gz" >SHA256SUMS)
sed "s/@VERSION@/$version/g" packaging/release-notes.md >dist/release-notes.md
echo "Built dist/$name.tar.gz"
