# 钉钉自动回复

一个本地 Tauri 工具：使用钉钉官方 DingTalk Workspace CLI（DWS）的个人身份授权和实时事件订阅，按规则监听消息并自动回复。

## 能力

- **一键部署与授权**：未安装 DWS 时可点击“一键安装 DWS”（不依赖 Node.js / npm）；点击“扫码授权”启动钉钉官方 OAuth 授权页，顶部直接展示当前登录账号与企业名称，本应用不保存授权令牌
- **可视化搜索选群 / 选人**：编辑规则时可直接按关键词搜索钉钉群、群成员或通讯录联系人，一键填入稳定 ID，免去手工查命令
- **灵活匹配规则**：
  - 群与人员同时配置时按“且”匹配；只配群或人员时按单项匹配；指定人员留空表示不限人员
  - 触发词支持 **包含任一（OR）**、**同时包含全部（AND）**、**正则表达式** 三种模式，支持配置**排除词**与**仅 @我 时触发**；触发词留空表示任意文本消息
- **动态回复模板与防刷屏**：
  - 支持 `{sender}`、`{time}`、`{date}`、`{content}`、`{rule}` 模板变量，以及用单独一行 `---` 分隔的多条随机轮换话术
  - 冷却范围支持按**整条规则**、**单会话（群/私聊）**或**单发送人**独立计算
  - 自动回复留空时只监听并记录日志，不发送回复；可选择是否显示“通过 AI 发送”，群聊可选引用回复并 @消息发送人
- **定时调度与星期过滤**：支持配置每日运行时段（支持跨午夜）、星期几（每天 / 工作日 / 周末 / 自定义）及自动开启；定时启动失败时指数退避重试，避免刷屏
- **高可靠后台监听**：
  - 规则启动后只处理新消息，自动校准本机与服务端时钟偏差，不回复启动前回放的历史消息
  - 监听流断线自动指数退避重连，启动结果通过进程握手实时回报，配置与设置采用原子写入 + 备份恢复
  - 消息事件去重、本人/AI 消息防循环、基于 SHA-256 的确定性 DWS 幂等键
- **系统托盘与规则管理**：
  - 支持关闭主窗口时最小化到系统托盘后台常驻、托盘显示运行中规则数、Windows 开机自启动
  - 支持规则复制、运行中一键“保存并重启”（`Ctrl/Cmd+S` 快捷键）、JSON 规则导出与合并导入
- **多渠道通知与可读日志**：
  - 匹配钉钉消息时可发送 Windows 系统通知与已绑定的微信 ClawBot 通知，支持一键发送测试通知
  - 界面展示最近 100 条本地时间格式日志，支持关键词过滤、一键复制与清空；本地文件最多保留当前 2 MiB 和一份轮转备份

## 前置条件

1. Windows 10/11。
2. 点击应用右上角“一键安装 DWS”。应用会下载官方 **v1.0.57** Windows x64 安装包、强制校验 SHA-256，并安装到应用数据目录的 `dws\dws.exe`；全程不需要 Node.js、npm 或管理员权限。GitHub 连不上时，会改从同一官方安装包的可访问镜像下载，校验值不变。

   如果应用内安装仍然失败，也可手动运行官方安装命令：

   ```powershell
   irm https://raw.githubusercontent.com/DingTalk-Real-AI/dingtalk-workspace-cli/main/scripts/install.ps1 | iex
   ```

3. 企业管理员需要在钉钉开放平台启用“CLI 访问管理”。如果组织尚未开通，授权页面会提示申请管理员审批。

应用支持一键安装的官方 `dws.exe` 和 npm 安装生成的 `dws.cmd`；会优先读取应用托管目录，其次读取 `DWS_PATH`，并兼容 `%USERPROFILE%\.local\bin`、npm 目录和系统 `PATH`。

如果 DWS 登录了多个企业账号，请先用 `dws profile switch <corpId:userId>` 选定当前账号；规则运行期间应保持该账号不变。

## 配置监听规则

- **群**：可直接点击“搜群添加”插入稳定 ID，或每行手动填写以下一种写法：
  - `name:项目群`：按群名解析
  - `id:cid...`：明确指定 `openConversationId`
  - `cid...`：兼容直接填写原始 `openConversationId`

  群名可与指定人员组合过滤；同名群无法仅凭名称唯一确定，必须使用 ID。也可通过 `dws chat search --query "群名" --format json` 查询。
- **人员**：可直接点击“搜人添加”（已配群时默认搜索对应群成员，未配群时搜索通讯录），或每行手动填写：
  - `name:张三` 或 `nick:小张`：与群组合时从群成员中按姓名或昵称匹配，群内同名/同昵称成员全部监听，并按 `openDingTalkId` 跨群去重（支持通讯录搜不到的外部联系人）；只填人员时按通讯录姓名、昵称或花名唯一解析
  - `user:<userId>`
  - `open:<openDingTalkId>`
  - 省略前缀时，以 `D`/`d` 开头的值按 `openDingTalkId` 处理，其余按 `userId` 处理。
- **触发条件**：
  - 触发词支持三种匹配模式：**包含任一**（默认）、**同时包含全部**、**正则表达式**（每行一条正则，大小写不敏感）；留空表示任意文本消息。
  - **排除词**：命中任一排除词时直接跳过，不触发通知也不自动回复。
  - **仅 @我 时触发**：开启后仅当消息显式 @ 当前 DWS 授权账号时才会触发。
