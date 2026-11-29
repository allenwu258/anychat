# AnyChat

AnyChat 是一个本地优先的 AI 聊天工具，采用 Rust、React 和 SQLite。桌面模式由 Tauri 启动，服务模式通过 Launcher 开放浏览器访问。两种模式接续同一个本机工作区。

## 开发

DEV-01 已建立 Rust workspace、共享 React/Vite 前端、Tauri 桌面入口、Launcher 服务入口和共享 Runtime。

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
