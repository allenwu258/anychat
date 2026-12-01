# AnyChat · Windows 11 x64

将 ZIP 完整解压到普通本地目录。双击 `anychat.exe` 打开桌面工作区，也可双击同目录的 `anychat-launcher.exe` 选择桌面或服务。使用服务时保留 Launcher 控制台，输入 `open` 打开本机管理页面。输入 `quit` 停止服务。退出当前入口后，再用另一入口打开同一个工作区。

## 准备 WebView2

桌面需要 Microsoft Edge WebView2 Evergreen Runtime。联网时，从微软下载并运行 Evergreen Bootstrapper。离线时，提前下载 Evergreen Standalone Installer 的 **x64** 版，将安装程序拷贝到目标机安装。安装后重新打开 AnyChat。服务模式使用 Edge 或 Chrome，并可独立运行于未安装 WebView2 Runtime 的主机。 [微软 WebView2 下载](https://developer.microsoft.com/microsoft-edge/webview2/#download-section)

## 助手与会话

从侧栏的「助手」选择或添加助手，然后在「会话」页新建会话。助手的系统提示词会在创建时复制到新会话。顶栏选择的模型用于该助手下所有会话的后续生成，历史回答各自显示生成时所用的模型。

旧版根级会话在升级时归入「默认助手」。原有文件夹各自升级为助手，保留其旧目录路径。助手模型从最近会话最新一轮的生成记录确定。备份导出采用 JSON v3，仍可恢复 v1 或 v2 的备份。

## 工作区与升级

默认工作区在 `%LOCALAPPDATA%\AnyChat\workspace`。升级前结束桌面与服务进程，再用新版本打开。若 SQLite 有待执行的迁移，应用会先将数据库在线复制至工作区的 `migration-backups` 子目录。副本包含已提交到 WAL 的数据、凭据槽引用和完整历史，请按工作区数据保管。系统凭据由当前 Windows 用户的凭据库管理。

升级失败时，错误会显示已生成的副本路径。迁移事务会回滚。若需要回到旧程序版本，先退出所有 AnyChat 进程，另行保留当前工作区，再从提示的副本创建一个单独的工作区。把副本复制为新目录中的 `anychat.sqlite3`，副本自身已包含已提交数据。使用旧桌面版本按下列方式打开。服务版本可使用 `--data-dir` 指向包含该 `workspace` 子目录的数据目录。

```powershell
.\anychat.exe --workspace "C:\AnyChat-Recovery\workspace"
.\anychat-launcher.exe --mode service --data-dir "C:\AnyChat-Recovery"
```

## 局域网和离线模型

服务默认只监听回环。选择具体网卡后提供 PEM 格式的 TLS 证书及私钥，证书 SAN 需覆盖客户端访问的地址，客户端需信任签发方。控制台输入 `pair <前端序号>`，把生成的一次性链接交给对应浏览器。输入 `revoke` 收回局域网授权。

局域网模型服务可在「Provider 与模型」中选「本机 / 局域网 HTTP」，填写带版本的 API 根地址，例如 `http://192.168.1.20:8080/v1`。OpenAI 兼容服务可选「OpenAI Chat Completions」。上游开放无凭据访问时，鉴权方式选「无鉴权」，保存后刷新模型目录并添加模型。

Chat Completions 可在 Provider 设置中选择模型支持的推理强度。选择「上游默认」会让模型服务自行决定。「对话上下文」的输出 token 上限留空时，Chat Completions 请求会省略 `max_tokens` 和 `max_completion_tokens`，由服务端决定输出长度。Anthropic Messages 要求携带 `max_tokens`，留空时由应用填写协议所需的值。

离线使用前在联网环境安装 Ollama 并准备本地模型，确认关闭 Ollama 云功能，然后在 AnyChat 的 Provider 设置中使用本机回环地址和已下载的模型。断网运行时可继续使用工作区的历史、搜索、下载和备份。

## 核对发布包

使用 `Get-FileHash -Algorithm SHA256` 对照同名 ZIP 的 `.sha256` 文件。包内 `build-info.json` 记录版本、构建提交和两个程序的 SHA-256。对已签名包可使用 `Get-AuthenticodeSignature` 检查两份程序的签名状态与证书。
