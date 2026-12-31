# ADB Wifi Solver

Android Studio is somehow.... Sometimes works, sometimes doesn't work at all. So, this will fix that "sometimes". At least on my machine.

`adbqr` is a small desktop app that shows a pairing QR code. Scan it on your phone and it pairs and connects ADB over Wi-Fi, no Android Studio needed. It also lists the devices connected over Wi-Fi and lets you disconnect and reconnect them, and can switch a phone plugged in over USB to Wi-Fi. The **Logcat** tab shows logcat from several phones at once in one view, with filters and a list of crashes.

![adbqr showing a pairing QR code and the list of devices](docs/app.png)

## Usage

1. On the phone: **Developer options > Wireless debugging > Pair device with QR code**.
2. Open adbqr. A QR code is shown right away.
3. Scan it. adbqr pairs, connects, and shows **Connected** with the phone's name and address, for example `vivo X200 Pro (192.168.1.20:37891)`.

Each QR code is valid for the scan timeout (120 seconds by default), and a bar under the steps counts down. If pairing fails, a new QR code is generated and tried again, 3 attempts in total. When a code expires, click **Show new QR code**; the **Scan timeout** next to it sets how long the next code stays valid:

![The QR code expired, with a Show new QR code button](docs/expired.png)

### Phone names

Each phone is listed by the name it's sold as, like **vivo X200 Pro** or **Galaxy S23 Ultra**, with its model code and Android version underneath (`V2413 · Android 16`). Many phones report only a model code to adb, so adbqr asks the phone for its name once a minute (and once for a phone plugged in over USB), checking in turn:

1. the name properties some makers set (`ro.product.marketname` on Xiaomi, Redmi and POCO, `ro.vendor.oplus.market.name` on OPPO, OnePlus and realme, `ro.config.marketing_name` on Honor and Huawei) and vivo's `vivo_device_name` setting, with the brand added in front if it's missing;
2. the phone's **Device name** (Settings > About phone), which is the name it's sold as on Samsung and many others;
3. its Bluetooth name.

The last two can be renamed by the phone's owner, so a phone may show up as, say, *Sam's phone*. A phone whose model already is its name (Pixel, Motorola) is shown by model. Hover a name for the model code and serial number. Names are kept with the remembered phones, so phones under **Paired before** keep theirs.

### Disconnecting Wi-Fi devices

The **Devices** panel lists every device adb is connected to over Wi-Fi under **Connected over Wi-Fi**, and refreshes every 2 seconds. Phones on a USB cable are listed under **Connected over USB** (see below); emulators are not listed. **Disconnect** ends a device's connection, and **Disconnect all** does it for every listed device.

Hover the line under a device's name to see how adb is connected to it:

- Devices connected by address (`192.168.1.20:37891`) are disconnected with `adb disconnect`.
- Devices connected by mDNS name (`adb-XXXX._adb-tls-connect._tcp`) can't be disconnected that way: `adb disconnect` only takes an address, and adb reconnects paired phones it finds on the network by itself. For these, adbqr turns off **Wireless debugging** on the phone, which drops the connection and keeps it dropped. Turn it back on in Developer options to reconnect; the pairing is kept.

### Reconnecting without a QR code

Pairing is kept, so a phone only needs the QR code once per PC. Under **Available on Wi-Fi**, the panel lists phones on the network that have Wireless debugging on but aren't connected to adb: by name if adbqr has seen the phone before, otherwise by serial number (hover for the full mDNS name). **Reconnect** runs `adb connect` for that phone's address. This works without scanning only for phones paired with this PC before; other phones refuse the connection and need the QR code.

A phone with Wireless debugging off can't be reached from the PC. That includes phones disconnected by turning it off, and phones that changed Wi-Fi network or rebooted, since Android turns it off then. Turn it back on in Developer options, and the phone shows up under **Available on Wi-Fi** (or adb reconnects it on its own).

### Paired phones that don't show up

