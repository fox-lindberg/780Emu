# 780Emu (`cd780emu`)

**780Emu** is a cross-platform **Red Book (CD-DA)**, **Yellow Book (CD-ROM)**, and **Orange Book (CD-R / CD-RW)** optical CD drive emulator and simulator written in Rust.

Named after the **780 nm** infrared laser diode used in Compact Disc drives, 780Emu combines accurate Redbook audio playback, raw subchannel decoding, CAV/CLV spindle physics, scratched-disc error concealment, hotswap TOC preservation, Orange Book burning, OS virtual drive mounting, and a local JSON-RPC IPC server for external emulators.

---

## Features

### Rainbow Book Support
- **Red Book (CD-DA):**
  - 44.1 kHz 16-bit stereo PCM playback resampled cleanly to your hardware's native sample rate (`cpal` + continuous 4-point cubic Hermite resampler).
  - Automatic or manual **50/15 µs De-emphasis** IIR filter (`Auto` from Q-subchannel / CUE `FLAGS PRE`, `On`, `Off`).
  - Full **Index 00 / Pregap & HTOA** (Hidden Track One Audio) playback with negative MSF countdown.
  - **Live P–W Subchannel** deinterleaving, Mode-1 Q-channel CRC-16 verification, and Q-channel synthesis for partial-metadata dumps.
  - **CD+G (R–W subchannel graphics)** 300×216 live overlay window.
- **Yellow Book (CD-ROM Mode 1 / Mode 2):**
  - Standard `.iso` (2048-byte) and raw 2352/2448-byte Mode 1 & Mode 2 / XA tracks.
  - Built-in **ISO-9660 File Browser** (`VIEW TOC/SUB → FILES`) including multisession / CD-Extra discs.
  - Toggleable **Mute Data Tracks** (mute data tracks or listen to raw 2352-byte data sectors as PCM).
- **Orange Book (CD-R / CD-RW):**
  - Create blank **CD-R (74m / 80m)** and **CD-RW (80m)** `.reborange` images with **ATIP** metadata (media type, capacity, rated max speed, free sectors, session count).
  - **Drag-and-drop** files/folders (preserving nested folder trees and empty directories!) or `.wav` audio tracks, or use `Stage Files...` / `Stage Folder...`.
  - Two write modes: **Simulated Burn Speed** (paced with Lead-In / Lead-Out delays and live progress bar) or **Unthrottled** (full disk I/O speed).
  - Multisession **Open Session**, **Finalize**, and **Erase CD-RW** support, plus an optional **Legacy CD-DA Player Mode** toggle that rejects blank/open discs.

### Drive Physics, Hotswap & Error Handling
- **Hotswap (Preserve TOC):** Swap the underlying disc image/sector source without unloading the previous Table of Contents, track boundaries, or metadata.
- **CLV & CAV/P-CAV Spindle Inertia:**
  - `1.0x` runs true **CLV** (~500 RPM inner edge → ~200 RPM outer edge) with realistic spin-up, `SPINNING_UP → LOCKING → PLAYING` gating, `PAUSE` (keeps spinning) vs `STOP` (coasts down).
  - `>1.0x` (up to `52x`) uses **CAV** scaling where effective read speed rises with disc radius, plus **Mute**, **Cue/Review Scrub**, **ESP Anti-Shock Burst** (8s RAM buffer), or **Pitch-Shifted** audio modes, and **Manual RPM Override**.
- **Automatic Downshifting & Scratched-Disc Recovery:**
  - Steps down speed (`52x → 32x → 16x → 8x → 4x → 2x → 1x`) on read errors above `1x` (with optional clean-streak recovery).
  - 3-tier Redbook concealment (`1–2` bad sectors: smooth fade; `3–10` cluster: attenuated repeat/mute; `10+` dead patch: `SEEKING_RECOVERY` leap until Q-subchannel CRC recovers).
  - Built-in **Scratch / Fault Test** buttons (`Diag` tab) + **Foreign / DVD Rejection** (`>450,000` sectors or UDF `BEA01`/`NSR02`/`NSR03`).

### RAM Caching, OS Virtual Drive & IPC
- **RAM / Buffer Mode:** Switch on the fly between `Direct`, `Chunks (256)` lookahead, or `Full RAM` (loads entire disc + subchannels into memory).
- **OS Virtual Drive (`Mount to OS`):**
  - **macOS:** `hdiutil attach` / `mount_cd9660` (auto-opens Finder; mounts data tracks and audio-only CDs as lossless `TRACKnn.WAV` ISOs).
  - **Linux:** CDEmu + `/dev/vhba_ctl` (`cdemu load 0`) or `udisksctl loop-setup`.
  - **Windows:** WinCDEmu (`batchmnt`) or built-in PowerShell `Mount-DiskImage`.
