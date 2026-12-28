# 燕云 Logs · Rust 常规版

Windows x64 便携版。战斗记录和报告格式以常规版 0.5.12 为基线，直连分片处理沿用 0.5.16 已验证的边界。当前分支供修复验证，未发布正式更新。

## 使用

解压到新目录，保留同级的 `resources`。两个程序共用同一份原生代码，采集器不自动上传。采集依赖系统中的 Npcap。程序运行不依赖 Electron、Node.js、Python 或 tshark。

- **燕云 Logs.exe** 在单网卡、单连接上进行被动本地诊断。主窗显示伤害、DPS、rDPS 估算，可切换 Given、Taken 和真气页。Buff 窗保留自身增益和 Boss Debuff，Boss 血条支持愁铃客拆条、气竭与血线标记。常规版不含副本机制播报、语音、字幕和相应配置。
- **yylogs上传器.exe** 默认汇总设置中保留的记录目录。手动更换来源只读取所选目录。按 Ctrl 或 Shift 可多选会话，每个会话独立生成一个包。未展开的会话包含全部场次，展开并清空选择后必须重新选场。已有原始包可选场，已预解析包可直接上传。上传由用户手动发起。需要续传时，请用同一账号选择相同的包、场次和预解析方式。上传器按原始任务的时间重新准备数据，复核内容后只发送缺少的分块。已确认取消的任务会清除续传标记。
- **历史记录** 从托盘选择已保存战斗，选回实时采集即可恢复最新画面。中断后缺少战斗结束时间的旧记录可能以“约”标记接收时长。仅结算记录只提供已保存的计数和结算时长。
- **已有快捷键** `Ctrl+Shift+F8` 锁定或解锁主窗，`Ctrl+Shift+F9` 显示或隐藏主窗，`Ctrl+Shift+F10` 退出。

rDPS 使用与记录版本匹配的规则进行简化估算。外功穿透基准为 63.78，属性穿透为 30。缺少命中条件或流派证据时保留未知状态。没有可验证的逐来源真气数据时，个人真气输出留空。

## 云端编译

在 GitHub Actions 选择 [Build Windows Release](.github/workflows/build-windows.yml)，点击 **Run workflow** 并指定分支。工作流在 Windows x64 MSVC 环境中使用锁定依赖运行工作区测试、常规线审计、发布构建、配置与图标检查、离屏渲染和增量清单试生成。

成功后，从该次运行的 **Artifacts** 下载 `YyslsLogs-rust-win-x64`。解开外层下载文件后，按同目录的 `.sha256` 核对便携 ZIP。另一个产物 `ui-previews` 包含界面预览。手动运行分支工作流不会创建正式发布。正式发布由版本标签触发。

## 离线复核

从解压目录运行。以下命令只读取配置或保存记录，输出目录请使用新路径。将示例中的输入目录和场次路径换成实际值。

```powershell
& '.\燕云 Logs.exe' --verify-configs
& '.\燕云 Logs.exe' --verify-ui --out '.\preview'
& '.\燕云 Logs.exe' --verify-capture '.\saved\capture' --out '.\review' --render-preview
& '.\燕云 Logs.exe' --verify-selection '.\review\verify-raw.yylogs' --battle '战斗索引中的路径' --out '.\selection'
```

可选参数 `--render-preview` 在本地离屏绘制一张 `verify-overlay.png`，图中使用角色序号。JSON 结果和报告包仍保留记录本身的名称，请勿公开个人记录。

已有选好的原始包时，可执行 `--verify-preparse <raw.yylogs> --out <新目录>`。校验输入和报告的成员摘要与战斗列表，生成 `replay.parsed.yylogs`，不会再复制一份原始包。

可在 `--verify-capture` 或 `--verify-preparse` 后追加 `--verify-retry`。此模式重新加载配置并再次预解析，比较两份报告的包头及压缩数据。只在本机生成报告，不发起上传。

`--verify-kcp-rows` 从标准输入读取单一已保存的直连 UDP 会话，输出分片数量、连续性和字节摘要。此入口不连接网卡，不解析应用内容。缺片、冲突或校验不一致时无法通过完整性检查。请勿将会话文件或账号信息上传到 GitHub。

本地开发可在 Windows 上安装 Rust stable，在仓库根目录运行以下命令。

```powershell
$env:YYSLS_RESOURCES_ROOT = "$PWD\resources"
cargo test --workspace --locked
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
