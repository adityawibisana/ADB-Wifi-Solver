# Changelog

## v0.9.0 - 2026-12-31

- Pair even when macOS cuts the adb server off the network (07e7892)

## v0.8.0 - 2026-12-29

- Keep cleared Logcat lines from coming back (ec524fa)
- Show full Logcat timestamps and make the Tag column resizable (7ab03cf)
- Show Logcat lines as they arrive and fix scrolling with filters (ee2deb3)
- Make the app start on macOS (92b86aa)

## v0.7.0 - 2026-12-08

- Close gaps in remote sharing found in review (ca34a2b)
- Filter Logcat by app as soon as a phone starts streaming (703cf2e)
- Run the end-to-end test against a deployed relay too (b3ce310)
- Point the relay docs at the image on Docker Hub (48a2cb9)
- Let the relay image run from environment variables alone (8431383)
- Explain when remote connections can't go direct (49f468d)
- Connect the two PCs directly when possible, with the relay as fallback (d6c7d5f)
- Notice dead relay links, back off adb connect, keep remote ports (b080b52)
- Log remote access to remote-audit.log and document the Remote tab (dcae172)
- Share phones without adb tcpip through an adbd stand-in (25a1663)
- Open a remote phone's screen and keep tunnels alive through drops (d60d2a4)
- Share a phone and connect to it through the relay (7bdb6bc)
- Add relay settings and Test connection in a new Remote tab (cfa3a5d)
- Add the remote relay server with access-key auth (37e6c16)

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

