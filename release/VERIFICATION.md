# Windows 发布验收

## 构建与签名

使用 Windows 11 x64、MSVC 与 Windows SDK。按仓库的 `rust-toolchain.toml`、`.node-version` 和 `packageManager` 安装工具链，并通过 `pnpm install --frozen-lockfile` 安装依赖。普通构建输出文件名带 `-unsigned`。已信任的签名证书位于当前用户证书存储时，可以用证书指纹签名。

```powershell
./scripts/build-windows-release.ps1 -CertificateThumbprint '<thumbprint>'
./scripts/verify-windows-release.ps1 -Archive target/windows-release/AnyChat-0.1.0-windows-x64.zip -Desktop -RequireSignature
```

GitHub Actions 的 **Windows release candidate** 工作流在 Windows x64 检查源代码、构建并验证候选 ZIP。手动运行时开启 `sign`，在 `windows-signing` 环境提供 `ANYCHAT_WINDOWS_SIGNING_PFX_BASE64` 和 `ANYCHAT_WINDOWS_SIGNING_PASSWORD` 两个 secret 及 `ANYCHAT_WINDOWS_SIGNING_THUMBPRINT` 变量。Windows 信任签发链、签名证书与 RFC 3161 时间戳后，验签步骤才会通过。工作流输出下载制品和 `verification.json`。

验证脚本的 `-Performance` 参数使用合成中文数据，在临时工作区导入 1 万个会话和 10 万条可搜索记录。报告记录会话首屏及不同搜索词的首个请求耗时和 20 次采样的 p95。该采样包含回环 HTTP 和 JSON 解析。浏览器绘制、桌面冷启动和流式体验按下表另行记录。

## 发布候选记录

在交互式 Windows 11 x64 机器用最终候选 ZIP 记录以下证据。记录构建提交、ZIP SHA-256、Windows 版本、Edge 或 Chrome 版本、CPU、内存、SSD 和环境结果。

| 场景 | 验收证据 |
| --- | --- |
| 桌面和服务 | 在装有 WebView2 的机器加 `-Desktop` 执行验证脚本。用空白系统先验证桌面缺少 WebView2 时的提示，再分别验证在线和离线安装。用无 WebView2 的另一环境执行服务验证 |
| 独占与双向切换 | 先在服务写入草稿、生成多轮对话并改选最后一轮回答，然后切换桌面检查历史、草稿及模型配置。桌面继续生成，再切回服务核对。服务运行期间从另一入口打开同库应提示占用 |
| 双机 HTTPS | 在主机 Launcher 绑定目标网卡并配置可信 TLS。第二台设备直接访问前端端口，完成配对并与主机观察同一任务。验证后端端口只允许回环，浏览器无法访问管理接口。执行撤销后核对旧页面的流和重连 |
| 真实 Provider | 断网前准备已下载的 Ollama 模型并关闭云特性。断网中完成多轮聊天、再生成、停止、搜索与备份。联网时用授权测试配置复验 OpenAI Chat Completions、Responses、Anthropic Messages 和 Gemini |
| 崩溃、升级、回退 | 使用测试工作区，在已展示片段后终止进程并从另一入口重开。任务应为中断并保留正文。另用旧版本工作区副本升级，核对目录、回答、草稿、搜索和凭据状态。旧程序打开迁移副本应能重现升级前状态 |
| 性能 | 同时记录启动到监听、浏览器首次加载与授权、桌面冷启动到历史可交互的 p95。准备 1 万会话和 10 万可搜索记录，测会话首屏和首批搜索 p95。用本机模拟 Provider 记录首片段到页面及停止状态更新，记录 WAL 峰值 |
| 界面及无障碍 | 在 Windows 高 DPI、浏览器 200% 缩放及中文输入法下验证键盘焦点、发送、停止、管理会话、备份上传与下载 |
