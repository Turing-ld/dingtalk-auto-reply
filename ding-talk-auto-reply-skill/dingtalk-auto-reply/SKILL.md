---
name: dingtalk-auto-reply
description: >-
  当用户需要在 Windows 上配置、启停、修改、查看或排查钉钉消息监听与自动回复规则（如群聊/私聊自动回复、下班/周末/休假值守、老板或客户紧急消息提醒、关键词/正则/排除词/仅@我触发、Windows 桌面通知、微信 ClawBot 提醒推送、规则导入导出、后台守护进程与开机自启）时触发此技能。无需提前安装桌面端应用，内置零依赖纯 Python 独立脚本。
version: 1.0.0
user-invocable: true
---

# 钉钉自动回复（Windows 独立 Skill 版）

通过钉钉官方 **DingTalk Workspace CLI（DWS）** 个人身份授权与实时事件订阅，在 Windows 后台常驻监听钉钉群/联系人消息，按规则自动回复或通过 Windows 桌面弹窗 / 微信 ClawBot 推送提醒。**无需提前安装任何桌面应用，所有脚本仅依赖 Python 3.8+ 标准库（零第三方 pip 依赖）。**

## 运行约定

- 本技能所有操作均通过统一的非交互 JSON 命令行入口 `scripts/cli.py` 完成（位于本 `SKILL.md` 所在目录下）。
- 调用命令示例（将 `<SKILL_DIR>` 替换为当前技能目录路径；若 `python` 不可用则改用 `py -3`）：
  ```powershell
  python "<SKILL_DIR>\scripts\cli.py" <子命令> [参数...]
  ```
- 所有子命令均输出 UTF-8 JSON（`{"ok": true, ...}` 或 `{"ok": false, "error": "..."}`），**绝不会等待 stdin 交互**。
- **Windows 中文与多行文本避坑**：创建或更新规则时，如果包含中文关键词、正则表达式或带 `---` 的多行回复模板，**务必先写成 UTF-8 JSON 文件再通过 `--json-file <临时文件路径>` 传入**，避免 PowerShell/CMD 引号转义错乱。
- 持久化数据默认存放在 `%LOCALAPPDATA%\dingtalk-auto-reply-skill`（配置 `auto-reply-rules.json`、托管 DWS `dws\dws.exe`、日志 `rule-<id>.log`、微信绑定状态 `wechat-ilink.json`），与桌面端导出的规则 JSON 完全兼容。

---

## 标准执行流程

### 1. 环境与授权预检（首次使用或排查问题必做）

```powershell
python "<SKILL_DIR>\scripts\cli.py" env
```

根据返回字段决定下一步：
1. **`dws.available` 为 `false`**：向用户说明将自动下载并校验官方 DWS v1.0.57（无需 Node.js / npm / 管理员权限），然后执行：
   ```powershell
   python "<SKILL_DIR>\scripts\cli.py" dws install
   ```
2. **`dws.authenticated` 为 `false`**：先告知用户即将拉起钉钉官方 OAuth 扫码授权页，然后执行：
   ```powershell
   python "<SKILL_DIR>\scripts\cli.py" dws login --timeout 180
   ```
3. **`dws.cliAccess.status` 为 `"blocked"`**：明确提示用户当前企业尚未开启“DWS CLI 管理”或账号不在白名单中，请其联系企业钉钉管理员在后台开通并等待约 5 分钟后重试（可用 `dws check-access` 复检）。

### 2. 搜索并确认监听目标（群 / 联系人）

**不要凭空猜测群 ID 或人员 ID。** 当用户提到群名或人名时，先查询候选列表：

```powershell
# 搜索钉钉群
python "<SKILL_DIR>\scripts\cli.py" search groups --query "项目群"

# 搜索指定群成员（推荐：支持外部联系人，可传多个 --group）
python "<SKILL_DIR>\scripts\cli.py" search people --query "张三" --group "id:cidXXXX"

# 未指定群时，搜索企业通讯录联系人
python "<SKILL_DIR>\scripts\cli.py" search people --query "张三"
```

- 命中多条候选时，列出群名 / 姓名 / 昵称和对应 ID，让用户明确选定后再写规则。
- 写入规则时**优先使用返回结果中的稳定 `ruleValue`**（如 `id:cid...`、`open:D...`、`user:...`），避免同名群/同名成员歧义。

### 3. 配置并确认规则

在写入或修改规则前，先阅读 `references/rule-schema.md` 了解完整字段和 6 套常用办公场景预设（下班值守、老板强提醒、售后群答疑、休假交接、夜间告警、组合拳）。

**安全确认要求**：
- 自动回复将以用户**本人钉钉账号**发送消息。新建会真正发消息的规则前，向用户简明复述确认：**监听范围（群/人）+ 触发/排除条件 + 是否仅 @我 + 回复话术 + 延迟与冷却 + 运行时段 + 通知渠道**。
- 如果用户只需要“提醒、不想自动回消息”，务必把 `replyText` 设为空字符串 `""`。
- 活跃大群默认建议开启 `onlyAtMe: true`，并配置合理的排除词（如 `不用回`、`收到`、`好的`）和冷却时间。

