<p align="center">
  <img src="data/io.github.melashri.Hntfy.png" width="88" height="88" alt="">
</p>

<h1 align="center">Hntfy</h1>

<p align="center"><strong>A Linux inbox for your ntfy alerts.</strong></p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="https://github.com/MohamedElashri/hntfy/releases">Releases</a>
</p>

<p align="center">
  <img src="data/screenshot.png" width="720" alt="Hntfy’s notification inbox with unread and high-priority filters">
</p>

Get native desktop notifications from [ntfy.sh](https://ntfy.sh/) or your own server. Search past messages, mute individual topics, and choose the minimum priority that triggers a desktop alert.

## Install

For x86-64 and ARM64 Linux. Install Minisign with your package manager, then run the installer.

```sh
curl -qfsS https://raw.githubusercontent.com/MohamedElashri/hntfy/main/install.sh | bash
```

The installer verifies the latest GitHub release and installs Hntfy for your account. For a system-wide install, replace `bash` with `bash -s -- --system`.

For a direct download, choose a DEB, RPM, Arch Linux package, or tarball from the [latest release](https://github.com/MohamedElashri/hntfy/releases/latest).

## Quick start

Open Hntfy and press <kbd>Ctrl</kbd>+<kbd>N</kbd>. Paste your ntfy topic URL and select **Subscribe**. For a private topic, open **Authentication** and enter your credentials before subscribing. Turn on **Import cached messages** to include earlier messages still held by the server.

## System tray

Hntfy adds an icon to panels that support StatusNotifierItem, including the KDE Plasma system tray and the Xfce Notification Area.

> On **GNOME Shell**, install [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/) if needed, then enable it in the Extensions app.

Use **Open Hntfy** in the tray menu to reopen the inbox or **Quit** to stop Hntfy. With **Keep running after closing** enabled in Preferences, Hntfy keeps receiving notifications when you close the window. Run `hntfy --background` to start with the window closed. You can also reopen Hntfy from the application launcher.

## License

[GNU General Public License v3.0 only](LICENSE)
