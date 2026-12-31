# TwinX68.exe を組み立てて、このフォルダに置く：pwsh -File build.ps1
# GNU のリンカは日本語を含むフォルダを扱えないので、途中のファイルは一時フォルダに出す。
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path ([IO.Path]::GetTempPath()) 'twinx68-build' }
$cargoHome = $env:CARGO_HOME ? $env:CARGO_HOME : (Join-Path $HOME '.cargo')
# 組み立てた PC のフォルダ名を exe に残さない
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$env:CARGO_TARGET_DIR=target", "--remap-path-prefix=$root=.") -join [char]0x1f
Push-Location $root
try {
    cargo build --release --locked --bin twinx68
    if ($LASTEXITCODE -ne 0) { throw 'ビルドに失敗しました' }
} finally { Pop-Location }
$exe = Join-Path $root 'TwinX68.exe'
Copy-Item (Join-Path $env:CARGO_TARGET_DIR 'release\twinx68.exe') $exe -Force
python -X utf8 (Join-Path $root 'build\seticon.py') $exe (Join-Path $root 'build\icon')
if ($LASTEXITCODE -ne 0) { throw 'アイコンを入れられませんでした' }
"できました: $exe"
