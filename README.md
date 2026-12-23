# SideScreen

Use a Linux laptop as a sharp, fast screen for a Windows PC on the same network, with mouse,
keyboard, clipboard, sound and files. Written in Rust.

- **Sharp:** only changed parts of the screen are sent, pixel for pixel. Large photos and video
  go out as high-quality JPEG while moving and become exact once they settle. The PC sends a
  checksum of the picture when it is still, and the viewer asks again if it ever differs.
- **Low delay:** at most two frames are on their way at once. Newer content replaces what is
  waiting, so a slow moment costs frames, not delay.
- **Private:** traffic goes directly between the two machines and is encrypted
  (Noise NNpsk0, AES-GCM). Devices pair once with a 6-digit PIN (SPAKE2). Only private network
  addresses are accepted.

## Set up

1. On the PC, open the web page, download `SideScreen.exe`, run it and choose Yes.
2. On the laptop, open the web page and paste the install command.
3. Click your PC on the page and type the PIN it shows. After that it is one click.

The PC shares a virtual display if it has one (for example from the Parsec Virtual Display Driver
or Virtual Display Driver). For the sharpest picture, give it the laptop panel's resolution.

## Keys in the viewer

Ctrl+Alt+Shift with:

| Key | Does |
| --- | --- |
| F1  | Help and live numbers |
| F2  | Next PC screen |
| F3  | Sound on or off |
| F4  | Close |
| F11 | Full screen |
| F12 | Keep Alt+Tab and Super on the laptop |

## Files

- Laptop to PC: `sidescreen send FILE...`
- PC to laptop: right-click a file, *Send to*, *Laptop (SideScreen)*, while the viewer is open.

Both arrive in Downloads and never replace an existing file.

## Limits

- The PC must be Windows, the laptop x86_64 Linux with Wayland.
- Text is the only clipboard format.
- Windows does not let a normal program show or control admin prompts, the lock screen or
  programs running as administrator.
- Uses TCP and UDP port 47820 on the PC, and 127.0.0.1:47821 on both for the web page.

## How the web page works

The page is static and knows nothing about your devices. It asks the program on the machine you
are using, at `127.0.0.1:47821`, which answers only `https://remote.adri-web.dev`. To host it
elsewhere, change `SITE` in `src/agent.rs` and the address in `web/install.sh`.

## Build

`./package.ps1` on Windows builds both programs and puts the finished site in `dist`.
`sidescreen selftest` streams the live screen to a second process and checks the result.
`sidescreen bench` measures capture and compression.
