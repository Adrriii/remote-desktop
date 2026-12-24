#!/usr/bin/env python3
"""Builds both programs and collects the web page and its downloads in dist/.

Runs on Windows. Needs the Rust target x86_64-unknown-linux-gnu, Zig, and
`cargo install cargo-zigbuild cargo-generate-rpm`. The tools may also be in target/tools.

Installed programs only take updates signed with the key whose public half is in src/update.rs. Its
other half is read from the file REMOTE_DESKTOP_KEY names, or ~/.remote-desktop-signing/key.
"""
import gzip, hashlib, io, json, os, shutil, subprocess, sys, tarfile, tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent
NAME = "remote-desktop"
WINDOWS, LINUX = "x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"
MAINTAINER = "Adrriii <Adrriii@users.noreply.github.com>"
SITE = "https://remote.adri-web.dev"
TIME = int(subprocess.run(["git", "log", "-1", "--format=%ct"], cwd=ROOT, capture_output=True, text=True).stdout or 0)
CARGO = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))
VERSION = CARGO["package"]["version"]
SUMMARY = CARGO["package"]["description"]
KEY = Path(os.environ.get("REMOTE_DESKTOP_KEY", Path.home() / ".remote-desktop-signing" / "key"))
os.environ["PATH"] = os.pathsep.join([str(ROOT / "target/tools/bin"), os.environ["PATH"]])
ZIG = ROOT / "target/tools/zig/Lib/site-packages/ziglang/zig.exe"
if ZIG.exists():
    os.environ.setdefault("CARGO_ZIGBUILD_ZIG_PATH", str(ZIG))
# Runs on every distribution from 2018 on.
OLDEST_GLIBC = "2.28"


