# Windows x64 发布和验收

以下步骤面向维护者，在源码仓库根目录的 PowerShell 7 中运行。请使用仓库指定的 Rust 工具链、MSVC 和 Windows SDK。普通用户只需按 [README](../README.md) 解压运行。

## 本地测试包

```powershell
.\scripts\package.ps1 -Offline
$zip = '.\dist\LiteList-1.0.0-windows-x64.zip'
.\scripts\test-release.ps1 -Archive $zip
```

首次构建需要下载依赖时省略 `-Offline`。脚本检查格式和 Clippy，运行 Release 测试并打包。默认生成**未签名**的 ZIP 和 `.zip.sha256` 文件。SHA-256 可核对文件完整性，发布者身份需另行验证。

验收脚本会运行包内程序，请只使用可信来源的 ZIP。它先核对旁边的校验文件、三个程序的 x64 架构和产品版本，再检查 README、接口文档、示例和许可证。它在独立临时目录启动桌面测试窗口，用 CLI 和 MCP 访问一份模拟旧清单，并执行以下检查。

- 首次保存迁移到数据格式 5，`state.pre-v5.json` 与原件逐字节一致，便签和草稿保留。
- CLI 写入成功后，MCP 可以读到同一任务。两代握手都能发现 27 个工具，只读模式只提供 9 个查询工具。桌面只读授权会拒绝写入。
- 退出、重启并重试相同请求后只保留一条任务和一条回执。

解压 ZIP 后可用 PowerShell 7.4 或更高版本执行 REST 验收。将 `$binFolder` 设为解压后包含 `LiteList.exe` 的目录。

```powershell
.\scripts\test-rest.ps1 -BinFolder $binFolder
```

当 `dist` 中同时有两个可信的 ZIP 和对应的校验文件时，可直接用实包测试升级。脚本在临时目录用旧版创建任务，再用新版读取，检查重复请求、过期的 `revision`、SSE 历史回放和后续变更。

```powershell
.\scripts\test-upgrade.ps1 -FromVersion 0.7.0 -ToVersion 1.0.0
```

## 大清单性能复测

```powershell
cargo test --release --locked --target x86_64-pc-windows-msvc --bin litelist -- microbenchmark draw_long_list_on_hidden_layered_window --test-threads=1 --include-ignored --nocapture
```

- `task_view_microbenchmark` 在 10 万条任务中比较重新收集任务、重建索引和连续复用索引的时间。前两项各计一次，最后一项计 1000 次，各取 11 轮中位数。
- `draw_long_list_on_hidden_layered_window` 在隐藏窗口绘制四帧，包含原生文字测量、排版和呈现。
- `event_delta_microbenchmark` 测量从 10 万条任务中找出一条变更所需的时间，不含文件读写。
- `save_snapshot_microbenchmark` 在临时目录用 1 万条任务测试文件保存。每次切换一条任务的状态，分别在关闭和启用事件记录时执行 7 次。结果包含文件读取、校验、序列化、同步和替换，不含桌面线程复制数据的耗时。

比较结果时请在同一台机器、同一磁盘上使用相同的构建配置。存储设备和其他进程的负载都会影响绝对耗时。

## 签名包

先将带私钥的有效代码签名证书配置在 Windows 的个人证书存储中。使用签发机构提供的 RFC 3161 时间戳服务。`-SignThumbprint` 接受不含空格的 40 位十六进制证书指纹，默认从 `CurrentUser\My` 选择证书。证书在计算机存储中时加 `-CertificateStore LocalMachine`。

```powershell
Get-ChildItem -Path Cert:\CurrentUser\My -CodeSigningCert |
    Select-Object Subject, Thumbprint, HasPrivateKey, NotAfter
$thumbprint = Read-Host '输入发布证书指纹'
$timestamp = Read-Host '输入时间戳服务完整 URL'
.\scripts\package.ps1 -RequireSignature -SignThumbprint $thumbprint -TimestampUrl $timestamp
.\scripts\test-release.ps1 -Archive .\dist\LiteList-1.0.0-windows-x64.zip -RequireSignature -SignThumbprint $thumbprint
```

脚本调用 Windows SDK 的 `signtool.exe`，只对临时打包目录中的三个 EXE 签名，文件和时间戳摘要都采用 SHA-256。签名需要连接时间戳服务，`-Offline` 仅影响 Cargo。签名、时间戳或 Windows 信任验证失败时会中止打包。同名旧包可能仍在 `dist` 中，请确认本次构建和验收均成功后再分发。

发布时一并提供 ZIP 和匹配的 SHA-256 文件，注明签名状态、数据版本和回退方式。先导出备份，再退出旧版并升级。回退需在独立目录恢复升级前的数据。
