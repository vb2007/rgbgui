## Install

For x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36, Arch and later) and fontconfig. Download `rgbgui-@VERSION@-x86_64-linux.tar.gz` and `SHA256SUMS` from the assets below into a new, empty folder of your own, not a shared one such as `/tmp`. Then run this in it:

```sh
sha256sum -c SHA256SUMS &&
tar xzf rgbgui-@VERSION@-x86_64-linux.tar.gz &&
cd rgbgui-@VERSION@-x86_64-linux &&
sudo ./install.sh
```

Then log out and back in, or reboot, so your user can open the devices.

To update from an older version, quit the app and do the same, again in a new folder, with the same `--prefix` if you gave one. Your settings stay.

To remove it, run `sudo ./uninstall.sh` from the same folder; add `--purge` to delete your settings too. If you no longer have the folder, download and extract the same or a newer release; its `uninstall.sh` does the same.

To go back to an older version, first run the newer one's `sudo ./uninstall.sh`; an older one doesn't know all of its files.

### Arch Linux

You can use the pacman package instead.

If you used the install script before, run its `sudo ./uninstall.sh` first. It keeps your settings, but turns off the fan helper and restoring at login. If you used them, set them up again after installing the package: [fan helper](https://github.com/vb2007/rgbgui/blob/v@VERSION@/README.md#fan-helper), [restoring settings at login](https://github.com/vb2007/rgbgui/blob/v@VERSION@/README.md#restoring-settings-at-login).

Download the file that ends in `.pkg.tar.zst` and `SHA256SUMS-arch` from the assets below into a new, empty folder of your own. Then run this in it:

```sh
sha256sum -c SHA256SUMS-arch &&
sudo pacman -U "./$(cut -c67- SHA256SUMS-arch)"
```

Then log out and back in, or reboot. To update, quit the app and do the same, again in a new folder. `sudo pacman -R rgbgui` removes it and keeps your settings.
