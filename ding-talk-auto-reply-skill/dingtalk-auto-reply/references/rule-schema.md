# 规则字段规范与常用场景预设

## 1. 规则 JSON 完整结构

规则配置文件保存于 `%LOCALAPPDATA%\dingtalk-auto-reply-skill\auto-reply-rules.json`，与桌面端应用格式完全一致，可直接导入导出互通。

```json
{
  "name": "下班自动回复",
  "groupIds": ["id:cidXXXXXXXX"],
  "people": [],
  "triggers": [],
  "triggerMode": "any",
  "excludeKeywords": ["不用回", "收到", "好的"],
  "onlyAtMe": true,
  "replyText": "您好 {sender}，现在是非工作时间，消息我先记下了，上班后第一时间处理。\n---\n{sender} 你好，目前下班休息中，看到后会尽快回复您。",
  "replyDelaySeconds": 15,
  "replyCooldownMinutes": 30,
  "cooldownScope": "sender",
  "scheduleStart": "19:00",
  "scheduleEnd": "08:30",
  "scheduleDays": [1, 2, 3, 4, 5],
  "scheduleAutoStart": true,
  "aiTag": true,
  "mentionSender": false,
  "windowsNotify": false,
  "wechatNotify": true
}
```

### 字段详细说明

| 字段 | 类型 | 默认值（新建） | 说明与约束 |
| --- | --- | --- | --- |
| `name` | string | 必填 | 规则名称，1–80 字符。 |
| `groupIds` | string[] | `[]` | 最多 50 项；与 `people` 至少填一项。推荐用 `id:<openConversationId>`，也支持 `name:<群名>` 或裸 `cid...`。**群与人员同时配置时按“且（AND）”过滤**（仅监听指定群中指定人员的消息）。 |
| `people` | string[] | `[]` | 最多 50 项；留空表示不限发送人。推荐 `open:<openDingTalkId>` 或 `user:<userId>`，也支持 `name:<姓名>` / `nick:<昵称>`。省略前缀时 `D`/`d` 开头按 `openDingTalkId`，其余按 `userId`。 |
| `triggers` | string[] | `[]` | 最多 100 项；留空表示匹配任意非空文本消息。 |
| `triggerMode` | string | `"any"` | `"any"`（包含任一，不区分大小写）、`"all"`（同时包含全部）、`"regex"`（每项为一条正则，不区分大小写）。 |
| `excludeKeywords` | string[] | `[]` | 最多 100 项；命中任一排除词则直接跳过（既不回复也不通知）。 |
| `onlyAtMe` | bool | `false` | 群聊中仅当显式 @当前 DWS 授权账号时触发（私聊不受影响）。 |
| `replyText` | string | `""` | 自动回复话术，最多 4000 字符。**留空 `""` 表示仅记录日志和发通知，不发送钉钉回复**。支持模板变量和单独一行 `---` 分隔的多条候选话术（随机轮换且避免连续重复）。 |
| `replyDelaySeconds` | int | `10` | 延迟发送秒数（`0`–`86400`，`0` 表示立即发送）。日志和通知不延迟；停止规则或离开时段会取消尚未发出的延迟回复。 |
| `replyCooldownMinutes` | int | `3` | 防刷屏冷却分钟数（`0`–`1440`，`0` 表示关闭冷却）。 |
| `cooldownScope` | string | `"rule"` | `"rule"`（整条规则共用冷却）、`"conversation"`（按单会话独立冷却）、`"sender"`（按单发送人独立冷却）。 |
| `scheduleStart` / `scheduleEnd` | string | `"08:00"` / `"22:00"` | `HH:MM` 格式，支持跨午夜（如 `"19:00"` 到 `"08:30"`）；**两者都留空 `""` 表示全天运行**。 |
| `scheduleDays` | int[] | `[]` | 生效星期（`1`=周一 .. `7`=周日）；留空 `[]` 表示每天；`[1,2,3,4,5]`=工作日；`[6,7]`=周末。跨午夜时段按开始日归属星期（如周五 `19:00-08:30` 包含周六凌晨 `00:00-08:30`）。 |
| `scheduleAutoStart` | bool | `false` | 进入时间窗时由守护进程自动开启监听；手动 `rule stop` 仅暂停当前时间窗，下一个时间窗自动恢复。 |
| `aiTag` | bool | `true` | 是否在钉钉消息下方显示“通过 AI 发送”标记。 |
| `mentionSender` | bool | `false` | 群聊回复时是否引用原消息并 @发送人（关闭时在群里发普通文本消息）。 |
| `windowsNotify` | bool | `false` | 命中消息时是否弹出 Windows 桌面通知。 |
| `wechatNotify` | bool | `false` | 命中消息时是否推送到已绑定的微信 ClawBot 会话。 |

