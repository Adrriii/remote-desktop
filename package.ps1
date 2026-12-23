# Builds both programs and collects everything the web page needs in dist\.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
rustup target add x86_64-unknown-linux-musl
# Keeps this machine's user name and folders out of the published programs.
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE\.cargo=cargo --remap-path-prefix=$env:USERPROFILE\.rustup=rustup --remap-path-prefix=$PSScriptRoot=src"
cargo build --release --target x86_64-pc-windows-msvc --target-dir target\package
if ($LASTEXITCODE) { throw 'Windows build failed' }
cargo build --release --target x86_64-unknown-linux-musl --target-dir target\package
if ($LASTEXITCODE) { throw 'Linux build failed' }

New-Item -ItemType Directory -Force dist\dl | Out-Null
Copy-Item web\* dist -Force
Copy-Item target\package\x86_64-pc-windows-msvc\release\sidescreen.exe dist\dl\SideScreen.exe -Force
Copy-Item target\package\x86_64-unknown-linux-musl\release\sidescreen dist\dl\sidescreen-linux-x86_64 -Force

foreach ($f in Get-ChildItem dist\dl -File) {
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($f.FullName))
    if ($text -match [regex]::Escape($env:USERPROFILE) -or $text -match [regex]::Escape("Users\$env:USERNAME")) { throw "$($f.Name) contains a local path" }
}
Get-ChildItem dist -Recurse -File | ForEach-Object { '{0,8:n0} KB  {1}' -f ($_.Length / 1KB), $_.FullName.Substring($PSScriptRoot.Length + 1) }
