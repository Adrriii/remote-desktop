# remote-desktop

Open and control any of your computers from any other, Windows or Linux, at home or from anywhere. Text
stays pixel-exact, and on the same network the picture follows within a few milliseconds.

**[Open remote.adri-web.dev](https://remote.adri-web.dev)** on each computer, click Install and sign in to
your account, once. They then all show up on that page; click one to open it. An account there takes an invite
from the site's owner; [your own site](#building) needs none from anybody.

It also works without an account: click "Let a new device in" on the page of one computer, open it from
the other, and type the PIN it shows. From then on both can open each other.

## What it does

- Shows the other computer's main screen, any other one, or all of them together, in tabs with the
  monitors' names.
- Mouse, keyboard with the other computer's own layout, and system shortcuts such as Alt+Tab in full
  screen.
- **Free mouse**: the pointer crosses from the screen you see to the other computer's other monitors. Its
  own mouse and keyboard keep working at the same time. In a window, push on past the edge to get out; in
  full screen, rest at the top edge. It can be switched off in the options.
- Works from the moment the computer has started, before anybody signs in: the sign-in screen, the lock
  screen, administrator prompts, and Ctrl+Alt+Del on Windows.
- Wakes a sleeping computer when you open it, if its hardware allows that.
- Clipboard text both ways, files both ways, and sound.
- Nothing stays on top of either screen. In full screen, rest the pointer at the top edge for the tabs.
- Bridges short gaps in the network, reconnects by itself, and keeps both computers awake while connected.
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
| Linux on Wayland, 64-bit | yes | yes |

Nobody has to know which of the two a Linux desktop uses; the program finds out. Tested on Windows 10, on
GNOME 46, Xfce and Openbox with X11, and on GNOME 46 and Sway with Wayland. On Wayland the picture comes
straight from the graphics card, so nobody has to allow it on the screen. That does not depend on the desktop,
but being opened has only been tried on GNOME. Where a card's picture cannot be read, GNOME and KDE Plasma ask on
the screen instead, once.

Waking needs a computer that listens for it while it sleeps ("wake on LAN", mostly those with a network cable),
and another computer of yours that is on in the same network.

While connected over Wi-Fi, the program keeps the card from saving power, which delays and sometimes interrupts the
picture, and sets it back afterwards. When the card changes to another access point or band, the picture is back as
soon as the card is. On Linux both take the service ("Turn on").

Computers in the same account reach each other from any network, with nothing to set up on the router. The
connection is direct wherever the networks allow it. Some company, hotel and mobile networks do not; it then
goes through the server, still encrypted between the two computers but slower, and a message says so.
Without an account they have to be on the same network, or both on Tailscale (use "Connect with its
address").

## What it cannot do yet

- Open a computer whose disk asks for a password before the system starts.
- More than one person's devices on the same computer: it belongs to whoever installed it.
- Two devices watching one computer at once, folders, and pictures on the clipboard.

## How it is protected

- The two computers talk directly, encrypted with the Noise protocol. Where no direct way exists, the server
  passes on what it cannot read.
- To find a direct way from another network, both ask Cloudflare or Google (STUN) for their own internet
  address and tell each other through the server, encrypted with the account's secret. Those two see an
  address asking, and nothing else. Only devices of the account can ask for this, and what connects then has
  to prove itself like on the local network.
- An account is a random secret that only its devices know. The device list is encrypted with it, and each
  connection uses a key made from the two devices' own keys on that list (X25519). The server keeps the
  secret only sealed with a key made from the password (Argon2id, on your computer). So whoever runs or
  steals the server can neither read the list nor add a device to it. It does see internet addresses and
  when devices are on, and could try to guess passwords, so take a good one.
- Whoever knows the password can sign in and then open all the computers. The others show a message when a
  device is added. A removed one is signed out and disconnected at once. There is no second factor.
- A forgotten password can be replaced on any computer that is still signed in, and nowhere else.
- Without an account, a new device can only ask to be paired in the five minutes after somebody clicks "Let a new device in" on
  this computer's page. At any other time nobody can make a PIN appear.
- That pairing uses a PIN that works once (SPAKE2, so listening in does not help to guess it). Afterwards both
  computers can open each other, with full control, until they are removed on the page.
- Nobody else gets an answer: outside of that, only the local network and Tailscale addresses do.
- Sign-in screens and administrator prompts are out of reach for ordinary programs, so a small service shows
  and controls them. It is part of the system, needs an administrator once, and answers only the program of
  the person who installed it. Whoever can open the computer can answer its administrator prompts.
- To explain a hang afterwards, a computer that was opened keeps notes in `health.txt` next to its settings: when
  a connection started and ended, how long each step took, how busy both computers were, and how strong the Wi-Fi
  was and when it changed (never its name). Nothing of what is
  shown, typed or running, and it stays on these two computers.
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

`server/` keeps the accounts, one small file each: `remote-desktop-server PORT FOLDER` listens on
127.0.0.1 for a web server that does HTTPS and passes `/api/` on to it, as in
[server/apache.conf](server/apache.conf) and [server/remote-desktop.service](server/remote-desktop.service).

The first account made on it is the owner's, so make yours right after starting it. From then on others need
an invite link, which the owner makes on the page under "Other people". It works once, for seven days.
`remote-desktop-server invite FOLDER` prints the code for one as well, to put after `/#invite=`.

To host the page yourself, change `SITE` in `src/agent.rs` and `package.py`, and the address in
`src/ui.rs`, then serve `dist/` over HTTPS.

`cargo test --features dev` runs the tests. On Windows, `remote-desktop selftest` streams the real screen to
a second process and checks every pixel.

The interface uses the [Inter](https://rsms.me/inter/) typeface, under the SIL Open Font License
([text](assets/Inter-LICENSE.txt)).