# remote-desktop

Open and control any of your computers from any other, Windows or Linux, on the same network. Text
stays pixel-exact, and the picture follows within a few milliseconds.

**[Open remote.adri-web.dev](https://remote.adri-web.dev)** on each computer and click Install. They
then all show up on that page; click one to open it. The first time, click "Let a new device in" on the
page of that computer, and type the PIN it shows. From then on both can open each other.

## What it does

- Shows the other computer's main screen, any other one, or all of them together, in tabs with the
  monitors' names.
- Mouse, keyboard with the other computer's own layout, and system shortcuts such as Alt+Tab in full
  screen.
- **Free mouse**: the pointer crosses from the screen you see to the other computer's other monitors. Its
  own mouse and keyboard keep working at the same time. In a window, push on past the edge to get out; in
  full screen, rest at the top edge. It can be switched off in the options.
- Clipboard text both ways, files both ways, and sound.
- Nothing stays on top of either screen. In full screen, rest the pointer at the top edge for the tabs.
- Reconnects by itself, and keeps both computers awake while connected.
- Updates itself.

| Keys | |
| --- | --- |
| Ctrl+Alt | Gets the mouse back here |
| Ctrl+Alt+Shift+F1 | Options |
| Ctrl+Alt+Shift+F2 | Next screen |
| Ctrl+Alt+Shift+F3 | Sound on or off |
| Ctrl+Alt+Shift+F4 | Close |
| Ctrl+Alt+Shift+F11 | Full screen |
| Ctrl+Alt+Shift+F12 | Send system keys or keep them here |

## What it needs

| | To open others | To be opened |
| --- | --- | --- |
| Windows 10 or 11, 64-bit | yes | yes |
| Linux on X11, 64-bit | yes | yes |
| Linux on Wayland, 64-bit | yes | with GNOME or KDE Plasma |

Nobody has to know which of the two a Linux desktop uses; the program finds out. Tested on Windows 10, on
GNOME 46, Xfce and Openbox with X11, and on GNOME 46 and Sway with Wayland. Being opened on KDE Plasma with
Wayland uses the same interface as on GNOME but has not been tried yet.

The computers have to be on the same network, or both on Tailscale (use "Connect with its address").

## What it cannot do yet

- Show a computer before somebody has signed in, its lock screen or administrator prompts, or send
  Ctrl+Alt+Del.
- Wake a computer that sleeps.
- Reach a computer from another network without Tailscale.
- On Wayland, somebody has to allow it on that computer's own screen, once. In GNOME, turn on "Allow Remote
  Interaction", choose the screens, then Share. While it is open, GNOME shows its own small sharing icon.
  X11 has neither.
- Two devices watching one computer at once, folders, and pictures on the clipboard.

## How it is protected

- The two computers talk directly, encrypted with the Noise protocol. No server is involved.
- A new device can only ask to be paired in the five minutes after somebody clicks "Let a new device in" on
  this computer's page. At any other time nobody can make a PIN appear.
- Pairing uses a PIN that works once (SPAKE2, so listening in does not help to guess it). Afterwards both
  computers can open each other, with full control, until they are removed on the page.
- Only the local network and Tailscale addresses are answered.
- The web page talks to the program through `127.0.0.1`, which answers that page only.
- Updates come from the site and are installed only with a valid signature, and only when they are newer.
  A version that does not start is undone.

## Building

`python package.py` builds both programs and puts the page and all downloads in `dist/`. It runs on
Windows with Rust, its `x86_64-unknown-linux-gnu` target, Zig, and
`cargo install cargo-zigbuild cargo-generate-rpm`.

Releases are signed. For your own, make a key with `cargo run --features dev -- new-key FILE`, put the
line it prints in `src/update.rs` as `KEY`, and name the file in `REMOTE_DESKTOP_KEY`. Keep the file: without
it, installed programs accept no more updates.

To host the page yourself, change `SITE` in `src/agent.rs` and `package.py`, and the address in
`src/ui.rs`, then serve `dist/` over HTTPS.

`cargo test --features dev` runs the tests. On Windows, `remote-desktop selftest` streams the real screen to
a second process and checks every pixel.

The interface uses the [Inter](https://rsms.me/inter/) typeface, under the SIL Open Font License
([text](assets/Inter-LICENSE.txt)).