@echo off
setlocal enabledelayedexpansion

echo === 780Emu (cd780emu) Windows Build Script ===

where cargo >nul 2>&1
if errorlevel 1 (
    echo [1/2] Rust/Cargo not found.
    where winget >nul 2>&1
    if not errorlevel 1 (
        echo Attempting to install Rustup via winget...
        winget install -e --id Rustlang.Rustup --accept-package-agreements --accept-source-agreements
        set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
    ) else (
        echo Please install Rust from https://rustup.rs/ and Visual Studio C++ Build Tools, then re-run build.bat.
        exit /b 1
    )
) else (
    for /f "tokens=*" %%i in ('rustc --version') do echo [1/2] Found %%i
)

echo [2/2] Building 780Emu (cd780emu-gui) in release mode...
cargo build --release -p cd780emu-gui
if errorlevel 1 (
    echo Build failed. Ensure Visual Studio C++ Build Tools are installed.
    exit /b 1
)

echo.
echo Build complete! Binary located at: target\release\cd780emu-gui.exe
echo Run with: target\release\cd780emu-gui.exe
endlocal