- **自动回复与模板**：
  - 支持变量 `{sender}`（发送人）、`{time}`（`HH:MM`）、`{date}`（`YYYY-MM-DD`）、`{content}`（原消息截断预览）、`{rule}`（规则名）。
  - 使用单独一行 `---` 可配置多条候选话术，发送时自动随机轮换（尽量避免连续重复）。
  - 自动回复留空时仅记录日志并触发通知，不发送回复。
- **发送控制与运行时段**：
  - **延迟发送**：0–86400 秒（新规则默认 10 秒，0 表示立即回复）；日志和 Windows/微信通知不延迟，停止规则会取消尚未发送的回复。
  - **回复冷却**：0–1440 分钟（新规则默认 3 分钟，0 表示关闭），冷却范围可选“整条规则”“按会话（群/私聊）”或“按发送人”。
  - **运行时段与星期**：新规则默认 `8:00-22:00`，支持 `H:MM` / `HH:MM` 及跨午夜；星期留空表示每天生效，也可勾选工作日 / 周末 / 自定义星期几。勾选“自动开启”后会在进入时间窗时自动启动；手动停止仅暂停当前时间窗，重启应用或进入下一个时间窗后恢复。
  - **发送选项**：新规则默认显示“通过 AI 发送”；“群聊引用回复并 @消息人”默认关闭，开启后引用原消息并 @发送人。

## 微信与 Windows 通知

微信通知使用腾讯 **iLink / 微信 ClawBot（Beta）**，不是微信客户端 Hook。扫码确认后，请在微信 ClawBot 会话中发送 `绑定通知`；应用收到该消息后会自动回复绑定确认，并保存可用于通知的 `context_token`。

`context_token` 会失效。微信通知失败时，请回到 ClawBot 会话再次发送 `绑定通知`。可在“微信通知”弹窗或规则齿轮菜单中点击“测试通知”验证 Windows / 微信渠道是否畅通。该能力只能向已授权的 ClawBot 会话通知，不能读取或发送普通微信好友、微信群消息。

Windows toast 依赖安装器创建的应用身份和开始菜单快捷方式。请使用 NSIS 生成的 `*-setup.exe` 安装版；直接复制运行独立 EXE 不保证显示系统通知。

当前示例构建未使用商业代码签名证书，Windows SmartScreen 可能显示“未知发布者”；正式分发时应对 Setup 和主程序签名。

官方资料：[腾讯 openclaw-weixin](https://github.com/Tencent/openclaw-weixin)、[Tauri 通知插件](https://v2.tauri.app/plugin/notification/)、[Tauri Windows 安装器](https://v2.tauri.app/distribute/windows-installer/)、[Microsoft 桌面 toast 与 AppUserModelID](https://learn.microsoft.com/en-us/windows/win32/shell/enable-desktop-toast-with-appusermodelid)。

## 运行和构建

源码运行：

```powershell
.\run.ps1
```

构建独立程序：

```powershell
cargo build --release --locked --manifest-path .\src-tauri\Cargo.toml
```

产物位于 `src-tauri\target\release\dingtalk-cursor.exe`。

构建推荐的 Windows Setup 安装版：

```powershell
npx -y @tauri-apps/cli@2 build --bundles nsis
```

安装包位于 `src-tauri\target\release\bundle\nsis`。

## 版本检查与更新配置

应用内置了轻量更新检查能力（启动时静默检查，也可在「应用设置 → 版本与更新」手动检查，发现新版本后引导用户在浏览器下载新版 `*-setup.exe` 覆盖安装，不会丢失原有规则与授权绑定）：

1. 在 `src-tauri/src/updater.rs` 中将预留常量 `UPDATE_MANIFEST_URL` 填为你的静态 HTTPS 清单地址（如对象存储 OSS/COS 或公司内网地址）：
   ```rust
   pub(crate) const UPDATE_MANIFEST_URL: &str = "https://dl.example.com/dingtalk-auto-reply/version.json";
   ```
   本地调试时也可不改代码，直接通过环境变量 `AUTO_REPLY_UPDATE_URL` 临时覆盖（开发调试时允许 `http://127.0.0.1` / `http://localhost`）。
2. 在该地址托管如下格式的 `version.json`（仅接受 `https://` 下载地址）：
   ```json
   {
     "version": "0.5.0",
     "publishedAt": "2026-12-15",
     "notes": "1. 优化界面布局\n2. 新增企业 CLI 权限预检与手动安装引导",
     "downloadUrl": "https://dl.example.com/dingtalk-auto-reply/DingTalk-Auto-Reply-0.5.0-x64-setup.exe"
   }
   ```

## 数据与日志

规则保存在 Tauri 应用数据目录下的 `auto-reply-rules.json`，应用设置保存在 `app-settings.json`，日志文件名为 `rule-<规则ID>.log`。可在右上角“设置”弹窗中一键导出或合并导入规则 JSON。DWS 授权令牌由 DWS 自己保存；微信 ClawBot 凭证保存在当前 Windows 用户的应用数据目录中，均不会写入规则配置或日志。

当前自动回复只发送文本，可按规则携带 AI 标记；群聊默认发送普通消息，开启相应选项后才引用回复并 @消息人。关闭规则时应用会先通知工作进程停止监听；异常退出后 DWS 可能保留可复用的远端订阅，可用 `dws event status` 检查。
