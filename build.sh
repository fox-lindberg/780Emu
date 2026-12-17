#!/usr/bin/env bash
set -euo pipefail

echo "=== 780Emu (cd780emu) Cross-Platform Build Script ==="

OS_NAME="$(uname -s)"

install_rust_if_missing() {
    if ! command -v cargo >/dev/null 2>&1; then
        echo "[1/3] Rust/Cargo not found. Installing via rustup..."
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
        # shellcheck disable=SC1091
        source "$HOME/.cargo/env"
    else
        echo "[1/3] Rust/Cargo found: $(rustc --version)"
    fi
}

install_macos_deps() {
    echo "[2/3] Detected macOS."
    if ! xcode-select -p >/dev/null 2>&1; then
        echo "Installing Xcode Command Line Tools..."
        xcode-select --install || true
    fi
    if command -v brew >/dev/null 2>&1; then
        if ! brew list libcdio >/dev/null 2>&1; then
            echo "Installing optional GNU libcdio via Homebrew (for physical CD playback)..."
            brew install libcdio || true
        fi
        if ! command -v cmake >/dev/null 2>&1; then
            echo "Installing cmake via Homebrew (for building libaaruformat)..."
            brew install cmake || true
        fi
    else
        echo "Note: Homebrew not found; skipping optional libcdio (all image formats still work in pure Rust)."
    fi
}

install_libaaruformat() {
    if [ -f "/usr/local/lib/libaaruformat.dylib" ] || [ -f "/opt/homebrew/lib/libaaruformat.dylib" ] || [ -f "/usr/local/lib/libaaruformat.so" ]; then
        echo "[2.5/3] libaaruformat already installed."
        return
    fi
    if ! command -v cmake >/dev/null 2>&1 || ! command -v git >/dev/null 2>&1; then
        echo "Note: cmake or git not found; skipping libaaruformat build."
        return
    fi
    echo "[2.5/3] Building and installing libaaruformat..."
    TMP_DIR="$(mktemp -d)"
    if git clone --depth 1 --recursive --shallow-submodules https://github.com/aaru-dps/libaaruformat.git "$TMP_DIR/libaaruformat"; then
        cmake -S "$TMP_DIR/libaaruformat" -B "$TMP_DIR/build" -DCMAKE_BUILD_TYPE=Release
        cmake --build "$TMP_DIR/build" -j"$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 4)"
        sudo cmake --install "$TMP_DIR/build" || true
    fi
    rm -rf "$TMP_DIR"
}

install_linux_deps() {
    echo "[2/3] Detected Linux."
    if command -v apt-get >/dev/null 2>&1; then
        echo "Installing build & audio/GUI dependencies via apt-get..."
        sudo apt-get update
        sudo apt-get install -y \
            build-essential pkg-config curl \
            libasound2-dev libgtk-3-dev libxkbcommon-dev \
            libx11-dev libxrandr-dev libxi-dev libgl1-mesa-dev \
            libcdio-dev
    elif command -v dnf >/dev/null 2>&1; then
        echo "Installing build & audio/GUI dependencies via dnf..."
        sudo dnf install -y \
            gcc gcc-c++ pkgconfig curl \
            alsa-lib-devel gtk3-devel libxkbcommon-devel \
            libX11-devel libXrandr-devel libXi-devel mesa-libGL-devel \
            libcdio-devel
    elif command -v pacman >/dev/null 2>&1; then
        echo "Installing build & audio/GUI dependencies via pacman..."
        sudo pacman -Sy --needed --noconfirm \
            base-devel pkgconf curl \
            alsa-lib gtk3 libxkbcommon libx11 libxrandr libxi mesa libcdio
    else
        echo "Warning: Unknown Linux package manager. Ensure ALSA, GTK3, X11/Wayland dev libs, and pkg-config are installed."
    fi
}

install_rust_if_missing

case "$OS_NAME" in
    Darwin)
        install_macos_deps
        ;;
    Linux)
        install_linux_deps
        ;;
    *)
        echo "Unsupported OS for build.sh: $OS_NAME (use build.bat on Windows)."
        exit 1
        ;;
esac

install_libaaruformat

echo "[3/3] Building 780Emu (cd780emu-gui) in release mode..."
cargo build --release -p cd780emu-gui

echo ""
echo "Build complete! Binary located at: target/release/cd780emu-gui"
echo "Run with: ./target/release/cd780emu-gui"
