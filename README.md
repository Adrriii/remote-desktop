# remote-desktop

See and control a Windows PC from a Linux computer on the same network. Text stays pixel-exact, and
the picture follows within a few milliseconds.

**[Open remote.adri-web.dev](https://remote.adri-web.dev)** on both computers and click Install. Your
PC then shows up on that page on the Linux side; click it to open it. The first time, type the PIN the
PC shows.

## What it does

- Shows the PC's main screen, any other one, or all of them together, in tabs with the monitors' names.
- Mouse, keyboard with the PC's own layout, and system shortcuts such as Alt+Tab in full screen.
- **Free mouse**: the pointer can leave the screen you see for the PC's other monitors. The PC's own
  mouse and keyboard keep working at the same time.
- Clipboard text both ways, files both ways, and the PC's sound.
- Nothing stays on top of either screen. In full screen, rest the pointer at the top edge for the tabs.
- Reconnects by itself.

| Keys | |
| --- | --- |
| Ctrl+Alt | Gets the mouse back when Free mouse is on |
| Ctrl+Alt+Shift+F1 | Options |
| Ctrl+Alt+Shift+F2 | Next screen |
| Ctrl+Alt+Shift+F3 | Sound on or off |
| Ctrl+Alt+Shift+F4 | Close |
| Ctrl+Alt+Shift+F11 | Full screen |
| Ctrl+Alt+Shift+F12 | Send system keys or keep them here |

## What it needs

- PC: Windows 10 or 11, 64-bit.
- Viewer: 64-bit Linux with a Wayland desktop. Tested on GNOME and Sway.
- Both on the same network, or both on Tailscale (use "Connect with its address").

The PC has to be signed in: the lock screen and administrator prompts cannot be shown yet, and
Ctrl+Alt+Del cannot be sent.

## How it is protected

- The two computers talk directly, encrypted with the Noise protocol. No server is involved.
- Pairing uses a PIN that works once (SPAKE2, so listening in does not help to guess it).
- Windows lets only the local network and Tailscale addresses reach the program.
- The web page talks to the program through `127.0.0.1`, which answers that page only.

## Building

`python package.py` builds both programs and puts the page and all downloads in `dist/`. It runs on
Windows with Rust, its `x86_64-unknown-linux-musl` target, and `cargo install cargo-generate-rpm`.

To host the page yourself, change `SITE` in `src/agent.rs` and `package.py`, and the address in
`src/ui.rs`, then serve `dist/` over HTTPS.

`cargo test --features dev` runs the tests. `remote-desktop selftest` streams the PC's real screen to a
second process and checks every pixel.

The interface uses the [Inter](https://rsms.me/inter/) typeface, under the SIL Open Font License
([text](assets/Inter-LICENSE.txt)).
