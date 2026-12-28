# Makes page.wasm again after a change in phone/src. Needs: rustup target add wasm32-unknown-unknown
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$env:RUSTFLAGS = "-C target-feature=+simd128 --remap-path-prefix $HOME=~"
cargo build --package pcsend-phone --target wasm32-unknown-unknown --release --locked
if ($LASTEXITCODE) { exit $LASTEXITCODE }
Copy-Item target/wasm32-unknown-unknown/release/pcsend_phone.wasm phone/page.wasm