创建规则（推荐 `--json-file`，加 `--start` 可立即启动监听）：
```powershell
python "<SKILL_DIR>\scripts\cli.py" rule create --json-file "<temp_rule.json>" --start
```

修改规则（若规则正在运行，传 `--restart-if-running` 可自动无缝重启）：
```powershell
python "<SKILL_DIR>\scripts\cli.py" rule update --id "<规则ID或精确名称>" --json-file "<patch.json>" --restart-if-running
```

### 4. 管理监听、守护进程与开机自启

后台守护进程（`daemon.py`）以 Windows 无窗口独立进程常驻运行，**关闭 WorkBuddy 后仍继续监听并执行定时排班**。

```powershell
# 查看所有规则及运行状态
python "<SKILL_DIR>\scripts\cli.py" rule list

# 启动 / 停止 / 复制 / 删除单条规则（start 会自动拉起守护进程）
python "<SKILL_DIR>\scripts\cli.py" rule start --id "<规则ID或名称>"
python "<SKILL_DIR>\scripts\cli.py" rule stop --id "<规则ID或名称>"
python "<SKILL_DIR>\scripts\cli.py" rule duplicate --id "<规则ID或名称>" --name "新规则名"
python "<SKILL_DIR>\scripts\cli.py" rule delete --id "<规则ID或名称>"

# 查看规则命中与回复日志（支持关键词过滤） / 守护进程日志
python "<SKILL_DIR>\scripts\cli.py" logs get --id "<规则ID或名称>" --limit 50 --filter "命中"
python "<SKILL_DIR>\scripts\cli.py" logs clear --id "<规则ID或名称>"
python "<SKILL_DIR>\scripts\cli.py" logs daemon --limit 50

# 导出 / 合并导入规则 JSON（与桌面端导出的 JSON 互通）
python "<SKILL_DIR>\scripts\cli.py" rule export --out "D:\backup\dingtalk-rules.json"
python "<SKILL_DIR>\scripts\cli.py" rule import --file "D:\backup\dingtalk-rules.json"

# 查看 / 启停后台守护进程
python "<SKILL_DIR>\scripts\cli.py" daemon status
python "<SKILL_DIR>\scripts\cli.py" daemon start
python "<SKILL_DIR>\scripts\cli.py" daemon stop

# 开启 / 关闭 Windows 开机自启（让定时值守开机自动恢复）
python "<SKILL_DIR>\scripts\cli.py" autostart status
python "<SKILL_DIR>\scripts\cli.py" autostart enable
python "<SKILL_DIR>\scripts\cli.py" autostart disable
```

### 5. 绑定微信 ClawBot 提醒与通知测试（按需）

微信提醒使用腾讯 **iLink / ClawBot** 独立机器人对话，**不会读取或发送普通微信好友和微信群消息**。

1. 生成二维码并在浏览器打开扫码页：
   ```powershell
   python "<SKILL_DIR>\scripts\cli.py" wechat login-start
   ```
   告知用户浏览器已打开二维码页面（如未打开可提示其打开返回的 `qrHtmlPath` 路径，或展示二维码），请其用手机微信扫码确认。
2. 轮询等待扫码确认：
   ```powershell
   python "<SKILL_DIR>\scripts\cli.py" wechat login-poll --wait 45
   ```
   - 若返回 `status: "verify"`：向用户索要手机微信显示的数字验证码，执行 `wechat login-verify --code "<数字>"` 后再次 `wechat login-poll --wait 45`。
   - 若返回 `status: "waiting"` 或 `"scanned"`：告知用户继续在手机上确认后再次 `wechat login-poll --wait 45`。
   - 若返回 `status: "connected"`：此时守护进程已自动启动微信长轮询，**请引导用户在手机微信的 ClawBot 对话中发送 `绑定通知`**，收到机器人自动回复“钉钉自动回复通知已绑定”后即完成绑定。
3. 检查绑定状态并测试推送：
   ```powershell
   python "<SKILL_DIR>\scripts\cli.py" wechat status
   python "<SKILL_DIR>\scripts\cli.py" notify test --channel wechat
   python "<SKILL_DIR>\scripts\cli.py" notify test --channel windows
   ```
4. 如需解除微信绑定：`python "<SKILL_DIR>\scripts\cli.py" wechat logout`。

---

## 异常处理与按需查阅

- 当需要确认规则字段限制、模板变量或常用场景推荐配置时，读取 **`references/rule-schema.md`**。
- 当遇到 DWS 安装失败、企业 CLI 权限拦截、收不到新消息、历史消息误判、微信通知失效（`-2`/`-14`）、Windows 弹窗异常等问题时，读取 **`references/troubleshooting.md`**。
