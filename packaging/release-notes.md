## Install

For x86_64 Linux with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36, Arch and later) and fontconfig. Download `rgbgui-@VERSION@-x86_64-linux.tar.gz` and `SHA256SUMS` from the assets below, then:

```sh
sha256sum -c SHA256SUMS
tar xzf rgbgui-@VERSION@-x86_64-linux.tar.gz
cd rgbgui-@VERSION@-x86_64-linux
sudo ./install.sh
```

Then log out and back in, or reboot, so your user can open the devices. To remove it, run `sudo ./uninstall.sh` from the same folder; add `--purge` to delete your settings too. If you no longer have the folder, download and extract the same or a newer release; its `uninstall.sh` does the same.