### 回复模板变量

- `{sender}`：消息发送人显示名称（缺失时回退为 `openDingTalkId`）
- `{time}`：发送回复时的本地时间（`HH:MM`）
- `{date}`：发送回复时的本地日期（`YYYY-MM-DD`）
- `{content}`：对方原消息预览（超 120 字自动截断并压平换行）
- `{rule}`：当前规则名称

---

## 2. 六大常用场景推荐预设

### 场景 1：下班 / 周末自动值守
- **时段**：工作日 `19:00-08:30`（`scheduleDays: [1,2,3,4,5]`，`scheduleAutoStart: true`）；周末可再复制一条设全天 `[6,7]`
- **范围**：监听常用群并开启 `onlyAtMe: true`，或监听常联系的同事
- **触发/排除**：`triggers: []`，`excludeKeywords: ["不用回", "收到", "好的"]`
- **节奏**：`replyDelaySeconds: 15`，`replyCooldownMinutes: 30`，`cooldownScope: "sender"`
- **话术示例**：
  ```text
  您好 {sender}，现在是非工作时间，消息我先记下了，上班后第一时间处理。如有急事请直接电话联系我~
  ---
  {sender} 你好，目前下班休息中，看到后会尽快回复您；特别紧急的事情可以电话找我。
  ```

### 场景 2：老板 / 核心客户强提醒（只提醒、不回复）
- **时段**：`08:30-21:00` 或全天（`""` / `""`）
- **范围**：`people` 填入搜索到的老板 / 核心客户 ID，`groupIds` 留空或只选重点项目群
- **触发**：`triggers: []`
- **回复**：**`replyText: ""`（必须留空）**
- **通知**：`windowsNotify: true`，`wechatNotify: true`

### 场景 3：项目群 / 售后群 FAQ 自动答复
- **时段**：工作日 `09:00-19:00`（`scheduleDays: [1,2,3,4,5]`，`scheduleAutoStart: true`）
- **范围**：指定业务群 / 售后群，`people: []`
- **触发/排除**：`triggers: ["报价", "价格表", "文档", "操作手册"]`，`triggerMode: "any"`，`excludeKeywords: ["已发", "已解决", "不用回"]`
- **回复方式**：`mentionSender: true`（群内精准引用提问并 @提问者）
- **节奏**：`replyDelaySeconds: 5`，`replyCooldownMinutes: 5`，`cooldownScope: "sender"`

### 场景 4：请假 / 出差自动交接
- **时段**：全天（`""` / `""`），`scheduleDays: []`
- **触发**：`onlyAtMe: true`，`triggers: []`
- **节奏**：`replyDelaySeconds: 10`，`replyCooldownMinutes: 60`，`cooldownScope: "sender"`
- **话术示例**：
  ```text
  {sender} 你好，我近期休假/外出中，钉钉可能无法及时查看。
  紧急事务请联系 @交接人 协助处理，其余事项我回来后第一时间跟进，感谢理解！
  ```

### 场景 5：夜间值班 / 线上异常关键词告警
- **时段**：`21:00-08:30`（跨午夜），`scheduleAutoStart: true`
- **范围**：指定运维群 / 客户应急群
- **触发/排除**：`triggers: ["告警", "报错", "故障", "宕机", "紧急"]`，`excludeKeywords: ["已恢复", "测试", "演练"]`
- **回复**：留空（只报警），或填写“收到异常信息，值班人员正在查看。”
- **通知**：`windowsNotify: true`，`wechatNotify: true`

### 场景 6：多规则组合
可同时运行多条互不干扰的规则（例如“老板强提醒” + “售后群 FAQ” + “下班值守”），均由同一个后台守护进程统一调度和监听。