Sometimes mDNS doesn't work (a firewall, a router that filters multicast, adb's mDNS acting up), and a paired phone with Wireless debugging on never appears under **Available on Wi-Fi**. For those, adbqr remembers every phone it has seen connected over Wi-Fi: its address, its Wi-Fi MAC address, and which network it was on (told apart by the router's MAC address). It also lists phones from adb's own pairing list (`~/.android/adb_known_hosts.pb`).

Phones that aren't connected or available are listed under **Paired before**. **Find** looks for one and connects to it, trying in turn:

1. its last address;
2. asking for it over mDNS directly, both to the multicast group and straight to its last IP, which works on many networks where adb's mDNS doesn't;
3. its MAC address in the PC's ARP table, after a quick sweep of the subnet, in case it got a new IP;
4. port 5555, in case it was switched with `adb tcpip`;
5. scanning its IP for Wireless debugging's port, which changes each time Wireless debugging is turned on. This takes up to about 15 seconds.

Each port is checked with an adb handshake first, so `adb connect` only runs against a real adb. Nothing shows on the phone, and it still has to be paired with this PC: a phone that isn't refuses the connection.

With **Reconnect paired phones automatically** on (the default), adbqr also tries steps 1–3 in the background for phones last seen on the network the PC is on now, waiting longer between tries for a phone that isn't found (up to 5 minutes). It doesn't port-scan on its own, and leaves alone phones you disconnected until they connect again some other way.

The list is kept in `devices.json` in the app's config folder (`%APPDATA%\io.github.adityawibisana.adbqr` on Windows). The **×** next to a phone forgets it; the phone stays paired.

### Switching a USB phone to Wi-Fi

A phone plugged in with a USB cable, with USB debugging allowed, is listed under **Connected over USB**. **Switch to Wi-Fi** connects it over Wi-Fi without a QR code, because it already trusts this PC over USB. When it's done, the phone is listed under **Connected over Wi-Fi**, its USB row shows **On Wi-Fi**, and you can unplug the cable. The phone must be connected to the same Wi-Fi network as the PC.

- **Android 11 and newer:** adbqr turns on **Wireless debugging** on the phone and connects to it. The first time on a Wi-Fi network, the phone may ask *Allow wireless debugging on this network?*; tap **Allow**. The phone then behaves like one paired with the QR code: Disconnect turns Wireless debugging off, and it shows up under **Available on Wi-Fi** when it's on but not connected.
- **If that doesn't work** (older Android, the prompt isn't accepted within 30 seconds, or mDNS is blocked on the PC), adbqr falls back to `adb tcpip 5555` and connects to the phone's address on port 5555. That works on any Android version, but the connection doesn't survive a reboot, and until the phone restarts any PC on the network can try to connect on port 5555 (it still has to be allowed on the phone). The message after switching says which way was used.

### Logcat

The **Logcat** tab streams `adb logcat` from the phones you tick on the left, over Wi-Fi or USB (emulators too), into one list. Tick more than one phone and their lines are shown together, each with the phone's name and a colored bar. Unticking a phone stops its stream and hides its lines; ticking it again brings them back.

![The Logcat tab with three phones streaming and a crash selected](docs/logcat.png)

Each phone starts with its last 500 lines, then follows new ones. Lines are listed in the order they arrive, so the 500 older lines of a phone you tick come in as one block. Up to 20,000 lines are kept; the oldest are dropped after that. A phone that drops off (Wi-Fi lost, cable pulled, adb restarted) shows **Not connected** and picks up again on its own when it's back, starting after the last line it sent, so lines logged while it was away aren't lost as long as the phone still has them.

**Filtering.** Everything filters as you type:

- The **filter box** matches words against the tag and the message, ignoring case (**Aa** makes it match case). Every word has to match. Put `-` in front of a word to hide what it matches, and `|` between words to match either one. Field terms narrow it down:

  | Term | Shows |
  |---|---|
  | `timeout` | lines whose tag or message contains *timeout* |
  | `tag:OkHttp` | tags containing *OkHttp*; `tag=:OkHttp` is an exact match, `tag~:^Ok` a regular expression |
  | `-tag:chatty` | everything except tags containing *chatty* |
  | `msg~:user=\d+` | messages matching a regular expression |
  | `package:com.example` | lines from that app's processes |
  | `pid:1234`, `tid:1250` | one process or thread |
  | `level:W` | warnings and worse |
  | `dev:Pixel` | lines from phones whose name or serial contains *Pixel* |
  | `is:crash` | crashes, native crashes and ANRs, with their stack traces |
  | `is:stacktrace` | stack trace lines |
  | `age:5m` | lines from the last 5 minutes (`s`, `m`, `h`, `d`) |

  Quote values with spaces: `tag:"My Tag"`. With **.\*** on, the whole box is one regular expression, matched against the tag and the message. A broken expression is underlined in red and the last working filter stays in place. **?** shows the syntax.
