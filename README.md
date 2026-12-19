# AirPodsGuard — Windows AirPods 麦克风自动关闭与音频低延迟助手

一款专为 Windows 10 / 11 打造的原生轻量级桌面软件（Rust + Win32 Core Audio / WASAPI / Bluetooth API + Edge WebView2，**单文件绿色运行，无需安装额外运行库**）。

解决 AirPods（支持 AirPods 1/2/3/4、AirPods Pro、AirPods Max 等蓝牙耳机）在 Windows 上常见的两大痛点：
1. **打开麦克风后自动调音 / 掉音质**：Windows 在应用请求蓝牙麦克风时，会强制将耳机从高音质 **A2DP 立体声** 切换为低音质单声道 **HFP 免提通话模式**，并可能触发系统「检测到通信活动时自动降低其他音量 80%」。
2. **蓝牙音频唤醒延迟 / 吞字卡顿**：AirPods 在 Windows 端空闲短暂时间后容易进入省电休眠，导致新播放声音延迟或前几个字被吃掉。

---

## 核心功能

- **自动关闭 AirPods 麦克风（无需管理员权限即时生效）**
  - 通过 Windows Core Audio `IMMDeviceEnumerator` + `IPolicyConfig::SetEndpointVisibility` 精准识别并禁用 AirPods 录音（Capture）端点与 Hands-Free 免提播放端点（兼容 Windows 11 统一命名，例如 `耳机 (AirPods Max)` 的麦克风端点）。
  - 注册 `IMMNotificationClient` 实时事件监听：无论耳机重新连接、唤醒，还是被系统重新启用麦克风，都会在毫秒级内自动重新关闭。
  - 自动将系统默认麦克风切换至电脑内置麦克风或外接 USB 麦克风，并支持一键「恢复麦克风」。
- **音频低延迟引擎（WASAPI `IAudioClient3` + 静音保活流）**
  - 在 AirPods 立体声输出端点（或当前默认播放设备）上通过 `IAudioClient3::InitializeSharedAudioStream` 请求驱动支持的最小共享模式引擎周期。
  - 同时以事件驱动（`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`）持续输出 `AUDCLNT_BUFFERFLAGS_SILENT` 静音帧保持蓝牙 A2DP 通道活跃：消除唤醒延迟与吞字，几乎零 CPU 占用，且**不会**像播放器方案那样抢占 Windows 媒体键或锁屏媒体控件。
  - 耳机断开时优雅释放，重连后自动重新挂载。
- **防 Windows 通话自动降音**
  - 自动将 `HKCU\Software\Microsoft\Multimedia\Audio\UserDuckingPreference` 设为 `3`（不执行任何操作），彻底杜绝语音/游戏开麦时系统自动调低背景音。
- **蓝牙底层 HFP 免提协议控制 & BLE 电量检测**
  - 通过 `BluetoothFindFirstDevice` / `BluetoothSetServiceState` 支持查看并按需彻底关闭/恢复蓝牙设备的 `HandsfreeServiceClass_UUID` (`0000111E`) 免提电话服务（需管理员权限，界面提供一键提权重启）。
  - 内置 Apple Continuity (`0x004C`) BLE 广播被动扫描，支持在耳机广播电量时显示实时电量。
- **实时麦克风占用监控 & 系统托盘常驻**
  - 实时列出当前正在使用系统麦克风的应用程序进程（通过 `IAudioSessionManager2`）。
  - 支持最小化到系统托盘、开机自启、自定义其他蓝牙耳机匹配关键字（如 `Beats`、`FreeClip`、`WH-1000XM` 等）。

---

## 参考的 GitHub 开源项目

- **[SpriteOvO/AirPodsDesktop](https://github.com/SpriteOvO/AirPodsDesktop)** — 音频低延迟静音保活架构、Apple Continuity BLE 广播解析与深色侧栏设置界面风格参考。
- **[Avazbek22/StereoKeeper](https://github.com/Avazbek22/StereoKeeper)** — Windows 蓝牙 HFP 掉音质防护思路与实时麦克风占用程序追踪。
- **[spddl/LowAudioLatency](https://github.com/spddl/LowAudioLatency) & [miniant-git/REAL](https://github.com/miniant-git/REAL)** — 基于 WASAPI `IAudioClient3::InitializeSharedAudioStream` 降低 Windows 共享模式音频引擎周期的实现思路。
- **[tartakynov/audioswitch](https://github.com/tartakynov/audioswitch)** — Windows `IPolicyConfig` COM 接口 `SetDefaultEndpoint` / `SetEndpointVisibility` 逆向定义。
- **[t4t5/podpower](https://github.com/t4t5/podpower)** — Rust 下 Apple 0x004C BLE 邻近配对电量包解析参考。

---

## 构建与运行

```powershell
# 编译发布版单文件 exe
cargo build --release

# 发布文件位于：
# target\release\AirPodsGuard.exe

# 命令行只读诊断探测（不修改系统设置）：
.\target\release\AirPodsGuard.exe --probe

# 启动时直接隐藏到托盘：
.\target\release\AirPodsGuard.exe --minimized
```

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
