# 开发与构建

[返回首页](../README.md) · [发布与验收](RELEASE.md)

## 构建前需要什么

普通使用者不需要安装 Rust；开发者从源码构建时需要准备以下环境：

- Windows 10 或 Windows 11
- Rustup 和项目指定的 Rust 工具链
- `x86_64-pc-windows-msvc` 目标
- Visual Studio 2022 或 Build Tools 中的“使用 C++ 的桌面开发”组件
- Windows 10/11 SDK

安装 Rustup 后，在项目目录执行 `cargo build --release` 时，Rustup 会根据 `rust-toolchain.toml` 选择项目需要的工具链。第一次构建还需要从 crates.io 下载依赖，因此需要网络；以后可以使用 `--offline`，但前提是依赖已经缓存。

如果遇到 `link.exe`、MSVC 或 Windows SDK 相关错误，通常是 C++ 编译工具链没有安装完整。可以从 Visual Studio Installer 安装“使用 C++ 的桌面开发”，然后重新打开终端再执行构建。

程序使用 Windows SDK 的 `rc.exe` 编译图标和版本信息。若 SDK 安装在非默认目录，请在构建前将环境变量 `RC` 设为 `rc.exe` 的完整路径。

LiteList 使用静态 CRT 链接，发布后的程序不要求使用者另外安装 Visual C++ 运行库。程序只支持 Windows，不能在 macOS 或 Linux 上直接运行。

## 从源码开发

项目使用 Rust 和 Windows 原生 API 实现，当前目标平台是 `x86_64-pc-windows-msvc`。

```powershell
git clone https://github.com/Baozixu99/LiteList.git
cd LiteList
cargo build --release
.\target\release\litelist.exe
```

以下命令可分别执行。

```powershell
# Debug 构建
cargo build

# Release 构建
cargo build --release

# 运行程序
cargo run --release

# 运行测试
cargo test

# 单独运行 CLI 和 MCP 端到端测试，临时启动独立桌面窗口
cargo test --test agent_workflow

# 检查格式
cargo fmt --check

# 运行 Clippy
cargo clippy --all-targets --all-features -- -D warnings
```

依赖缓存后可以离线构建和测试。

```powershell
cargo test --offline
cargo build --release --offline
```

构建产物位于 `target\debug` 或 `target\release`。仓库中的 `dist` 和 `target` 是本地构建目录，已加入 `.gitignore`，不会随源码提交。完整分发请同时复制 `litelist.exe`、`litelist-cli.exe` 和 `litelist-mcp.exe`，无需额外 DLL。启用便携模式时，在这三个程序旁放置同一个 `portable.flag`。

## 打包和验收

在源码仓库根目录使用 PowerShell 7 执行。下列命令生成未签名的 Windows x64 测试包及 SHA-256 文件，再用独立目录检查解压后的桌面程序、CLI、MCP、数据升级和重启。

```powershell
.\scripts\package.ps1
.\scripts\test-release.ps1 -Archive .\dist\LiteList-1.0.0-windows-x64.zip
```

[发布和验收指南](RELEASE.md) 包含 REST 验收、大清单性能复测、Windows 代码签名和时间戳验证。要求签名时请在打包和验收两步都指定 `-RequireSignature`。

## 代码结构

```text
src/
├─ main.rs       程序入口和错误显示
├─ bin/          CLI 命令入口、MCP stdio 服务
├─ client.rs     客户端请求与数据目录解析
├─ ipc.rs        Windows 本机命名管道与进程校验
├─ agent.rs      授权、查询、写入校验和保存回执
├─ agent/        便签、提醒和协作接口
├─ http.rs       本机 HTTP 监听、授权与事件流
├─ http/         HTTP 请求解析和 REST 路由
├─ events.rs     已保存变更与事件游标
├─ ui.rs         主窗口、托盘菜单、快捷键和事件循环
├─ render.rs     半透明待办面板的绘制与布局
├─ panels.rs     便签、标签、提醒和审核窗口
├─ workflow.rs   领取、进度、超时接管和审核状态转换
├─ model.rs      待办、便签、提醒和撤销模型
├─ reminders.rs  本地时间转换和提醒调度
├─ writer.rs     后台写入、合并修改和退出同步
└─ storage.rs    JSON 存储、备份、恢复和原子写入
```

窗口回调通常只收集 Windows 消息，数据模型在主事件循环中修改。收到系统会话结束消息时，程序会尝试同步保存。新增功能时优先把业务规则放在 `model.rs` 或 `reminders.rs`，把窗口消息和控件布局留在 `ui.rs`、`panels.rs`，并为可测试的规则补充单元测试。

## 修改后的检查清单

隔离验证可以使用以下命令。指定 `--data-dir` 时不注册全局热键、不提供开机启动设置。第二条命令只退出使用同一测试目录的实例。第三条命令运行内存中的撤销基准，不包含磁盘和绘制。

```powershell
.\target\release\litelist.exe --test-window --data-dir .\target\smoke-test
.\target\release\litelist.exe --quit --data-dir .\target\smoke-test
cargo test --release --locked local_model_undo_microbenchmark -- --ignored --nocapture
```

提交前运行以下检查。

```powershell
cargo fmt --check
cargo test --offline
cargo build --release --offline
```

如果修改了窗口行为，还应在 Windows 桌面上手动检查：主面板展开和收起、任务编辑复制、便签移动缩放删除、提醒开关以及提前提醒时间校验。
