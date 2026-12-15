# 常见故障排查指南（Windows）

## 1. Python 环境问题
- **提示 `'python' 不是内部或外部命令`**：尝试改用 `py -3 "<SKILL_DIR>\scripts\cli.py" ...`；如果系统未安装 Python 3，请引导用户从 python.org 安装 Python 3.10+ 并勾选 `Add Python to PATH`。
- **中文乱码**：本技能所有脚本均强制使用 UTF-8 读写；如在 PowerShell 5.1 中观察终端显示乱码，可先执行 `[Console]::OutputEncoding = [System.Text.Encoding]::UTF8`，且传参尽量使用 `--json-file` 写入 UTF-8 文件。

## 2. DWS 安装与企业权限问题
- **`dws install` 下载失败**：脚本会依次尝试 GitHub Releases、jsDelivr、unpkg 和 npmmirror 国内镜像并校验官方 v1.0.57 SHA-256。若公司内网全部拦截，可让用户手动执行官方安装命令或下载 `dws.exe` 放入 `%LOCALAPPDATA%\dingtalk-auto-reply-skill\dws\dws.exe`（或设置环境变量 `DWS_PATH`）：
  ```powershell
  irm https://raw.githubusercontent.com/DingTalk-Real-AI/dingtalk-workspace-cli/main/scripts/install.ps1 | iex
  ```
- **`cliAccess.status == "blocked"`（提示未开通 CLI 访问权限）**：企业默认可能关闭个人 CLI 数据访问权限。请引导用户联系企业钉钉管理员在钉钉开放平台 / 管理后台开通 **“DWS CLI 管理”** 并将其加入可用范围，开通后通常需要等待约 **5 分钟** 生效，然后运行 `dws check-access` 复检。
- **多企业账号切换**：如果用户的 DWS 登录了多个钉钉组织，先在终端运行 `dws profile switch <corpId:userId>` 切换到目标企业，规则运行期间保持账号不变。
- **DWS 授权失效**：运行 `dws login` 重新扫码后，再重新启动相关规则。

## 3. 监听与自动回复排查
- **收不到历史消息**：这是预期安全设计——规则启动后只会处理启动之后的新消息，不会翻旧账回复历史聊天记录。
- **刚发的新消息也被日志记为“时间戳早于启动时间”**：通常是本机 Windows 系统时间比钉钉服务器快。本引擎会在监听稳定 10 秒后自动探测并校正时钟偏差；也可让用户在 Windows 设置中点击“立即同步时间”。
- **自己发测试消息没触发回复**：这是内置的**防自循环保护**（自动忽略当前 DWS 登录账号自己发出的消息、带 AI 标记的消息、以及 120 秒内自己刚发出的回复回声）。如需测试，请用另一位同事的账号发送消息，或仅在测试规则中显式将自己加入 `people` 目标。
- **提示“当前不在运行时段，无法启动规则”**：检查规则的 `scheduleStart` / `scheduleEnd` 和 `scheduleDays` 是否覆盖当前时间；全天生效请传 `--all-day`。
- **异常退出后残留远端订阅**：可运行 `dws event status` 检查 DWS 事件总线状态；重启守护进程（`daemon stop` 再 `daemon start`）即可恢复。

## 4. 微信 ClawBot 通知排查
- **扫码页未自动弹出**：直接读取 `wechat login-start` 返回的 `qrHtmlPath` 路径让用户在浏览器打开，或直接展示返回的 `qrAscii`。
- **已扫码但 `bound` 仍为 `false`**：必须在手机微信的 **ClawBot** 对话中发送精确文本 **`绑定通知`**，且确保后台守护进程正在运行（`daemon status` 中 `wechatPollerAlive` 应为 `true`）。
- **微信推送报错 `-2`（会话已失效）**：腾讯 iLink 的 `context_token` 有时效性。让用户回到微信 ClawBot 对话重新发送一次 `绑定通知` 即可刷新，无需重新扫码。
- **微信推送报错 `-14`（授权已失效）**：凭证已过期，请重新执行 `wechat login-start` + `wechat login-poll` 扫码授权并重新发送 `绑定通知`。

## 5. Windows 桌面通知排查
- 桌面通知通过内置 PowerShell WinRT Toast（回退系统托盘气球提示）发送，无需安装桌面应用。
- 若运行 `notify test --channel windows` 返回成功但屏幕未弹窗，检查 Windows **“设置 → 系统 → 通知”** 是否开启了“获取来自应用和其他发送者的通知”，以及是否开启了“专注助手 / 勿扰模式”。
