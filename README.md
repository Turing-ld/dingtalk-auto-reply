# 钉钉自动回复

一个本地 Tauri 工具：使用钉钉官方 DingTalk Workspace CLI（DWS）的个人身份授权和实时事件订阅，按规则监听消息并自动回复。

## 能力

- 未安装 DWS 时可点击“一键安装 DWS”，不依赖 Node.js 或 npm
- 点击“扫码授权”启动钉钉官方 OAuth 授权页；本应用不保存授权令牌
- 可按群名或稳定 ID 配置指定群，并配置指定人员和触发词
- 指定人员留空表示不限人员；触发词留空表示任意文本消息
- 自动回复留空时只监听并记录日志，不发送回复
- 可配置每日运行时段和自动开启，支持跨午夜
- 规则启动后只处理新消息，不回复启动前回放的历史消息
- 自动回复可选择显示“通过 AI 发送”；群聊可选引用回复并 @消息发送人
- 群和人员同时配置时按“且”匹配；只配群或人员时按单项匹配
- 每条规则可独立启停
- 消息事件去重、AI 消息防循环、DWS 幂等键
- 匹配钉钉消息时，可向已绑定的微信 ClawBot 发送通知，并显示 Windows 系统通知
- 界面只展示最近 100 条日志；本地文件最多保留当前 2 MiB 和一份轮转备份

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

- 群：每行支持以下一种写法：
  - `name:项目群`：按群名解析
  - `id:cid...`：明确指定 `openConversationId`
  - `cid...`：兼容直接填写原始 `openConversationId`

  群名可与指定人员组合过滤；同名群无法仅凭名称唯一确定，必须使用 ID。可用 `dws chat search --query "群名" --format json` 查询。
- 人员：每行填写一个姓名、昵称、花名或稳定 ID：
  - `name:张三` 或 `nick:小张`：与群组合时从群成员中按姓名或昵称匹配，群内同名/同昵称成员全部监听，并按 `openDingTalkId` 跨群去重（支持通讯录搜不到的外部联系人）；只填人员时按通讯录姓名、昵称或花名唯一解析
  - `user:<userId>`
  - `open:<openDingTalkId>`
  - 省略前缀时，以 `D`/`d` 开头的值按 `openDingTalkId` 处理，其余按 `userId` 处理。
- 未指定群时，人员必须唯一匹配，歧义请使用稳定 ID；群成员可用 `dws chat +chat-members-list --group "群名" --member-types user --format json` 查询，未指定群时可用 `dws contact user search --query "姓名或昵称" --format json` 查询。钉钉号不是 DWS 事件过滤字段，不能直接用于监听。

指定人员留空表示不限制发送人；若同时填写群和人员，只有该人员在这些群里的消息会触发；只填写人员时，监听该人员发来的消息。触发词按“包含任一”匹配，留空表示任意文本消息。自动回复内容留空时，匹配的消息仍会写入日志，但不会发送回复。齿轮中的延迟发送时间为 0–86400 秒，新规则默认 10 秒，0 表示立即回复；自动回复冷却为 0–1440 分钟，新规则默认 3 分钟，0 表示关闭，一次回复成功后该规则在冷却期内不再回复。日志和 Windows/微信通知不延迟，停止规则会取消尚未发送的回复。新规则的“每日开启结束时间”默认为 `8:00-22:00`；起止时间均支持 `H:MM` 或 `HH:MM`，短横线两侧可有空格。留空表示全天运行，结束时间早于开始时间表示跨午夜。时间窗会自动停止已启动的规则，在时段外手动启动会被拒绝，发送自动回复前仍会再次校验当前时间。勾选“自动开启”后，规则会在运行窗口开始时自动启动；应用保持运行期间，手动停止只暂停当前时段，重启应用或进入下一个运行窗口会恢复。未勾选时不会自动启动。新规则默认显示“通过 AI 发送”。“群聊引用回复并 @消息人”默认关闭：关闭时发送普通群消息，不引用也不 @；开启时引用原消息并 @消息人。

## 微信与 Windows 通知

微信通知使用腾讯 **iLink / 微信 ClawBot（Beta）**，不是微信客户端 Hook。扫码确认后，请在微信 ClawBot 会话中发送 `绑定通知`；应用收到该消息后才有可用于通知的 `context_token`。

`context_token` 会失效。微信通知失败时，请回到 ClawBot 会话再次发送 `绑定通知`。该能力只能向已授权的 ClawBot 会话通知，不能读取或发送普通微信好友、微信群消息。

Windows toast 依赖安装器创建的应用身份和开始菜单快捷方式。请使用 NSIS 生成的 `*-setup.exe` 安装版；直接复制运行独立 EXE 不保证显示系统通知。

当前示例构建未使用商业代码签名证书，Windows SmartScreen 可能显示“未知发布者”；正式分发时应对 Setup 和主程序签名。

官方资料：[腾讯 openclaw-weixin](https://github.com/Tencent/openclaw-weixin)、[Tauri 通知插件](https://v2.tauri.app/plugin/notification/)、[Tauri Windows 安装器](https://v2.tauri.app/distribute/windows-installer/)、[Microsoft 桌面 toast 与 AppUserModelID](https://learn.microsoft.com/en-us/windows/win32/shell/enable-desktop-toast-with-appusermodelid)。

## 运行和构建

源码运行：

```powershell
.\run.ps1
```

也可以直接双击根目录的 `DingTalk Auto Reply.exe`。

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

## 数据与日志

规则保存在 Tauri 应用数据目录下的 `auto-reply-rules.json`，日志文件名为 `rule-<规则ID>.log`。DWS 授权令牌由 DWS 自己保存；微信 ClawBot 凭证保存在当前 Windows 用户的应用数据目录中，均不会写入规则配置或日志。

当前自动回复只发送文本，可按规则携带 AI 标记；群聊默认发送普通消息，开启相应选项后才引用回复并 @消息人。关闭规则时应用会先通知工作进程停止监听；异常退出后 DWS 可能保留可复用的远端订阅，可用 `dws event status` 检查。
