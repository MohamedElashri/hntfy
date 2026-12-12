# Hntfy

**Your ntfy topics, right on your Linux desktop.**

![Hntfy's Linux inbox showing alerts from three ntfy topics](data/screenshot.png)

## Install

Get signed packages for Debian, Fedora, and Arch Linux from [the latest GitHub release](https://github.com/MohamedElashri/hntfy/releases/latest). Packages are available for x86-64 and ARM64.

For a guided install, install Minisign first and set `HNTFY_PUBLIC_KEY` to the maintainer’s trusted public key. Then download and verify the installer.

```sh
release=https://github.com/MohamedElashri/hntfy/releases/latest/download
work=$(mktemp -d) && cd "$work" &&
curl --disable --proto '=https' --proto-redir '=https' -fsSL -O "$release/install.sh" &&
curl --disable --proto '=https' --proto-redir '=https' -fsSL -O "$release/install.sh.minisig" &&
minisign -Vm install.sh -P "${HNTFY_PUBLIC_KEY:?Set the trusted Minisign public key}" &&
bash ./install.sh --user --public-key "$HNTFY_PUBLIC_KEY"
```

For a system install, use `sudo bash ./install.sh --system --public-key "$HNTFY_PUBLIC_KEY"` after verification. Rerun the same installer to update.

## Quick start

Open **Hntfy**, select **Add topic** (Ctrl+N), and paste your ntfy topic URL. Open **Authentication** for a private topic on an HTTPS server. Press Ctrl+P to publish a test message.

## License

[GNU General Public License v3.0](LICENSE).
