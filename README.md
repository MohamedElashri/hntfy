# Hntfy

A notification inbox for Linux and any [ntfy](https://ntfy.sh/) server.

![Hntfy showing recent notifications](data/screenshot.png)

## Install

```sh
curl --disable --proto '=https' -fsS https://raw.githubusercontent.com/MohamedElashri/hntfy/main/bootstrap.sh | bash
```

```sh
wget --no-config --max-redirect=0 -qO- https://raw.githubusercontent.com/MohamedElashri/hntfy/main/bootstrap.sh | bash
```

Install Minisign first. The bootstrap asks for the maintainer’s trusted public key and verifies the installer from the [latest release](https://github.com/MohamedElashri/hntfy/releases/latest). For unattended installs, export `HNTFY_PUBLIC_KEY`. To install system-wide, end either command with `bash -s -- --system`. [Release public key](packaging/release.pub)

## Quick start

Open Hntfy, press Ctrl+N, and paste your ntfy topic URL.

[GPL-3.0-only](LICENSE)
