<p align="center">
  <a href="https://raw.githubusercontent.com/IzsakiRobi/Linux-Scroll-Fix/main/Screenshots/Main-Window.jpg">
    <img src="Screenshots/Main-Window.jpg" width="600" alt="Linux Scroll Fix main window" />
  </a>
</p>

# Linux Scroll Fix

Smooth mouse-wheel scrolling for Linux, with a native GNOME control panel for profiles, speed, and scroll direction.

Fedora RPMs for **x86_64** and **aarch64**, an amd64 DEB for Ubuntu-based distributions, and **x86_64** and **aarch64** packages for Arch Linux and Arch Linux ARM (`sudo pacman -U <file>`) are available in [Releases](https://github.com/IzsakiRobi/Linux-Scroll-Fix/releases/latest).

## Manual install / uninstall

On Fedora or an Ubuntu-based distribution (Ubuntu 24.04+ or an equivalent base), run from the repository directory:

```bash
sudo ./scripts/install.sh
```

Installs dependencies, builds the app, and enables the service. Open **Linux Scroll Fix** from the application menu.

To uninstall (keeps your configuration):

```bash
sudo ./scripts/uninstall.sh
```

## Manual run

Stop the service, find your mouse, then use its event path:

```bash
sudo systemctl stop linux-scroll-fix.service
sudo linux-scroll-fixd --discover
sudo linux-scroll-fixd --device /dev/input/eventX --grab
```

Replace `eventX` with the discovered device. Press `Ctrl+C` to stop; run `sudo systemctl start linux-scroll-fix.service` to resume the background service.

## Configuration

Settings: `/etc/linux-scroll-fix/config.toml`. After manual edits, run `sudo systemctl restart linux-scroll-fix.service`.

With remappers such as keyd, select an available virtual mouse output and exclude the `Linux Scroll Fix` virtual devices from the remapper's capture rules.

### Middle-button drag scrolling

Turn on **Middle-Button Drag Scrolling** in the app (or set `drag_scroll = true`), then hold the wheel button and move the mouse sideways to scroll horizontally. The pointer stays in place, and a plain middle click still works. Change the speed with `drag_scroll_speed`. It is off by default because it replaces middle-button dragging in apps such as Blender.

If a browser goes back or forward when you drag on a page that cannot scroll sideways, turn on **Browser-Friendly Dragging** (`drag_scroll_wheel = true`). Drags are then sent as wheel movement, without the touchpad's kinetic scrolling.

Turn on **Middle-Button Overview** (or set `middle_click = "overview"`) to open the GNOME overview with a middle click. The overview opens when the button is released, but not after a drag. Remove any middle-button mapping from remappers such as keyd first, otherwise the button never reaches Linux Scroll Fix.

## Firefox / Thunderbird

Repeated scrolling at page edges can cause seemingly endless overscroll. To disable it while keeping smooth scrolling, set **`apz.overscroll.enabled` to `false`** in Firefox's `about:config` or Thunderbird's **Settings → General → Config Editor**.

## License

See [LICENSE](LICENSE) and [third-party notices](THIRD_PARTY_NOTICES.md).
