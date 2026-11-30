#!/usr/bin/env bash
# 构建 macOS 应用包 LatRelay.app（含麦克风 / 系统音频录制权限说明，ad-hoc 签名）。
# 用法：scripts/bundle_macos.sh            → dist/LatRelay.app
#       UNIVERSAL=1 scripts/bundle_macos.sh → 同时包含 Apple 芯片与 Intel（需先 rustup target add x86_64-apple-darwin）
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)

if [[ "${UNIVERSAL:-0}" == "1" ]]; then
  cargo build --release --target aarch64-apple-darwin
  cargo build --release --target x86_64-apple-darwin
  BIN=target/latrelay-universal
  lipo -create -output "$BIN" target/aarch64-apple-darwin/release/latrelay target/x86_64-apple-darwin/release/latrelay
else
  cargo build --release
  BIN=target/release/latrelay
fi

APP=dist/LatRelay.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/LatRelay"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>LatRelay</string>
  <key>CFBundleDisplayName</key><string>LatRelay</string>
  <key>CFBundleIdentifier</key><string>app.latrelay.LatRelay</string>
  <key>CFBundleExecutable</key><string>LatRelay</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSMicrophoneUsageDescription</key><string>LatRelay uses the microphone to send your voice to another device.</string>
  <key>NSAudioCaptureUsageDescription</key><string>LatRelay records system audio to send what this Mac plays (such as games) to another device.</string>
  <!-- 窗口被遮挡/最小化时禁止 App Nap：否则网络线程的定时器会被合并节流，延迟和心跳都受影响 -->
  <key>NSAppSleepDisabled</key><true/>
  <key>LSAppNapIsDisabled</key><true/>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "$APP"
echo "Built $APP (version $VERSION)"
