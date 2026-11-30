# Сборка релиза nibmym без личных данных в exe.
#
# Rust вшивает в бинарник полные пути к исходникам (для сообщений о панике):
# C:\Users\<имя>\.cargo\registry\..., C:\Users\<имя>\.rustup\..., путь к проекту.
# Здесь эти префиксы подменяются нейтральными через --remap-path-prefix.
# Сами пути вычисляются на месте, поэтому в скрипте нет ничего личного.
#
# Результат: dist\nibmym.exe (+ SHA256 рядом). Сборка идёт в отдельную папку
# target\dist, чтобы не пересобирать обычный target\release.

$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$home_ = $env:USERPROFILE
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $home_ '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $home_ '.rustup' }

# Порядок важен: если подходит несколько правил, rustc берёт ПОСЛЕДНЕЕ,
# поэтому общие префиксы — в начале, конкретные — в конце.
$remaps = @(
    "--remap-path-prefix=$home_=home",
    "--remap-path-prefix=$root=nibmym",
    "--remap-path-prefix=$rustupHome=rustup",
    "--remap-path-prefix=$cargoHome=cargo",
    "--remap-path-prefix=$cargoHome\git\checkouts=git",
    "--remap-path-prefix=$cargoHome\registry\src=crates"
)
# CARGO_ENCODED_RUSTFLAGS (разделитель 0x1F) — пути с пробелами не разваливаются.
$env:CARGO_ENCODED_RUSTFLAGS = $remaps -join [char]0x1F
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue

$target = Join-Path $root 'target\dist'
cargo build --release --target-dir $target
if ($LASTEXITCODE -ne 0) { throw "сборка не удалась" }

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$exe = Join-Path $dist 'nibmym.exe'
Copy-Item (Join-Path $target 'release\nibmym.exe') $exe -Force

# Проверка: в exe не должно остаться имени пользователя и локальных путей.
$bytes = [IO.File]::ReadAllBytes($exe)
$text = [Text.Encoding]::ASCII.GetString($bytes) + [Text.Encoding]::Unicode.GetString($bytes)
$leaks = @($env:USERNAME, $home_, $root) | Where-Object { $_ -and $text.Contains($_) }
if ($leaks) { throw "в exe остались личные строки: $($leaks -join ', ')" }

$hash = (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower()
"$hash  nibmym.exe" | Set-Content (Join-Path $dist 'nibmym.exe.sha256') -NoNewline
"Готово: $exe"
"SHA256: $hash"