- **V D I W E F** sets the lowest level shown.
- **App** shows only one app's processes, picked from the apps running on the ticked phones or typed. It keeps working when the app restarts with a new PID: adbqr watches ActivityManager's *Start proc* lines and reads each phone's process list as soon as streaming starts, whenever a line comes from a process it doesn't know yet, and every 5 seconds.
- **Highlight** shows every line and marks the ones that match instead of hiding the rest; Enter and Shift+Enter in the box (or the arrows) go to the next and previous match. **Filter** shows only the matches; **Context** adds up to 10 lines before and after each one, from the same phone, dimmed.
- **Right-click** a line to show only its tag, app or process, or to hide its tag.
- **Saved filters** on the left keep the filter box, level and app under a name. *Crashes and ANRs* and *Errors only* are built in.

![Filtering by app, with matches highlighted](docs/logcat-filter.png)

**Crashes.** adbqr spots Java crashes (`FATAL EXCEPTION`), native crashes (`Fatal signal`) and ANRs as they come in and lists them on the left with the app and the exception, newest first. Click one to jump to it. They're also marked in red in the strip beside the scrollbar, along with Highlight matches; click the strip to jump. The **Logcat** tab shows a count of new crashes while you're on the Devices tab.

**Reading and saving.** Click a line to see all of it below the list, with its phone, time, PID, TID, app and tag; Shift+click selects a range. **Copy** (or Ctrl+C) copies the selected lines, or every line shown if none are selected. **Save** writes the lines shown to `logcat-<date>-<time>.txt` in your Downloads folder. **Pause** freezes the list while lines keep arriving; **Resume** adds them. Scrolling up stops following new lines; the **Jump to bottom** button or End starts again. Untick **Jump to bottom** in the toolbar to never follow new lines; it's on by default and remembered. **Clear** removes every line so far; they don't come back when a phone reconnects or adbqr restarts, unless the phone's clock is set back to before the Clear. The phones keep streaming. With **Clear on phone too** ticked, Clear also erases the log on every ticked phone (`adb logcat -c`), including phones shared with you, so Android Studio and other tools lose those lines as well; untick it to leave the phones' own logs alone. It's on by default and remembered. Ctrl+F jumps to the filter box.

### Remote debugging

The **Remote** tab lets you run adb on your PC against a phone attached to someone else's PC on another network, with no port forwarding. Both PCs run adbqr and connect out to a relay server ([`relay/`](relay)) that you run yourself.

**Setting up.** Under **Relay server**, enter the relay's address (`wss://relay.example.com`) and its access key, and the name the other person should see. **Test connection** says whether the address or the key is wrong. Both people enter the same address and key. They're saved in `remote.json` in the app's config folder.

**Sharing a phone** (the person who has it). Pick a connected phone under **Share a phone** and click **Share**. It gets a 6-digit code, like `482 913`; read it to the person who'll debug it. The code stays the same until you click **New code**. The first time someone uses the code, adbqr asks *"<name> wants to debug <phone>: Allow / Deny"*, with their key's fingerprint, and flashes in the taskbar. Allowed PCs are listed under the phone and reconnect on their own later; **Revoke** removes one. While someone is connected, a banner on every tab shows who, for how long and how much data moved, with **Stop**. **Stop sharing** ends the sessions and takes the phone off the relay; **Share again** brings it back with the same code and allowed PCs.

