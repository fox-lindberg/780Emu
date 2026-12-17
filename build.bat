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

echo [2/3] Building 780Emu (cd780emu-gui) in release mode...
cargo build --release -p cd780emu-gui
if errorlevel 1 (
    echo Build failed. Ensure Visual Studio C++ Build Tools are installed.
    exit /b 1
)

echo [3/3] Checking optional libaaruformat (for .aaruf / .aif support)...
if not exist "target\release\aaruformat.dll" (
    where cmake >nul 2>&1
    if not errorlevel 1 (
        where git >nul 2>&1
        if not errorlevel 1 (
            echo Building libaaruformat...
            set "AARU_TMP=%TEMP%\libaaruformat_build"
            if exist "!AARU_TMP!" rmdir /s /q "!AARU_TMP!"
            git clone --depth 1 --recursive --shallow-submodules https://github.com/aaru-dps/libaaruformat.git "!AARU_TMP!\src"
            if not errorlevel 1 (
                cmake -S "!AARU_TMP!\src" -B "!AARU_TMP!\build" -DCMAKE_BUILD_TYPE=Release
                cmake --build "!AARU_TMP!\build" --config Release
                if exist "!AARU_TMP!\build\Release\aaruformat.dll" (
                    copy /y "!AARU_TMP!\build\Release\aaruformat.dll" "target\release\aaruformat.dll" >nul
                ) else if exist "!AARU_TMP!\build\aaruformat.dll" (
                    copy /y "!AARU_TMP!\build\aaruformat.dll" "target\release\aaruformat.dll" >nul
                )
            )
            if exist "!AARU_TMP!" rmdir /s /q "!AARU_TMP!"
        )
    ) else (
        echo Note: cmake not found; skipping optional libaaruformat build.
    )
) else (
    echo Found target\release\aaruformat.dll
)

echo.
echo Build complete! Binary located at: target\release\cd780emu-gui.exe
echo Run with: target\release\cd780emu-gui.exe
endlocal
