# Builds the plugin on Windows (Rust + rustup, MSVC and Windows SDK).
# Output: target\x86_64-pc-windows-msvc\release\vice-net.asi
# Use the local Microsoft toolchain if it is installed beside the workspace.
$localToolchain = Join-Path $PSScriptRoot '..\..\6IXM-BuildTools\env.ps1'
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue) -and (Test-Path $localToolchain)) {
    . $localToolchain
}
$target = "x86_64-pc-windows-msvc"
$installed = rustup target list --installed
if ($installed -notcontains $target) { rustup target add $target }
cargo build --release --target $target
if ($LASTEXITCODE) { exit $LASTEXITCODE }
Copy-Item "target\$target\release\vice_net_plugin.dll" "target\$target\release\vice-net.asi" -Force
Write-Host "target\$target\release\vice-net.asi -> copy it into the layer's mods folder beside ViceHook.dll"