By default nothing changes on the phone: adbqr answers the other PC's adb itself and passes everything to your own adb, so the phone can be on USB, Wi-Fi or Wireless debugging. Ticking **Use adb tcpip** connects them to the phone's own adbd instead, with `adb tcpip 5555`; the phone then also asks to allow their PC, but port 5555 is open on the phone's network while it's shared (adbqr runs `adb usb` when sharing stops or the box is unticked, as soon as the phone is connected and no one is connected through adb tcpip).

**Connecting to a shared phone** (the developer). Enter the code under **Connect to a shared phone**. Once the owner allows it, the phone is listed under **Remote phones** and adb has it as `127.0.0.1:<port>`, the same port every time: run any adb command with `-s 127.0.0.1:<port>`, use it from Android Studio, or tick it in the Logcat tab, where it's marked *Remote* with its owner's name. **Control screen** opens its screen in [scrcpy](https://github.com/Genymobile/scrcpy) if that's installed. adbqr keeps it connected, also after the network or the relay drops, until you click **Disconnect**.

**Direct connections.** With **Connect directly when possible** on (in **Relay server**, on both PCs), each new connection first tries to reach the other PC directly over UDP, so data skips the relay: faster, and no relay bandwidth. That works on the same network and behind most home routers; when it doesn't, within a few seconds, the connection stays on the relay (and adbqr doesn't try again for 10 minutes). Remote phones and the banner say which way each connection goes. For PCs on different networks, the relay's UDP port must be reachable (see [`relay/README.md`](relay/README.md)).

**Security.** The two adbqr PCs encrypt everything end to end; the relay only passes along data it can't read. The code is turned into a key with SPAKE2, so it can't be guessed from recorded traffic, and a wrong code fails. After pairing, each PC knows the other's key, and the owner's adbqr only answers PCs it allowed. Every request, allow, deny, connection (with how much data moved) and revoke is written to `remote-audit.log` next to `remote.json`.

### Other controls

- **Devices**, **Logcat** and **Remote** (top bar) switch between pairing and managing phones, reading their logs, and remote debugging. adbqr opens on the tab you used last.

- **adb** (top bar): the adb that's in use. Click **Change** to point at a different `adb` or platform-tools folder.
- **Show adb log** (bottom): every adb command adbqr ran and what it printed, with **Copy** and **Clear**. Useful when something goes wrong.
- The refresh button next to **Devices** updates the list right away instead of waiting for the next 2-second refresh.

The window follows the system's light or dark theme.

## Requirements

