# Windows 发布验收

## 构建与签名

使用 Windows 11 x64、MSVC 与 Windows SDK。按仓库的 `rust-toolchain.toml`、`.node-version` 和 `packageManager` 安装工具链，并通过 `pnpm install --frozen-lockfile` 安装依赖。普通构建输出文件名带 `-unsigned`。已信任的签名证书位于当前用户证书存储时，可以用证书指纹签名。

```powershell
./scripts/build-windows-release.ps1 -CertificateThumbprint '<thumbprint>'
./scripts/verify-windows-release.ps1 -Archive target/windows-release/AnyChat-0.1.2-windows-x64.zip -Desktop -RequireSignature
```

在本地 Windows 主机运行发布脚本。构建脚本生成候选 ZIP 和 SHA-256 校验文件，验证脚本将 `verification.json` 写到候选 ZIP 所在目录。验签检查 Windows 信任链和 RFC 3161 时间戳。

验证脚本的 `-Performance` 参数使用合成中文数据，在临时工作区导入 1 万个会话和 10 万条可搜索记录。报告记录会话首屏及不同搜索词的首个请求耗时和 20 次采样的 p95。该采样包含回环 HTTP 和 JSON 解析。浏览器绘制、桌面冷启动和流式体验按下表另行记录。

## 渲染回归与迁移回退

在安装了 Microsoft Edge 的 Windows 主机运行以下命令。已有解压目录也可通过 Web 包的 `test:rendering:browser` 脚本直接检查。浏览器用本机模拟 Provider 和一次性工作区，WebView2 入口使用同一候选包里的桌面程序。

~~~powershell
pnpm check:web
pnpm --filter @anychat/web test:rendering
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
./scripts/verify-windows-release.ps1 -Archive '<候选 ZIP>' -Desktop -RenderingPerformance
~~~

- `-Rendering` 执行流式 Markdown、思考与正文双通道、断线快照续接、旧客户端正文投影、Mermaid、HTML 沙箱及故障回退。`-RenderingPerformance` 同时采样渲染性能。`-BrowserExecutable` 可指定 Chromium 系浏览器路径。
- `-RenderingTlsAddress` 指定本机测试网卡的 IPv4 地址。自动测试通过 OpenSSL 为该地址生成临时证书，并在同机的另一浏览器会话验证 LAN 配对、共同观察和撤销。双机测试使用第二台物理设备和受信任证书，按发布候选表操作。
- `-PreviousArchive` 接受助手迁移前的 Windows 候选包。脚本用旧程序创建包含嵌套文件夹、根级会话、回答及草稿的工作区，再验证升级后的助手归属和模型、旧 JSON 恢复，以及旧程序打开升级前的 SQLite 副本。
- 渲染性能记录 64 KiB Markdown 的 20 次暖态 SSE 到正文呈现 p95、200 KiB 代码、接近 512 KiB 的思考、百轮历史、主线程长任务和 HTML 可见耗时。Mermaid 分别记录 Worker 启动及 WASM 加载、布局请求往返和图表解码。暖态正文目标为 100 毫秒，重型作业的暖态目标为 2 秒内完成或回退。Worker 内存报告采样时的 V8 堆和 backing storage 最大值，对进程常驻内存和瞬时峰值需另行测量。

## 发布候选记录

在交互式 Windows 11 x64 机器用最终候选 ZIP 记录以下证据。记录构建提交、ZIP SHA-256、Windows 版本、Edge 或 Chrome 版本、CPU、内存、SSD 和环境结果。

| 场景 | 验收证据 |
| --- | --- |
| 桌面和服务 | 在装有 WebView2 的机器加 `-Desktop` 执行验证脚本。用空白系统先验证桌面缺少 WebView2 时的提示，再分别验证在线和离线安装。用无 WebView2 的另一环境执行服务验证 |
| 独占与双向切换 | 先在服务写入草稿、生成多轮对话并改选最后一轮回答，然后切换桌面检查历史、草稿及模型配置。桌面继续生成，再切回服务核对。服务运行期间从另一入口打开同库应提示占用 |
| 双机 HTTPS | 在主机 Launcher 绑定目标网卡并配置可信 TLS。第二台设备直接访问前端端口，完成配对并与主机观察同一任务。验证后端端口只允许回环，浏览器无法访问管理接口。执行撤销后核对旧页面的流和重连 |
| 真实 Provider | 断网前准备已下载的 Ollama 模型并关闭云特性。断网中完成多轮聊天、再生成、停止、搜索与备份。联网时用授权测试配置复验 OpenAI Chat Completions、Responses、Anthropic Messages 和 Gemini |
| 富内容与降级 | 服务浏览器和 WebView2 分别打开 Markdown、Mermaid 与 HTML。核对围栏闭合前只呈现源码、预览三种模式、窄窗上下分屏、键盘焦点、原文复制与隔离。观察模块 Worker 和 WASM 的真实路径、MIME、CSP 及预览请求。逐项测试无效图表、缺失资源、预览超时和 200 KiB 代码回退 |
| 崩溃、升级、回退 | 使用测试工作区，在已展示片段后终止进程并从另一入口重开。任务应为中断，保留已落盘的思考和旧版本已提交的正文片段。仅在内存中的新正文会随进程退出丢失。另用旧版本工作区副本升级，核对目录、回答、草稿、搜索和凭据状态。旧程序打开迁移副本应能重现升级前状态 |
| 性能 | 同时记录启动到监听、浏览器首次加载与授权、桌面冷启动到历史可交互的 p95。准备 1 万会话和 10 万可搜索记录，测会话首屏和首批搜索 p95。用本机模拟 Provider 记录首片段到页面及停止状态更新，记录 WAL 峰值 |
| 界面及无障碍 | 在 Windows 高 DPI、浏览器 200% 缩放及中文输入法下验证键盘焦点、发送、停止、管理会话、备份上传与下载 |
