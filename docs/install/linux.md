# Install RustTalk on Linux

RustTalk comes as a package for your distribution (.deb, .rpm or Arch) or as
an AppImage: one file that runs without installing. A package adds RustTalk to
the app menu and installs what it needs; the AppImage runs anywhere.

## Packages

The packages are built on Ubuntu 24.04 and need glibc 2.39 or newer. That
means Ubuntu 24.04 or later, Debian 13 (trixie) or later, Fedora 40 or later,
openSUSE Tumbleweed or Leap 16, or Arch. Older systems refuse the package;
use a newer system there. Each file comes for x86_64 and aarch64 on the
[releases page](https://github.com/rusttalkcrew/rusttalk-next/releases/latest).

- **Debian, Ubuntu:** download `RustTalk-linux-x86_64.deb`, then

  ```sh
  sudo apt install ./RustTalk-linux-x86_64.deb
  ```

- **Fedora:** download `RustTalk-linux-x86_64.rpm`, then

  ```sh
  sudo dnf install ./RustTalk-linux-x86_64.rpm
  ```

- **openSUSE:** download the same `.rpm`, then

  ```sh
  sudo zypper install --allow-unsigned-rpm ./RustTalk-linux-x86_64.rpm
  ```

- **Arch:** download `RustTalk-linux-x86_64.pkg.tar.zst`, then

  ```sh
  sudo pacman -U ./RustTalk-linux-x86_64.pkg.tar.zst
  ```

On ARM, take the `aarch64` file instead. RustTalk then shows up in the app
menu. To check a download first, see [checking a download](verify.md).

### Updating a package

RustTalk updates itself here too, but never writes over the files your
package manager owns. When the bar says "RustTalk vX.Y.Z is ready", click
**Update and restart**. RustTalk downloads the new package, checks its
signature, and asks for your password to install it with apt, dnf, zypper or
pacman. Then it opens again.

If your system has no password prompt (`pkexec`), or you cancel it, RustTalk
says so and keeps running. Download the new package from the releases page and
install it with the same command as above.

The packages don't come from a repository yet, so `apt upgrade`,
`dnf upgrade` and `pacman -Syu` don't update RustTalk.

### Remove a package

`sudo apt remove rusttalk`, `sudo dnf remove rusttalk`,
`sudo zypper remove rusttalk` or `sudo pacman -R rusttalk`. Your settings and
keys stay, as with the AppImage below.

## The AppImage

### What you need

- A 64-bit Linux desktop, Intel/AMD (x86_64) or ARM (aarch64). The AppImage is
  built on Ubuntu 24.04, so use that or something newer.
- PipeWire for sound and `xdg-desktop-portal` for file dialogs and screen
  sharing. Most current desktops have both.
- FUSE, so the AppImage can start. If it won't start, install your
  distribution's `fuse3` package.
- A keychain such as GNOME Keyring or KWallet to keep your keys. Without one,
  RustTalk asks where else to keep them on first start.

### Install

1. Download `RustTalk-linux-x86_64.AppImage` (or `RustTalk-linux-aarch64.AppImage`)
   from the [releases page](https://github.com/rusttalkcrew/rusttalk-next/releases/latest).
   Put it in a folder you own, for example `~/Applications`.
2. Make it runnable. Either right-click the file in your file manager and
   open **Properties → Permissions**, then tick "Allow executing file as
   program" (KDE: **Is executable**), or run:

   ```sh
   chmod +x ~/Applications/RustTalk-linux-x86_64.AppImage
   ```

3. Double-click it, or run it from a terminal.

### Add it to the app menu

RustTalk doesn't add itself to the app menu. An AppImage manager does it for
you, for example [AppManager](https://github.com/kem-a/AppManager): open the
AppImage with it and follow its steps.

### Updates

The AppImage updates itself. When a bar at the top says "RustTalk vX.Y.Z is
ready", click **Update and restart**. It replaces the AppImage file it was
started from and opens again. This needs:

- the AppImage in a folder you can write to;
- starting it as an AppImage, not unpacked and not with
  `--appimage-extract-and-run` (those still run, but can't update themselves).

If a manager moved the file, RustTalk updates the copy it is running from.

## Wayland and X11

- Dragging files into the window works on Wayland.
- Global shortcuts (mute, deafen, push-to-talk, sharing) are set in
  **Settings → Shortcuts**. On Wayland the desktop's global shortcuts portal
  handles them (KDE, GNOME 48 or later, Hyprland) and may ask you to confirm
  the keys.
- On a desktop without that portal, bind a key in your desktop's own settings
  to a RustTalk command, using the full path of your AppImage, or
  `rusttalk-client` for a package:

  ```sh
  ~/Applications/RustTalk-linux-x86_64.AppImage --toggle-mute
  rusttalk-client --toggle-mute
  ```

  The others are `--toggle-deafen`, `--share-window` and `--stop-sharing`.
  For push-to-talk, bind `--push-to-talk` on key down and
  `--push-to-talk-release` on key up. RustTalk must already be running.

## Uninstall

Delete the AppImage, or remove the package as above. Your settings and keys stay. To clear them too, use
**Sign out of this device** in RustTalk first, but only if you still have your
recovery words.