- Android 11 or newer (that's when wireless debugging was added)
- [Android SDK Platform-Tools](https://developer.android.com/tools/releases/platform-tools) 34 or newer. adb is looked up on `PATH`, then `ANDROID_HOME` / `ANDROID_SDK_ROOT`, then the default Android Studio SDK folder.
- Phone and computer on the same Wi-Fi network

## Install

**Windows:** download [`adbqr.exe`](https://github.com/adityawibisana/ADB-Wifi-Solver/releases/latest/download/adbqr.exe) from the [latest release](https://github.com/adityawibisana/ADB-Wifi-Solver/releases/latest). It's a single file with nothing to install; double-click to run. It draws its window with Microsoft Edge WebView2, which comes with Windows 10 and 11.

**Any platform**, with [Rust](https://rustup.rs) installed:

```
cargo install --git https://github.com/adityawibisana/ADB-Wifi-Solver
```

Or build it from source:

```
git clone https://github.com/adityawibisana/ADB-Wifi-Solver
cd ADB-Wifi-Solver
cargo build --release
```

The app ends up in `target/release/adbqr` (`adbqr.exe` on Windows). No Node.js or Tauri CLI is needed: the UI is plain HTML, CSS and JavaScript in [`ui/`](ui), embedded into the executable at build time.

- **Windows:** the C runtime is linked statically, so the .exe runs on its own.
- **macOS:** nothing extra beyond Xcode's command line tools.
- **Linux:** building needs WebKitGTK and its development packages. On Debian or Ubuntu: `sudo apt install libwebkit2gtk-4.1-dev build-essential libssl-dev librsvg2-dev`. For other distributions, see [Tauri's prerequisites](https://v2.tauri.app/start/prerequisites/#linux).

## Troubleshooting

- **Nothing happens after scanning.** Check that the phone and the PC are on the same Wi-Fi, not a guest network. adbqr looks for the phone over mDNS (UDP 5353) both through adb and by itself, so it still pairs when adb's own mDNS has stopped working. If neither finds the phone, make sure your firewall allows adb on this network. On Windows, the network should be set to *Private*. When the wait drags on, adbqr shows a firewall warning; click it for step-by-step help, or **Allow adb through the firewall** to let adbqr do it. That adds an inbound rule named `adb (adbqr)` for this adb on private networks and removes rules that block adb (Windows saves those when its "allow access?" prompt is cancelled). Windows asks for administrator approval first.
- **Android Studio or an emulator briefly loses its connection (macOS).** macOS can cut a long-running adb server off from the local network after the app that started it closes. When adbqr can reach the phone but adb can't, it restarts the adb server and tries again on its own; other adb tools reconnect by themselves.
- **Find can't find a paired phone.** Check that Wireless debugging is on and the phone is on the same Wi-Fi as the PC. Guest networks and some office networks stop devices from reaching each other, and then nothing on the PC can reach the phone.
- **A disconnected phone comes back.** For phones listed by mDNS name, Disconnect turns off Wireless debugging; if it's turned back on, adb reconnects. Check the adb log for what happened.
- **"The adb server isn't responding."** The adb server stopped answering, so every adb command hangs, including those from Android Studio. Click **Restart adb server**: it runs `adb kill-server`, force-kills the server process if that doesn't work, and starts a new one. Other adb tools reconnect on their own.
- **Remote connections always go through the relay.** Direct connections need **Connect directly when possible** on both PCs and the relay's UDP port reachable. On Windows, the first direct connection may make Windows ask whether adbqr can use the network; if that was cancelled, direct connections from other networks are blocked (allow adbqr in *Allow an app through firewall*). Each connection still works through the relay.
- **Something else.** Open **Show adb log** to see every adb command and what it printed.

## How it works

1. Generates a random service name and password and shows them as a `WIFI:T:ADB;S:<name>;P:<password>;;` QR code, the same format Android Studio uses.
2. After the scan, the phone advertises an `_adb-tls-pairing` mDNS service under that name. adbqr waits for it to appear in `adb mdns services`, and looks for it with its own mDNS client at the same time; whichever finds it first is used.
3. Runs `adb pair <addr> <password>`.
4. Waits for the phone's `_adb-tls-connect` service and runs `adb connect` if adb doesn't connect on its own.

Phones under **Available on Wi-Fi** come from both adb's mDNS and adbqr's own. Finding paired phones without adb's mDNS is in [`src/finder.rs`](src/finder.rs), with the mDNS client in [`src/mdns.rs`](src/mdns.rs), the ARP, gateway and port-scan helpers in [`src/net.rs`](src/net.rs), and the remembered phones in [`src/history.rs`](src/history.rs).

The Logcat tab runs `adb -s <serial> logcat -v threadtime -T 500` for each ticked phone and `ps -A -o PID,NAME` when streaming starts, when a line's PID isn't known yet and every 5 seconds ([`src/logcat.rs`](src/logcat.rs)). The page gets new lines as they arrive (at most about 30 times a second) and does all the filtering itself ([`ui/logcat.js`](ui/logcat.js)), drawing only the rows on screen.

Remote debugging is in [`src/remote/`](src/remote): the relay client and settings, the end-to-end encryption ([`e2e.rs`](src/remote/e2e.rs): SPAKE2, then Noise `XXpsk3` to pair and `IK` for tunnels), the owner's side ([`share.rs`](src/remote/share.rs)), the developer's side ([`connect.rs`](src/remote/connect.rs)), the direct path over QUIC with UDP hole punching ([`direct.rs`](src/remote/direct.rs)) and the adbd stand-in that carries adb's device protocol to the owner's adb server ([`bridge.rs`](src/remote/bridge.rs)). The relay is its own crate in [`relay/`](relay), and what both sides share is in [`proto/`](proto).

The window is built with [Tauri](https://tauri.app). The Rust side ([`src/`](src)) runs adb and does the pairing; the page in [`ui/`](ui) fetches the app's state from it and redraws whenever it changes.

## License

[MIT](LICENSE)