def build(target):
    out = ROOT / "target" / f"package-{target}"
    home = Path.home()
    # Keeps this machine's user name and folders out of the published programs.
    maps = {home / ".cargo": "cargo", home / ".rustup": "rustup", ROOT: "src"}
    flags = [f"--remap-path-prefix={a}={b}" for a, b in maps.items()]
    if target == WINDOWS:
        # These flags replace the ones in .cargo/config.toml, which say the same.
        flags.append("-Ctarget-feature=+crt-static")
    env = os.environ | {"CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags), "CARGO_TERM_COLOR": "never"}
    how = ["build", "-q", "--release", "--target", target] if target == WINDOWS else ["zigbuild", "-q", "--release", "--target", f"{target}.{OLDEST_GLIBC}"]
    r = subprocess.run(["cargo", *how, "--target-dir", str(out)], cwd=ROOT, env=env)
    if r.returncode:
        sys.exit(f"{target}: build failed")
    return out / target / "release" / (NAME + (".exe" if target == WINDOWS else ""))


def notices():
    """The licence texts of everything that is compiled in."""
    out, seen = [f"{NAME} contains the following software.\n"], set()
    for target in (WINDOWS, LINUX):
        m = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target], cwd=ROOT, capture_output=True, check=True).stdout)
        used = {n["id"] for n in m["resolve"]["nodes"]}
        for p in m["packages"]:
            if p["id"] not in used or p["name"] == NAME or p["id"] in seen:
                continue
            seen.add(p["id"])
            folder = Path(p["manifest_path"]).parent
            texts = [f.read_text("utf-8", "replace").strip() for f in sorted(folder.iterdir()) if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE"))]
            out.append("\n\n".join([f"{'=' * 80}\n{p['name']} {p['version']}: {p['license']}\n{p['repository'] or ''}"] + texts))
    out.append(f"{'=' * 80}\nInter typeface\n\n" + (ROOT / "assets/Inter-LICENSE.txt").read_text("utf-8"))
    return "\n\n".join(out).replace("\r\n", "\n").encode()


# What the system does after installing or upgrading, before removing for good, and after that. Nothing
# here may fail the installation, such as inside a container without systemd.
UNIT = f"{NAME}.service"
UP = f"""# An earlier version may have been turned on from the page. The service of this package replaces that.
if grep -qs /usr/local/lib/{NAME}/ /etc/systemd/system/{UNIT}; then
  rm -f /etc/systemd/system/{UNIT} /var/lib/{NAME}/package
  rm -rf /usr/local/lib/{NAME}
fi
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload || true
  systemctl enable {UNIT} >/dev/null 2>&1 || true
  systemctl restart {UNIT} || true
else
  systemctl enable {UNIT} >/dev/null 2>&1 || true
fi
"""
DOWN = f"""systemctl disable --now {UNIT} >/dev/null 2>&1 || true
"""
GONE = f"""rm -rf /var/lib/{NAME}
if [ -d /run/systemd/system ]; then systemctl daemon-reload || true; fi
"""


def linux_files(program, licences):
    """What a Linux package puts where: path, content, mode."""
    text = lambda p: (ROOT / p).read_text("utf-8").replace("\r\n", "\n").encode()
    files = [
        (f"usr/bin/{NAME}", program.read_bytes(), 0o755),
        (f"usr/share/applications/{NAME}.desktop", text(f"linux/{NAME}.desktop"), 0o644),
        (f"etc/xdg/autostart/{NAME}-agent.desktop", text(f"linux/{NAME}-agent.desktop"), 0o644),
        (f"usr/lib/systemd/system/{UNIT}", text(f"linux/{UNIT}"), 0o644),
        (f"usr/share/doc/{NAME}/copyright", licences, 0o644),
    ]
    for size in (16, 24, 32, 48, 64, 128, 256):
        files.append((f"usr/share/icons/hicolor/{size}x{size}/apps/{NAME}.png", (ROOT / f"assets/icon-{size}.png").read_bytes(), 0o644))
    return files


def archive(files, prefix="./", first=()):
    """A .tar.gz owned by root, with every folder listed."""
    raw = io.BytesIO()
    with gzip.GzipFile(fileobj=raw, mode="wb", mtime=TIME) as z, tarfile.open(fileobj=z, mode="w", format=tarfile.GNU_FORMAT) as t:
        def add(name, data, mode, kind=tarfile.REGTYPE):
            i = tarfile.TarInfo(name)
            i.size, i.mode, i.type, i.mtime, i.uname, i.gname = len(data), mode, kind, TIME, "root", "root"
            t.addfile(i, io.BytesIO(data))
        for name, data, mode in first:
            add(name, data, mode)
        folders = sorted({str(p.as_posix()) for f in files for p in Path(f[0]).parents if str(p) != "."})
        for f in folders:
            add(f"{prefix}{f}/", b"", 0o755, tarfile.DIRTYPE)
        for name, data, mode in files:
            add(prefix + name, data, mode)
    return raw.getvalue()


def deb(files, to):
    log = f"{NAME} ({VERSION}) stable; urgency=medium\n\n  * See https://github.com/Adrriii/remote-desktop\n\n -- {MAINTAINER}  " + subprocess.run(["git", "log", "-1", "--format=%cD"], cwd=ROOT, capture_output=True, text=True).stdout.strip() + "\n"
    files = files + [(f"usr/share/doc/{NAME}/changelog.gz", gzip.compress(log.encode(), 9, mtime=0), 0o644)]
    control = f"""Package: {NAME}
Version: {VERSION}
Architecture: amd64
Depends: libc6 (>= 2.28)
Maintainer: {MAINTAINER}
Installed-Size: {sum(len(f[1]) for f in files) // 1024 + 1}
Recommends: curl | wget, zenity | kdialog, pulseaudio-utils | pipewire-bin, libnotify-bin, desktop-file-utils, hicolor-icon-theme
Section: net
Priority: optional
Homepage: {SITE}
Description: {SUMMARY}
 See and control your other Windows and Linux computers from this one, and
 this one from them: every screen, sharp text, sound, clipboard and files.
"""
    sums = "".join(f"{hashlib.md5(d).hexdigest()}  {n}\n" for n, d, _ in files)
    # Settings under /etc are the owner's to change, so upgrades must not overwrite them.
    conf = "".join(f"/{n}\n" for n, *_ in files if n.startswith("etc/"))
    # An upgrade calls these too, with other words.
    scripts = {"postinst": f'if [ "$1" = configure ]; then\n{UP}fi\n', "prerm": f'if [ "$1" = remove ]; then\n{DOWN}fi\n', "postrm": f'if [ "$1" = remove ] || [ "$1" = purge ]; then\n{GONE}fi\n'}
    head = archive([("control", control.encode(), 0o644), ("md5sums", sums.encode(), 0o644), ("conffiles", conf.encode(), 0o644)] + [(n, f"#!/bin/sh\n{s}exit 0\n".encode(), 0o755) for n, s in scripts.items()])
    with open(to, "wb") as o:
        o.write(b"!<arch>\n")
        for name, data in (("debian-binary", b"2.0\n"), ("control.tar.gz", head), ("data.tar.gz", archive(files))):
            o.write(f"{name:<16}{TIME:<12}{0:<6}{0:<6}{'100644':<8}{len(data):<10}`\n".encode() + data + b"\n" * (len(data) % 2))


def arch(files, to):
    info = f"""pkgname = {NAME}
pkgbase = {NAME}
pkgver = {VERSION}-1
pkgdesc = {SUMMARY}
url = {SITE}
builddate = {TIME}
packager = {MAINTAINER}
size = {sum(len(f[1]) for f in files)}
arch = x86_64
license = custom
backup = etc/xdg/autostart/{NAME}-agent.desktop
depend = glibc
optdepend = curl: automatic updates
optdepend = zenity: choosing files to send
optdepend = libpulse: sound
optdepend = libnotify: messages about received files
"""
    install = f"post_install() {{\n{UP}}}\npost_upgrade() {{\n{UP}}}\npre_remove() {{\n{DOWN}}}\npost_remove() {{\n{GONE}}}\n"
    Path(to).write_bytes(archive(files, "", [(".PKGINFO", info.encode(), 0o644), (".INSTALL", install.encode(), 0o644)]))


def rpm(files, to):
    tool = shutil.which("cargo-generate-rpm")
    if not tool:
        sys.exit("cargo-generate-rpm is missing: cargo install cargo-generate-rpm")
    # It reads a manifest, so it gets one of its own next to a copy of the files.
    stage = ROOT / "target" / "rpm"
    shutil.rmtree(stage, ignore_errors=True)
    q = json.dumps
    # An upgrade removes the version before, with another number.
    last = lambda s: f'if [ "$1" = 0 ]; then\n{s}fi\nexit 0'
    lines = ["[package]", f"name = {q(NAME)}", f"version = {q(VERSION)}", f"description = {q(SUMMARY)}", 'license = "LicenseRef-See-copyright-file"', f"homepage = {q(SITE)}", "[package.metadata.generate-rpm]", f"summary = {q(SUMMARY)}",
             f"post_install_script = {q(UP + 'exit 0')}", f"pre_uninstall_script = {q(last(DOWN))}", f"post_uninstall_script = {q(last(GONE))}", "assets = ["]
    for name, data, mode in files:
        (stage / name).parent.mkdir(parents=True, exist_ok=True)
        (stage / name).write_bytes(data)
        extra = ", config = \"noreplace\"" if name.startswith("etc/") else ", doc = true" if "/doc/" in name else ""
        lines.append(f"  {{ source = {q(name)}, dest = {q('/' + name)}, mode = \"{0o100000 | mode:o}\"{extra} }},")
    lines += ["]", "[package.metadata.generate-rpm.recommends]", 'curl = "*"', 'zenity = "*"', 'pulseaudio-utils = "*"', 'libnotify = "*"']
    (stage / "Cargo.toml").write_text("\n".join(lines) + "\n", "utf-8")
    subprocess.run([tool, "--auto-req", "disabled", "--arch", "x86_64", "--source-date", str(TIME), "-o", str(to)], cwd=stage, check=True)


def main():
    with ThreadPoolExecutor() as pool:
        jobs = pool.map(build, (WINDOWS, LINUX))
        licences = notices()
        windows, linux = jobs
    dist = ROOT / "dist"
    shutil.rmtree(dist, ignore_errors=True)
    get = dist / "download"
    get.mkdir(parents=True)
    for f in (ROOT / "web").iterdir():
        shutil.copy(f, dist)
    for size in (32, 256):
        shutil.copy(ROOT / f"assets/icon-{size}.png", dist)
    (dist / "licences.txt").write_bytes(licences)
    script = (dist / "app.js").read_text("utf-8")
    if "\u00e2\u20ac" in script or "\u00c3" in script:
        sys.exit("web/app.js was saved in the wrong encoding")
    mark = "const LATEST = 'dev';"
    assert script.count(mark) == 1
    (dist / "app.js").write_text(script.replace(mark, f"const LATEST = '{VERSION}';"), "utf-8", newline="\n")
    shutil.copy(windows, get / f"{NAME}.exe")
    shutil.copy(linux, get / f"{NAME}-linux")  # what installed Linux programs update to
    files = linux_files(linux, licences)
    deb(files, get / f"{NAME}.deb")
    arch(files, get / f"{NAME}.pkg.tar.gz")
    rpm(files, get / f"{NAME}.rpm")
    r = subprocess.run(["cargo", "run", "-q", "--features", "dev", "--", "sign-update", str(KEY), str(dist)], cwd=ROOT)
    if r.returncode:
        sys.exit("the update could not be signed")
    private = [str(Path.home()), str(Path.home()).replace("\\", "/"), "Users\\" + Path.home().name, "Users/" + Path.home().name]
    for f in (windows, linux, *(p for p in dist.rglob("*") if p.is_file())):
        data = f.read_bytes()
        for p in private:
            if p.encode() in data or p.encode("utf-16-le") in data:
                sys.exit(f"{f.name} contains a local path")
    for f in sorted(p for p in dist.rglob("*") if p.is_file()):
        print(f"{f.stat().st_size / 1024:8.0f} KB  {f.relative_to(dist).as_posix()}")


main()
