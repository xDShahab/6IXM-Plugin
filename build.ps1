# Builds the plugin on Windows (Rust + rustup, no Visual Studio needed: the crate uses raw-dylib).
# Output: target\x86_64-pc-windows-msvc\release\vice-net.asi
$target = "x86_64-pc-windows-msvc"
$installed = rustup target list --installed
if ($installed -notcontains $target) { rustup target add $target }
cargo build --release --target $target
if ($LASTEXITCODE) { exit $LASTEXITCODE }
Copy-Item "target\$target\release\vice_net_plugin.dll" "target\$target\release\vice-net.asi" -Force
Write-Host "target\$target\release\vice-net.asi -> copy it into the layer's mods folder beside ViceHook.dll"
