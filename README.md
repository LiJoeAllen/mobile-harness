# MobileHarness 📱 — 移动端智能体 Harness（全 Rust 技术栈）

一个完全用 Rust 实现的移动端智能体 Harness（Agent Harness）APK——设备能力、LLM 工具循环与沙箱执行的整体底座：

- **UI**: egui（eframe，`android-native-activity` glue）
- **智能体内核**: 纯 Rust —— OpenAI 兼容 API 的 SSE 流式客户端 + 工具循环（ReAct）
- **设备能力**: JNI 直调 Android API（剪贴板/Toast/震动/传感器元数据/网络/电池/应用列表/打开 URL/分享），以及敏感能力（通讯录/短信/通话记录，运行时权限申请）
- **沙箱执行**:
  - 远程: [microsandbox](https://github.com/superradcompany/microsandbox) microVM（跑在你的 PC/服务器上，Windows WHP / Linux KVM / macOS Apple Silicon）
  - 本地: Android Virtualization Framework（AVF，底层 crosvm/pKVM）+ Microdroid VM 内静态 Rust payload（Pixel 6+ / Android 15+ / pKVM 设备）
- **构建**: `cargo-apk`（主 APK 管线）+ `cargo-ndk`（AVF payload / jniLibs 双管线）

## 目录结构

```
crates/
├── app/               # egui UI + android_main 入口（package mobile-harness，lib harness）
├── desktop/           # 桌面调试入口 bin（cargo run -p harness-desktop）
├── agent-core/        # LLM 客户端 / 工具注册表与循环 / redb 持久化
├── tools-device/      # JNI 原生能力工具 + AVF 宿主集成（vm_exec/vm_status）
├── msb-client/        # 远程网关客户端 + sandbox_run 工具
├── msb-gateway/       # 【宿主侧】axum 封装 microsandbox SDK（examples/mock_llm 为联调 mock）
└── avf-payload/       # 【VM 内】静态执行器（vsock/TCP JSON-RPC）
scripts/
├── build-apk.ps1      # cargo-apk 构建/运行
└── build-ndk.ps1      # cargo-ndk 构建 payload + jniLibs
```

> 注意：`crates/app` 包内不放 `[[bin]]`（cargo-apk 不兼容 bin+cdylib 同包），
> 桌面入口在独立的 `crates/desktop`。

## 环境要求

| 依赖 | 版本/说明 |
|---|---|
| Rust | nightly（`rust-toolchain.toml` 已固定），target `aarch64-linux-android`、`x86_64-linux-android` |
| Android SDK | platform-tools、build-tools ≥35、platforms android-35/36 |
| Android NDK | r28+（`NDK_HOME`） |
| cargo-apk | `cargo install cargo-apk` |
| cargo-ndk | `cargo install cargo-ndk` |
| JDK | 17（Android Studio JBR 即可） |

路径在 `.cargo/config.toml` 与 `scripts/*.ps1` 中配置（`ANDROID_HOME` / `NDK_HOME` / `JAVA_HOME`）。

## 快速开始

### 1. 桌面调试 UI（Windows）

```bash
cargo run -p harness-desktop
```

设备工具为 stub（报错提示），UI/LLM/会话逻辑与 Android 完全一致。

### 2. 构建 APK（cargo-apk）

```powershell
powershell -File scripts\build-apk.ps1            # debug
powershell -File scripts\build-apk.ps1 -Release   # release
powershell -File scripts\build-apk.ps1 -Run       # 构建并部署到已连接设备
```

或直接：`cargo apk run -p mobile-harness`

### 3. 远程沙箱网关（宿主机）

```powershell
# Windows 需先启用 Windows Hypervisor Platform（WHP）
cargo run -p harness-msb-gateway -- --port 8765 --token my-secret
```

App「设置」里网关 URL 填：
- **模拟器（推荐走 adb reverse，避开 cleartext 限制）**：
  ```bash
  adb reverse tcp:8765 tcp:8765
  ```
  然后 App 里填 `http://127.0.0.1:8765`
- 真机: 宿主机局域网 IP，如 `http://192.168.1.5:8765`（Android 默认禁明文 HTTP，
  局域网明文可能被系统拦截；如遇拦截需给网关加 TLS——预留项）

首次执行会拉取 OCI 镜像（如 `python`），之后走本地缓存。

### 3.1 端到端联调（无需真实 LLM Key）

```bash
cargo run -p harness-msb-gateway --example mock_llm -- --port 9999
adb reverse tcp:9999 tcp:9999
```

App 设置里 Base URL 填 `http://127.0.0.1:9999/v1`，Key 随意、Model 填 `mock-model`。
mock 会脚本化地发起一次 `fs_write` 工具调用并给出最终回答，用于验证
UI→LLM(SSE)→工具循环→存储 全链路。

### 4. cargo-ndk 管线（AVF payload / jniLibs）

```powershell
powershell -File scripts\build-ndk.ps1 -Release
```

产物：
- `crates/app/avf-payload/arm64-v8a/libavf_payload.so` — Microdroid 静态执行器
- `jniLibs/arm64-v8a/libmain.so` — 供 Gradle 壳工程集成（上架/App Bundle 场景）

### 5. 测试

```bash
cargo test -p harness-core    # 工具循环 / SSE / 存储单元测试
```

## App 配置

首次启动进「⚙ 设置」：

| 项 | 说明 |
|---|---|
| LLM Base URL | 任意 OpenAI 兼容端点（`https://api.openai.com/v1`、本地 `http://10.0.2.2:11434/v1` 等） |
| API Key | Bearer token |
| Model | 模型名 |
| 网关 URL/Token | microsandbox 网关（留空则 sandbox_run 工具不可用） |

## 已验证（模拟器 API 34 x86_64 + Windows 11 WHP 宿主）

- ✅ cargo-apk 构建/签名/安装/启动，egui UI + 内嵌中文字体渲染
- ✅ 沉浸式全屏（JNI setSystemUiVisibility）、软键盘弹出/输入（show_soft_input）
- ✅ 设置持久化（redb），重启保留；工具集按网关配置动态重建
- ✅ mock LLM 全链路：SSE 流式 → fs_write 工具调用 → 结果回传 → 最终回答渲染
- ✅ 工具真实落盘：`/data/data/dev.mobileharness.app/files/notes.txt` 内容正确
- ✅ microsandbox 网关：create → exec（`uname -m` → x86_64，真实 microVM）→ stop
- ✅ cargo-ndk 构建 AVF payload：aarch64 静态 ELF（for Android 35）

## 已知限制

- 模拟器/无 pKVM 设备上 `vm_exec` 会明确报错并提示改用 `sandbox_run`（自动降级语义）
- 软键盘的 IME 回车键不会触发发送（部分 IME 不产生 Key::Enter），请用「发送」按钮
- 侧栏 emoji 图标（💬/⚙/🔧）需系统 emoji 字体，模拟器上显示为方框，不影响功能
- 局域网明文 HTTP 网关可能被 Android cleartext 策略拦截（模拟器 adb reverse 不受影响）

## AVF 本地沙箱（M5，实验性）

要求：**Android 15+ 且 pKVM 设备**（Pixel 6+ 系列，Tensor 芯片）。App 启动时探测
`android.software.virtualization_framework`；不支持时 `sandbox_run` 自动降级远程网关。

架构：
```
┌─ App (egui/Rust) ──────────────┐   ┌─ Microdroid VM (crosvm/pKVM) ─┐
│ agent-core → tools-device::avf │──▶│ avf-payload (静态 Rust ELF)   │
│  JNI: VirtualizationManager    │   │  vsock/TCP JSON-RPC: exec/fs  │
└────────────────────────────────┘   └───────────────────────────────┘
```

> ⚠ 实验性：AVF 的 vsock 宿主侧公共 API 可能不完整；实现上会探测多种连接方式
> （vsock → TCP 回退）。模拟器/无 pKVM 设备一律走降级路径。

## 权限说明（侧载适用）

`READ_CONTACTS` / `READ_SMS` / `READ_CALL_LOG` 为危险权限，由智能体按需通过
`permissions_request` 工具触发系统弹窗。上架 Google Play 需符合短信/通话记录
权限政策（一般用户侧载不受影响）。

## 技术栈一览

egui/eframe · android-activity · tokio · reqwest(rustls) · redb · jni · axum ·
microsandbox SDK · vsock · serde
