# 燕云 Logs（纯原生 Rust 版）

以常规发布线 **0.5.12** 为功能基线的《燕云十六声》本地战斗采集器、悬浮窗与上传器纯原生 Rust 重构版。

彻底移除 Electron / Chromium、Node.js、Python 与 Wireshark/tshark 运行时依赖，采用原生 Win32 + Direct2D 1.0 + DirectWrite + WIC + WinHTTP + 动态 `wpcap.dll`（Npcap），大幅降低内存、进程数与磁盘占用。

## 核心特性（常规线）

- **单二进制低占用**：单可执行文件约 **4.1 MiB**，打包便携 ZIP 约 **7.1 MiB**（对比 0.5.12 的 `290 MiB` 缩小约 40×），三悬浮窗常驻单进程。
- **三块 Direct2D 透明悬浮窗**：
  - **主统计悬浮窗**：伤害 / rDPS 页（支持底栏/右键切换可选 **Given** 与 **Taken** 列）与真气页，全局快捷键 `Ctrl+Shift+F8` 锁定穿透、`Ctrl+Shift+F9` 显隐、`Ctrl+Shift+F10` 退出。
  - **Buff 监控悬浮窗**：圆形倒计时环 + 扇形扫盘，保留自身增益与 **Boss Debuff** 监控（含四时无常冷却估算、层数/BOSS 角标），锁定后背景全透明鼠标穿透。
  - **Boss 血条悬浮窗**：实时血量/真气/气竭倒计时、愁铃客双分身拆条、0.1% 精度自定义压机制血线标记。
- **完整采集、归因与上传链路**：
  - 被动本地 Npcap 抓包、单连接 RC4 / KCP / Zstd 解码与迟入对齐。
  - 双版本 rDPS 简化估算（legacy + v49 `rdps-20261225`，穿透基准外功 `63.78` / 属性 `30.0`）。
  - 恒定内存流式本地预解析（`.parsed.yylogs`）、WinHTTP 分片断点续传上传器、Ed25519 签名增量自更新。
- **常规线边界**：保留 Boss Debuff 监控，**不包含**任何副本机制播报（语音、字幕或相关配置）。

## 云端编译（GitHub Actions）

本仓库通过 [`.github/workflows/build-windows.yml`](.github/workflows/build-windows.yml) 在 GitHub 云端 `windows-latest`（`x86_64-pc-windows-msvc`）自动完成：

1. 全工作区单元测试（`cargo test --workspace --locked`）
2. 常规线隔离审计（确认零副本机制播报引用）
3. `--release` 编译与便携包组装（含 `build-manifest.json` 逐文件 SHA-256）
4. 便携包自检（`--verify-configs` 与无头 Direct2D `--verify-ui` 截图）
5. 上传可直接下载的便携 ZIP、`.sha256` 及 UI 预览图到 Actions Artifacts（推送 `v*` 标签时自动创建 GitHub Release）

触发方式：
- 推送到 `main` 分支，或在 GitHub 网页 **Actions → Build Windows Release → Run workflow** 手动触发。
- 推送版本标签（如 `git tag v0.6.0 && git push origin v0.6.0`）自动发布 Release。

## 本地开发构建（可选）

需要 Windows + Rust Stable（MSVC 或 GNU）：

```powershell
# 运行全部单元测试
$env:YYSLS_RESOURCES_ROOT = "$PWD\resources"
cargo test --workspace --locked

# 发布编译
cargo build --release --locked -p yysls-app
```

## 目录结构

| 路径 | 说明 |
| --- | --- |
| `crates/yysls-config` | JSON 配置、Ed25519 公钥、9 套字段字典与穿透基准校验 |
| `crates/yysls-memory` | PE64 只读解析、Lua 5.3 读取、自动适配与本地进程/网卡诊断 |
| `crates/yysls-capture` | RC4 / OrderedCipher / KCP / Zstd 流还原与动态 `wpcap.dll` 被动抓包 |
| `crates/yysls-proto` | Protobuf2 与 MessagePack 协议解码、Buff/属性/身份/战斗状态流 |
| `crates/yysls-domain` | 抗性曲线、流派识别、双版本 rDPS 归因、Buff 监控与 Boss 血条模型 |
| `crates/yysls-storage` | 兼容台账落盘、`.yylogs` 打包、流式本地预解析、WinHTTP 上传与增量更新 |
| `crates/yysls-overlay` | Direct2D 1.0 + DirectWrite 透明悬浮窗、托盘、全局热键与原生设置窗 |
| `crates/yysls-app` | 单二进制入口（采集器 `燕云 Logs.exe`、上传器 `yylogs上传器.exe` 及离线自检） |
| `resources/` | 0.5.12 常规线公开运行时配置、字段字典与协议描述符 |

## 说明

- rDPS 为项目约定的简化估算，未知个人增益与未支持条件不冒充完整归因。
- 仅在被动本地诊断与用户授权范围内运行，不修改系统代理或网络配置。
