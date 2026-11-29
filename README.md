# AnyChat

AnyChat 是一个本地优先的 AI 聊天工具，采用 Rust、React 和 SQLite。桌面模式由 Tauri 启动，服务模式通过 Launcher 开放浏览器访问。两种模式接续同一个本机工作区。

## 开发

DEV-01 工程骨架、DEV-02 桌面/服务启动和 DEV-03 文件型工作区已接入。DEV-04 已打通模拟聊天、任务持久化、停止控制与实时观察基础链路。模拟助手用于验证本地任务流程，真实 Provider 按 DEV-05 接入。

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

发布 Launcher 时先构建共享前端资源，再将资源编入独立服务可执行文件。

```powershell
pnpm launcher:build
```
