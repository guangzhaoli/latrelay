<div align="center">

# LatRelay

**Ultra-low-latency LAN audio relay for gaming.**

Stream system audio or a microphone from one computer to another on your local network — macOS and Windows, either direction.

[![Release](https://img.shields.io/github/v/release/guangzhaoli/latrelay)](https://github.com/guangzhaoli/latrelay/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-lightgrey)

<img src="docs/receive-dark.png" width="49%" alt="Receive page, dark mode"> <img src="docs/send-light.png" width="49%" alt="Send page, light mode">

</div>

## Features

- **Game audio to another device** — capture what one machine plays, listen on another's headphones.
- **Remote microphone** — send a mic and play it into a virtual cable, so Discord, in-game voice or OBS can use it as an input.
- **Built for latency** — uncompressed 16-bit PCM over UDP, sent straight from the capture callback; adaptive jitter buffer starting at 1 ms; clock drift corrected by windowed-sinc resampling instead of dropping frames.
- **Mic processing** — RNNoise denoise, echo cancellation (WebRTC AEC3) and automatic gain (AGC2), all sharing one 10 ms block; off by default.
- **Just works** — auto discovery, pairing PIN, multiple listeners, 5.1/7.1 downmix, auto-reconnect, follows the system default output.
- **Native feel** — menu bar / tray control, launch at login, light and dark themes, English and 简体中文.

## Install

Download the latest build from [**Releases**](https://github.com/guangzhaoli/latrelay/releases/latest).

| Platform | Package | Notes |
|---|---|---|
| macOS 14.2+ | `LatRelay-<version>-macos-universal.zip` | Move `LatRelay.app` to Applications. The app is not notarized: allow it under **System Settings → Privacy & Security**, or run `xattr -dr com.apple.quarantine /Applications/LatRelay.app`. |
| Windows 10/11 x64 | `LatRelay-<version>-windows-x64.zip` | Unzip anywhere and run `LatRelay.exe`. Unsigned: on SmartScreen choose **More info → Run anyway**. |

## Quick start

1. On the machine with the audio, open **Send** and press **Start sending**.
2. On the other machine, open **Receive**, pick the sender and press **Connect**.

LatRelay uses UDP port `47800`. On Windows, allow it on **Private networks** when the firewall asks.

**Use it as a microphone:** install a virtual cable on the receiving machine — [VB-CABLE](https://vb-audio.com/Cable/) on Windows, [BlackHole](https://github.com/ExistentialAudio/BlackHole) on macOS — set it as LatRelay's output, then select its input side as the mic in your app. On macOS, the first output to BlackHole triggers a Microphone permission prompt — allow it, or you'll get silence.

## Latency presets

| Preset | Device buffer | Jitter buffer from | Good for |
|---|---|---|---|
| Extreme | 16 frames | 1 ms | Wired network, light CPU load |
| **Low latency** (default) | 32 frames | 2 ms | Most setups |
| Balanced | 64 frames | 5 ms | Typical Wi-Fi |
| Stable | 128 frames | 15 ms | Poor Wi-Fi, older machines |

Except for *Custom*, the jitter buffer grows only after a real dropout and shrinks again once the network settles.

## Performance

Measured with `latrelay echo`, which times a click through the full path and back (digital loopback, no acoustic path).

| Path | Median round trip |
|---|---|
| macOS, same machine, *Low latency* | **3.8 ms** |
| macOS, same machine, *Extreme* | **3.1 ms** |
| Windows, same machine (10 ms audio engine period) | 23–30 ms |

Numbers come from one Mac and one Windows desktop. On Windows, optional **exclusive-mode output** bypasses the system mixer and reports about 6 ms of output latency, against a 10 ms engine period in shared mode. On Wi-Fi, AirDrop's AWDL interface can stall packets every ~0.5 s, so on macOS LatRelay turns it off while running (asks for an administrator password at launch; restored on quit; switch off under *Settings → Network*).

## Command line

The same binary is a CLI when given a subcommand (on Windows use `latrelay-cli.exe`):

```bash
latrelay devices                               # list sources and outputs
latrelay send                                  # send system audio
latrelay send --mic --source "MacBook Pro Microphone"
latrelay recv                                  # find and connect to the first sender
latrelay recv 192.168.1.10 --output "CABLE Input"
latrelay reflect 192.168.1.10                  # on B: reflect audio back to A
latrelay echo 192.168.1.20                     # on A: measure the round trip through B
```

Run `latrelay <command> --help` for all options.

## Build from source

Requires Rust 1.95+.

```bash
cargo build --release                       # target/release/latrelay
bash scripts/bundle_macos.sh                # macOS: dist/LatRelay.app (needed for audio permissions)
UNIVERSAL=1 bash scripts/bundle_macos.sh    # macOS: Apple silicon + Intel (rustup target add x86_64-apple-darwin)
```

Cross-compile the Windows build from macOS with [cargo-xwin](https://github.com/rust-cross/cargo-xwin):

```bash
rustup target add x86_64-pc-windows-msvc
XWIN_ACCEPT_LICENSE=1 cargo xwin build --release --target x86_64-pc-windows-msvc
```

Set `LATRELAY_UPDATE_URL=github:<owner>/<repo>` at build time to bake in an update source.

## Limitations

- LAN only, by design: audio is uncompressed (~1.6 Mbps for 48 kHz stereo). No Opus yet.
- RNNoise denoise works at 48 kHz only.
- Echo cancellation only removes audio played by the local LatRelay receiver.
- Builds are unsigned; the universal macOS build has been tested on Apple silicon only.

## License

[MIT](LICENSE)
