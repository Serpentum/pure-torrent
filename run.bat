@echo off
chcp 65001 >nul
cd /d "%~dp0"
where cargo >nul 2>nul
if %errorlevel%==0 (
    cargo run --release --bin PureTorrent -- %*
) else if exist "target\release\PureTorrent.exe" (
    "target\release\PureTorrent.exe" %*
) else (
    echo Rust/Cargo не найден. Установите Rust или запустите готовый PureTorrent.exe.
)
pause
