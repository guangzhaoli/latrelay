<div align="center">

# LatRelay

**面向电竞的超低延迟局域网音频中继。**

在局域网内把一台电脑的系统声音或麦克风实时送到另一台电脑，支持 macOS 和 Windows，任意方向。

[![Release](https://img.shields.io/github/v/release/guangzhaoli/latrelay)](https://github.com/guangzhaoli/latrelay/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows-lightgrey)

[English](README.md) | 简体中文

<img src="docs/receive-dark.png" width="49%" alt="接收页，深色模式"> <img src="docs/send-light.png" width="49%" alt="发送页，浅色模式">

</div>

## 功能

- **游戏声音送到另一台设备**：采集一台电脑正在播放的声音，在另一台电脑的耳机里听。
- **远程麦克风**：把麦克风发过去，输出到虚拟声卡，供 Discord、游戏语音、OBS 当作输入设备。
- **为延迟而设计**：不压缩的 16 位 PCM 走 UDP，在采集回调里直接发出；自适应抖动缓冲最低 1 ms 起步；用加窗 sinc 重采样补偿时钟漂移，不靠丢帧补帧。
- **麦克风处理**：RNNoise 降噪、回声消除（WebRTC AEC3）、自动增益（AGC2），共用一个 10 ms 处理块，默认关闭。
- **开箱即用**：自动发现、配对码、多个接收端同时收听、5.1/7.1 下混、断线自动重连、跟随系统默认输出设备。

## 安装

到 [**Releases**](https://github.com/guangzhaoli/latrelay/releases/latest) 下载最新版。

| 平台 | 安装包 | 说明 |
|---|---|---|
| macOS 14.2+ | `LatRelay-<版本>-macos-universal.zip` | 把 `LatRelay.app` 拖进「应用程序」。应用未经 Apple 公证：在 **系统设置 → 隐私与安全性** 里允许打开，或运行 `xattr -dr com.apple.quarantine /Applications/LatRelay.app`。 |
| Windows 10/11 x64 | `LatRelay-<版本>-windows-x64.zip` | 解压到任意位置，运行 `LatRelay.exe`。没有代码签名：SmartScreen 提示时选 **更多信息 → 仍要运行**。 |

## 快速上手

1. 在有声音的那台电脑上打开 **发送**，点 **开始发送**。
2. 在另一台电脑上打开 **接收**，选中发送端，点 **连接**。

LatRelay 使用 UDP 端口 `47800`。Windows 防火墙询问时，请允许 **专用网络**。

**当作麦克风用：** 在接收端装一个虚拟声卡（Windows 用 [VB-CABLE](https://vb-audio.com/Cable/)，macOS 用 [BlackHole](https://github.com/ExistentialAudio/BlackHole)），把它设为 LatRelay 的输出，再在其他软件里把它的输入端选作麦克风。macOS 第一次往 BlackHole 输出时会弹出麦克风授权，必须允许，否则没有声音。

## 延迟档位

| 档位 | 设备缓冲 | 抖动缓冲起点 | 适合 |
|---|---|---|---|
| 极限 | 16 帧 | 1 ms | 有线网络、电脑负载不高 |
| **低延迟**（默认） | 32 帧 | 2 ms | 大多数情况 |
| 均衡 | 64 帧 | 5 ms | 一般 Wi-Fi |
| 稳定 | 128 帧 | 15 ms | 信号差的 Wi-Fi、老电脑 |

除「自定义」外，抖动缓冲只在真的断音后才加大，网络稳定后再降回去。

## 性能

用 `latrelay echo` 实测：发一个脉冲，计时它走完整条链路再回来（数字回环，不含声学路径）。

| 链路 | 往返中位数 |
|---|---|
| macOS 本机，「低延迟」档 | **3.8 ms** |
| macOS 本机，「极限」档 | **3.1 ms** |
| Windows 本机（音频引擎周期 10 ms） | 23–30 ms |

数据来自一台 Mac 和一台 Windows 台式机。Windows 上可选的 **独占模式输出** 绕过系统混音，报告的输出延迟约 6 ms（共享模式的引擎周期是 10 ms）。Wi-Fi 下，隔空投送使用的 AWDL 会让数据包每 0.5 秒左右卡一次，所以 macOS 上 LatRelay 运行期间会把它关掉（启动时要一次管理员密码，退出后恢复，可在 **设置 → 网络** 里关闭这个功能）。

## 命令行

同一个程序带子命令运行时就是命令行工具（Windows 上用 `latrelay-cli.exe`）：

```bash
latrelay devices                               # 列出音源和输出设备
latrelay send                                  # 发送系统声音
latrelay send --mic --source "MacBook Pro Microphone"
latrelay recv                                  # 自动搜索并连接第一个发送端
latrelay recv 192.168.1.10 --output "CABLE Input"
latrelay reflect 192.168.1.10                  # 在 B 上：把声音反射回 A
latrelay echo 192.168.1.20                     # 在 A 上：测经过 B 的往返延迟
```

运行 `latrelay <子命令> --help` 查看全部参数。

## 从源码构建

需要 Rust 1.95 及以上。

```bash
cargo build --release                       # target/release/latrelay
bash scripts/bundle_macos.sh                # macOS：生成 dist/LatRelay.app（音频权限需要以 .app 运行）
UNIVERSAL=1 bash scripts/bundle_macos.sh    # macOS：Apple 芯片 + Intel（需 rustup target add x86_64-apple-darwin）
```

在 macOS 上用 [cargo-xwin](https://github.com/rust-cross/cargo-xwin) 交叉编译 Windows 版：

```bash
rustup target add x86_64-pc-windows-msvc
XWIN_ACCEPT_LICENSE=1 cargo xwin build --release --target x86_64-pc-windows-msvc
```

构建时设置 `LATRELAY_UPDATE_URL=github:<用户名>/<仓库名>` 可预置更新源。

## 已知限制

- 只面向局域网：音频不压缩（48 kHz 立体声约 1.6 Mbps），暂不支持 Opus。
- RNNoise 降噪只支持 48 kHz。
- 回声消除只能消掉本机 LatRelay 接收端播放的声音。
- 安装包没有签名；macOS 通用版只在 Apple 芯片上测试过。

##

- 致谢: [LINUXDO](https://linux.do)

## 许可证

[MIT](LICENSE)
