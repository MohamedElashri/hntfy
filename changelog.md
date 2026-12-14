# Changelog

## 0.1.3

- Added a system tray icon with **Open Hntfy** and **Quit** on panels that support StatusNotifierItem.
- With **Keep running after closing** enabled, Hntfy keeps receiving notifications while the inbox is closed. Use `hntfy --background` to start in the tray.
- Added GNOME Shell setup instructions for AppIndicator support.

## 0.1.2

- Added **About Hntfy** and **Check for Updates…** to the main menu.
- Per-user installations can install signed updates and restart from the About dialog. System packages update through the package manager.

## 0.1.1

- Set a default ntfy server and manage self-hosted profiles with shared tokens and private CAs.
- Configure quiet hours, inbox-only tags, history retention, and daily heartbeat watches.
- Export and restore subscriptions with server policies and authentication modes.
- Improve burst delivery and reconnection, and fix missing launcher icons after installation.
