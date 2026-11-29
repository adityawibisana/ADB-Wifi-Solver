# Changelog

## v0.6.0 - 2026-11-29

- Add a Logcat tab that streams several phones into one filtered view (31d3ad1)

## v0.5.0 - 2026-11-25

- Show phones by the name they're sold as, with model and Android version (408eb91)
- Add firewall help and recover from adb's stuck mDNS (c55bcb9)
- Find and reconnect paired phones that mDNS doesn't show (d44f097)

## v0.4.0 - 2026-11-24

- Update screenshots for the Devices panel and USB switch (b48200c)
- Add vscode launch config (0cb2565)
- Switch USB-connected phones to Wi-Fi without a QR code (6c6f43c)

## v0.3.0 - 2026-11-20

- Move the UI from egui to Tauri (050d43f)

## v0.2.0 - 2026-11-19

- Add nightly release workflow (11a1cbf)
- Show the QR code before adb starts, and log startup timings (34aaef0)
- Detect a hung adb server and offer to restart it (7db68b8)
- Add Reconnect for paired phones that aren't connected (41d3237)
- Turn adbqr into a desktop app and add disconnecting Wi-Fi devices (4a1b2e2)
- Add app icon and embed it in the Windows exe (ef87d58)