- **Emulator IPC (`127.0.0.1:19750`):** JSON-RPC over TCP (`get_status`, `get_toc`, `play`, `pause`, `stop`, `eject`, `seek_lba`, `load_disc`, `hotswap_disc`, `read_sector`, `read_pcm_frames`).

---

## Supported Disc Formats (Pure Rust Built-in)

| Category | Format | Extensions |
| :--- | :--- | :--- |
| **Redumper Native** | Redumper Raw Archival | `.fulltoc`, `.scram`, `.subcode`, `.state`, `.toc` |
| **Full Archival** | Redumper / CloneCD | `.cue`/`.bin`/`.sub`, `.ccd`/`.img`/`.sub` |
| **Full Archival** | MAME CHD / Alcohol 120% | `.chd`, `.mds`/`.mdf`/`.mdx` |
| **Full Archival** | BlindWrite 5/6 / AaruFormat | `.b5t`/`.b5i`, `.b6t`/`.b6i`, `.aaruf`/`.aif` |
| **Partial Metadata** | CDRDAO / CDRWIN / ISO | `.toc`/`.bin`, `.cue`/`.bin`, `.iso` |
| **Partial Metadata** | Nero / DiscJuggler / Roxio | `.nrg`, `.cdi`, `.cif`, `.c2d` |
| **Writable** | Orange Book (780Emu) | `.reborange` |
| **Physical Drives** | Host Optical Drive | Optional `GNU libcdio` runtime library |

---

## Workspace Structure

```text
crates/
├── cd780emu-core     # MSF/LBA math, TOC, P–W subchannel & CD+G codecs, DSP, DriveSimulator
├── cd780emu-readers  # Pure-Rust parsers for all 12+ formats, ISO-9660 browser, Orange Book burner
├── cd780emu-audio    # cpal real-time output, 4-point cubic Hermite resampler, underrun diagnostics
├── cd780emu-ipc      # Local JSON-RPC TCP server (127.0.0.1:19750) for external emulators
├── cd780emu-vdrive   # Cross-platform OS virtual drive bridges (macOS, Linux, Windows)
└── cd780emu-gui      # egui/eframe Redumper-GUI-style frontend
```

---

## Quick Build Guide

### macOS & Linux (`build.sh`)
The included `build.sh` script automatically detects your OS/distro, installs Rust and required system dependencies (`Xcode CLT` / `libcdio` on macOS; `build-essential`, `pkg-config`, `libasound2-dev`, `libgtk-3-dev`, `libxkbcommon-dev`, `libcdio-dev` on Debian/Ubuntu, or equivalents on Fedora/Arch), and builds the release binary:

```sh
git clone https://github.com/fox-lindberg/780Emu/
chmod +x build.sh
./build.sh
```

To run immediately after building:
```sh
cargo run --release -p cd780emu-gui
```

### Windows (`build.bat`)
On Windows, ensure [Rust (rustup)](https://rustup.rs/) and the **Visual Studio C++ Build Tools** are installed, then double-click or run:

```bat
git clone https://github.com/fox-lindberg/780Emu/
build.bat
```

Or run directly with Cargo:
```bat
cargo run --release -p cd780emu-gui
```

---

## How to Use
1. **Load a Disc:** Click **BROWSE** (or drag & drop a disc image onto the window) to load `.cue`, `.ccd`, `.chd`, `.mds`, `.fulltoc`/`.scram`, `.iso`, `.nrg`, `.cdi`, etc., or select a physical optical drive from **DRIVE ▸**.
2. **Playback & Hotswap:** Use **▶ PLAY**, **⏸ PAUSE**, **■ STOP**, **⏏ EJECT**, or **⇄ HOTSWAP** (swaps the underlying sector source while keeping the previous TOC active).
3. **Inspect TOC, Subchannels & Files:** Click **VIEW TOC/SUB** to browse tracks, jump to any track/pregap, inspect live Q-subchannel CRC/control bits, or browse ISO-9660 files under **FILES**.
4. **Configure Drive, Speed, Orange Book & Virtual Drive:** Click **▼ OPTIONS** to access the **Drive**, **Speed**, **Orange**, **RAM/IPC**, and **Diag** tabs.
