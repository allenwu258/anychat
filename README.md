# AnyChat

AnyChat 是一个面向 Windows 的本地优先 AI 聊天工作区。你可以连接本机 Ollama 或远程模型，在对话里直接查看 Mermaid 图表和 HTML 预览。对话、草稿与设置保存在本机，退出桌面后，也可以用 Launcher 在浏览器里接着聊。

[从源码运行](#从源码运行) · [快速开始](#快速开始) · [Windows 使用指南](release/WINDOWS.md)

## 快速开始

### 打开 AnyChat

当前目标平台为 **Windows 11 x64**。已有 Windows 便携包时，完整解压后按需要选择入口。 [从源码运行](#从源码运行)

| 使用方式 | 怎么打开 |
| --- | --- |
| **桌面** | 双击 `anychat.exe`。桌面需要 Microsoft Edge WebView2 Evergreen Runtime。 |
| **浏览器** | 运行 `anychat-launcher.exe` 并选择服务模式，在控制台输入 `open`。使用 Edge 或 Chrome，在聊天期间保持 Launcher 运行。 |

WebView2 的安装、局域网访问和工作区升级见 [Windows 使用指南](release/WINDOWS.md)。

### 接入第一个模型

1. 安装并启动 Ollama，准备一个已经下载到本机的模型。 [Ollama Windows 下载](https://ollama.com/download/windows)
2. 在 AnyChat 打开「Provider 与模型」，选择「添加 Provider」和 **Ollama** 预设。默认 API 根地址为 `http://127.0.0.1:11434/api`，保存 Provider。
3. 点「刷新模型目录」，在「发现的模型」中点「添加」。可点「测试生成」确认模型能回答。
4. 返回工作区，选中「默认助手」或添加助手，在「会话」页新建会话，然后在顶部选择刚添加的模型并发送消息。可以先试试「帮我列一个周末骑行的准备清单」。

使用远程模型时，在同一页面选择对应协议，填写 API 根地址和凭据，启用远程连接并确认目标地址，再添加模型。

## 用一段对话看看

比如，你想和朋友约一次半日骑行。可以请模型给出四个停靠点，用 Mermaid 画出路线，再做一张 HTML 路线卡。回答一边生成一边显示。Mermaid 图表显示在正文里，HTML 则打开独立的查看器。点「打开 HTML」并切到「分屏」，就能一边读源码，一边看静态成品。

路线有点赶？可以重新生成最近一轮，保留原来的回答，再选一个成功版本作为后续对话的上下文。下次可用「搜索对话」找到这张路线卡，或用「导出 Markdown」带走整段对话。

## 连接你的模型

Provider 描述连接地址、协议和鉴权方式。只有添加到 AnyChat 的模型才会出现在对话的模型选择器。可以从服务目录添加，也可以直接填写上游模型 ID。

| 协议 | 常见用途 |
| --- | --- |
| **Ollama** | 连接本机或局域网内的 Ollama 服务。 |
| **OpenAI Chat Completions** | 连接 OpenAI 或实现该协议的兼容端点。 |
| **OpenAI Responses** | 连接提供 Responses API 的服务。 |
| **Anthropic Messages** | 连接提供 Messages API 的服务。 |
| **Gemini GenerateContent** | 连接提供 GenerateContent API 的服务。 |

本机或局域网模型使用回环或私有 IP 的 HTTP 地址，远程模型使用 HTTPS。可用模型和思考内容取决于上游服务。模型返回思考内容时，AnyChat 将其和正式回答分开显示。远程连接默认关闭。选用远程模型生成时，AnyChat 会将本轮输入、系统提示词和纳入上下文的历史问答发送给所选 Provider。 [连接与离线使用说明](release/WINDOWS.md#局域网和离线模型)

## 工作区与数据

- **整理和检索。** 每条会话归属一个助手，支持置顶和归档。搜索在本机运行，可从标题或消息命中定位到对应轮次和回答版本。
- **桌面和浏览器接续。** 默认工作区位于 `%LOCALAPPDATA%\AnyChat\workspace`。同一个工作区一次由一个应用进程打开，退出当前入口后再切换。服务默认只监听本机，开放局域网访问需要 TLS 和一次性配对，授权浏览器共享主机上的会话。 [局域网配置](release/WINDOWS.md#局域网和离线模型)
- **导出与恢复。** 单个会话可以导出为 Markdown，整个工作区可以备份为 JSON。工作区备份使用 JSON v3，保存助手、会话、草稿和模型配置，支持恢复 v1、v2 和 v3。API 凭据独立保管。恢复会覆盖当前工作区，应用会先展示预览。 [工作区与升级](release/WINDOWS.md#工作区与升级)
- **生成和重连。** 浏览器刷新后可以重新观察正在运行的任务。若应用进程被强制结束，重启后任务会标记为中断，并保留已经写入磁盘的内容。

## 从源码运行

在 Windows PowerShell 中进入仓库根目录。准备 Rust、MSVC C++ 构建工具和 Windows SDK。仓库使用 Rust `1.100.0`、Node.js `24.18.0`、pnpm `11.25.0`。桌面模式还需要 WebView2。 [Rust 工具链](rust-toolchain.toml) · [Tauri 的 Windows 环境要求](https://v2.tauri.app/start/prerequisites/#windows)

```powershell
pnpm install --frozen-lockfile
```

**启动桌面。**

```powershell
pnpm tauri:dev
```

**启动本机浏览器服务。** 启动后在 Launcher 控制台输入 `open` 打开页面，输入 `quit` 停止服务。修改 Web 源码后需要重新构建前端。

```powershell
pnpm build:web
cargo run --locked -p anychat-launcher -- --mode service --frontend-port auto --backend-port auto
```

**运行检查和测试。**

```powershell
pnpm check
cargo test --locked --workspace
pnpm --filter @anychat/web test:rendering
```

要在本机生成 Windows 便携 ZIP 和 SHA-256 文件，运行 `.\scripts\build-windows-release.ps1`。 [Windows 发布与验收](release/VERIFICATION.md)

## 实现概览

React 和 TypeScript 渲染桌面与浏览器共用的界面。Rust Runtime 运行本机 HTTP API，将对话、草稿及回答写入 SQLite，并通过 SSE 推送生成状态和回答增量。各 Provider 的协议适配器统一处理正文、思考和结束状态。 [Web 界面](web/src/) · [Runtime](crates/runtime/) · [模型与存储](crates/infra/)

遇到问题时，可以附上运行方式、AnyChat 版本和复现步骤。模型相关问题请补充协议、模型 ID 和脱敏后的错误信息。 [GitHub Issues](https://github.com/allenwu258/anychat/issues)
