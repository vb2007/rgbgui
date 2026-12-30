#!/bin/sh
# Makes rgbgui-<version>-1-x86_64.pkg.tar.zst from the release's tar.gz in /dist, and puts it there
# with SHA256SUMS-arch.
# Runs as root in a throwaway archlinux:base-devel container (the README says how); makepkg refuses
# root, so it runs as a user made here. PKGREL and OUT are for the test's older package.
set -eu
here=$(dirname "$(realpath "$0")")
for src in /dist/rgbgui-*-x86_64-linux.tar.gz; do :; done
[ -f "$src" ] || { echo "no rgbgui-<version>-x86_64-linux.tar.gz in /dist" >&2; exit 1; }
version=${src#/dist/rgbgui-}
version=${version%-x86_64-linux.tar.gz}
sum=$(sha256sum <"$src")

useradd --create-home builder
cd /home/builder
cp "$src" "$here/rgbgui.install" "$here/rgbgui.sysusers" .
sed "s/@VERSION@/$version/; s/@SHA256@/${sum%% *}/; s/^pkgrel=1$/pkgrel=${PKGREL:-1}/" "$here/PKGBUILD" >PKGBUILD
chown -R builder: .
# --nodeps: nothing is compiled, so what the app needs to run isn't needed here
runuser -u builder -- env HOME=/home/builder PACKAGER="RGB GUI <https://github.com/vb2007/rgbgui>" makepkg --nodeps
cp ./*.pkg.tar.zst "${OUT:-/dist}/"
# A file of its own: a second line in SHA256SUMS fails the check for whoever has only one package.
sha256sum -- *.pkg.tar.zst >"${OUT:-/dist}/SHA256SUMS-arch"
userdel --remove builder 2>/dev/null
