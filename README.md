# AnyChat

AnyChat 是一个本地优先的 AI 聊天工具，采用 Rust、React 和 SQLite。桌面模式由 Tauri 启动，服务模式通过 Launcher 开放浏览器访问。两种模式接续同一个本机工作区。

## 开发

Launcher 持有服务模式 Runtime，Tauri App 持有桌面 Runtime。两种模式使用同一工作区路径、操作系统独占锁、SQLite 数据库和 HTTP 启动授权。桌面或服务入口打开后可创建会话、发送消息并恢复已经提交的对话记录。

```powershell
pnpm install
pnpm check
pnpm build
```

Rust workspace 可单独检查，前端构建产物位于 `web/dist`，桌面入口和服务入口使用同一次 Vite 构建。

```powershell
pnpm tauri:dev
cargo run -p anychat-launcher
```

Launcher 提供交互菜单，也可直接启动服务。服务默认只监听本机回环。指定局域网接口或全部 IPv4 接口时必须配置证书与私钥，服务页提供限时配对入口。

工作区数据库位于 `%LOCALAPPDATA%\AnyChat\workspace\anychat.sqlite3`。启动时执行 `crates/infra/migrations` 中的 SQLx 迁移，并验证 SQLite STRICT、JSON、FTS5 trigram 和外键能力。

```powershell
cargo run -p anychat-launcher -- --mode service
cargo run -p anychat-launcher -- --mode service --frontend-port auto --backend-port auto
cargo run -p anychat-launcher -- --help
```

## Windows 发布候选

```powershell
pnpm install --frozen-lockfile
./scripts/build-windows-release.ps1
./scripts/verify-windows-release.ps1 -Archive target/windows-release/AnyChat-0.1.0-windows-x64-unsigned.zip -Desktop
```

发布脚本将同一次 Web 构建编入 `anychat.exe` 和 `anychat-launcher.exe`，生成 ZIP 和 SHA-256 文件。桌面检查需在有 WebView2 的交互式 Windows 会话执行。省略 `-Desktop` 可运行服务验证。 [Windows 使用说明](release/WINDOWS.md) · [发布验证](release/VERIFICATION.md)
