#!/usr/bin/env python3
"""Configuration storage, rule validation, schedule logic, and log management.

Zero external dependencies (Python 3.8+ standard library only).
Schema is 100% compatible with the DingTalk Auto Reply desktop app's auto-reply-rules.json.
"""

from __future__ import annotations

import datetime as dt
import json
import os
import re
import sys
import threading
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

CONFIG_FILE = "auto-reply-rules.json"
SETTINGS_FILE = "app-settings.json"
LOG_LIMIT_BYTES = 2 * 1024 * 1024
LOG_TAIL_BYTES = 64 * 1024
MAX_REPLY_DELAY_SECONDS = 86_400
MAX_REPLY_COOLDOWN_MINUTES = 1_440
MAX_RULES_IMPORT = 200

VALID_TRIGGER_MODES = ("any", "all", "regex")
VALID_COOLDOWN_SCOPES = ("rule", "conversation", "sender")

_CONFIG_IO_LOCK = threading.RLock()
_LOG_IO_LOCK = threading.RLock()


def default_data_dir() -> Path:
    env_dir = os.environ.get("DINGTALK_AUTO_REPLY_DATA_DIR", "").strip()
    if env_dir:
        return Path(env_dir).expanduser()
    if sys.platform == "win32":
        local_app_data = os.environ.get("LOCALAPPDATA", "").strip()
        if local_app_data:
            return Path(local_app_data) / "dingtalk-auto-reply-skill"
        user_profile = os.environ.get("USERPROFILE", "").strip()
        if user_profile:
            return Path(user_profile) / "AppData" / "Local" / "dingtalk-auto-reply-skill"
    return Path.home() / ".dingtalk-auto-reply-skill"


def config_path(data_dir: Path) -> Path:
    return data_dir / CONFIG_FILE


def settings_path(data_dir: Path) -> Path:
    return data_dir / SETTINGS_FILE


def log_path(data_dir: Path, rule_id: str) -> Path:
    return data_dir / f"rule-{rule_id}.log"


def daemon_log_path(data_dir: Path) -> Path:
    return data_dir / "daemon.log"


def _path_with_suffix(path: Path, suffix: str) -> Path:
    return Path(f"{str(path)}{suffix}")


def write_file_atomic(path: Path, data: bytes, label: str = "文件") -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise ValueError(f"创建数据目录失败：{exc}") from exc

    temporary = _path_with_suffix(path, ".tmp")
    backup = _path_with_suffix(path, ".bak")

    try:
        with open(temporary, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
    except OSError as exc:
        raise ValueError(f"写入{label}失败：{exc}") from exc

    try:
        if backup.exists():
            backup.unlink()
    except OSError as exc:
        raise ValueError(f"清理{label}备份失败：{exc}") from exc

    had_previous = path.exists()
    if had_previous:
        try:
            os.replace(path, backup)
        except OSError as exc:
            try:
                temporary.unlink()
            except OSError:
                pass
            raise ValueError(f"备份旧{label}失败：{exc}") from exc

    try:
        os.replace(temporary, path)
    except OSError as exc:
        if had_previous and backup.exists():
            try:
                os.replace(backup, path)
            except OSError:
                pass
        try:
            temporary.unlink()
        except OSError:
            pass
        raise ValueError(f"保存{label}失败：{exc}") from exc

    if had_previous:
        try:
            backup.unlink()
        except OSError:
            pass


def preview(value: str, limit: int = 120) -> str:
    text = value or ""
    if len(text) > limit:
        text = text[:limit] + "…"
    return text.replace("\r", " ").replace("\n", " ")


def _is_control_char(ch: str) -> bool:
    code = ord(ch)
    return code < 32 or code == 127 or (0x80 <= code <= 0x9F)


def normalized_values(values: Sequence[Any], field_name: str, limit: int) -> List[str]:
    result: List[str] = []
    seen = set()
    for raw in values or []:
        if not isinstance(raw, str):
            raw = str(raw)
        val = raw.strip()
        if not val:
            continue
        if any(_is_control_char(ch) for ch in val) or len(val) > 512:
            raise ValueError(f"{field_name} 中包含无效值")
        if val not in seen:
            seen.add(val)
            result.append(val)
    if len(result) > limit:
        raise ValueError(f"{field_name} 最多填写 {limit} 项")
    return result


def parse_clock_minutes(value: str) -> int:
    if not isinstance(value, str):
        raise ValueError("每日运行时间必须使用 HH:MM 格式")
    text = value.strip()
    parts = text.split(":")
    if len(parts) != 2:
        raise ValueError("每日运行时间必须使用 HH:MM 格式")
    h_str, m_str = parts
    if not (1 <= len(h_str) <= 2 and len(m_str) == 2 and h_str.isdigit() and m_str.isdigit()):
        raise ValueError("每日运行时间必须使用 HH:MM 格式")
    hour = int(h_str)
    minute = int(m_str)
    if hour > 23 or minute > 59:
        raise ValueError("每日运行时间必须在 00:00 到 23:59 之间")
    return hour * 60 + minute


def normalize_schedule(start: str, end: str) -> Tuple[str, str]:
    s = (start or "").strip()
    e = (end or "").strip()
    if not s and not e:
        return "", ""
    if not s or not e:
        raise ValueError("每日开始时间和结束时间必须同时填写，或都留空")
    s_min = parse_clock_minutes(s)
    e_min = parse_clock_minutes(e)
    if s_min == e_min:
        raise ValueError("每日开始时间和结束时间不能相同；全天运行请都留空")
    return (
        f"{s_min // 60:02d}:{s_min % 60:02d}",
        f"{e_min // 60:02d}:{e_min % 60:02d}",
    )


def normalize_schedule_days(days: Sequence[Any]) -> List[int]:
    normalized: List[int] = []
    for item in days or []:
        try:
            day = int(item)
        except (TypeError, ValueError) as exc:
            raise ValueError("生效星期必须在周一(1)到周日(7)之间") from exc
        if day < 1 or day > 7:
            raise ValueError("生效星期必须在周一(1)到周日(7)之间")
        if day not in normalized:
            normalized.append(day)
    normalized.sort()
    if len(normalized) == 7:
        normalized.clear()
    return normalized


def parse_group(value: str) -> Tuple[str, str]:
    text = (value or "").strip()
    if text.startswith("name:"):
        name = text[5:].strip()
        if name:
            return "--chat-query", name
        raise ValueError("群条目 name: 后必须填写群名")
    if text.startswith("id:"):
        cid = text[3:].strip()
        if cid:
            return "--chat-id", cid
        raise ValueError("群条目 id: 后必须填写 openConversationId")
    if not text:
        raise ValueError("群条目不能为空")
    return "--chat-id", text


def configured_group_id(value: str) -> Optional[str]:
    text = (value or "").strip()
    if text.startswith("name:"):
        return None
    if text.startswith("id:"):
        return text[3:].strip()
    return text


def parse_person(value: str) -> Tuple[str, str]:
    text = (value or "").strip()
    if text.startswith("user:"):
        uid = text[5:].strip()
        if uid:
            return "--user", uid
        raise ValueError("人员条目 user: 后必须填写 userId")
    if text.startswith("open:"):
        oid = text[5:].strip()
        if oid:
            return "--open-dingtalk-id", oid
        raise ValueError("人员条目 open: 后必须填写 openDingTalkId")
    if text.startswith("name:") or text.startswith("nick:"):
        query = text[5:].strip()
        if query:
            return "--user-query", query
        raise ValueError("人员条目 name:/nick: 后必须填写姓名或昵称")
    if not text:
        raise ValueError("人员 ID 不能为空")
    if text[0] in ("D", "d"):
        return "--open-dingtalk-id", text
    return "--user", text


def compile_trigger_regex(pattern: str) -> re.Pattern:
    try:
        return re.compile(pattern, re.IGNORECASE)
    except re.error as exc:
        raise ValueError(f"触发词正则无效（{pattern}）：{exc}") from exc


@dataclass
class RuleConfig:
    id: str
    name: str
    group_ids: List[str] = field(default_factory=list)
    people: List[str] = field(default_factory=list)
    triggers: List[str] = field(default_factory=list)
    trigger_mode: str = "any"
    exclude_keywords: List[str] = field(default_factory=list)
    only_at_me: bool = False
    reply_text: str = ""
    reply_delay_seconds: int = 0
    reply_cooldown_minutes: int = 0
    cooldown_scope: str = "rule"
    schedule_start: str = ""
    schedule_end: str = ""
    schedule_days: List[int] = field(default_factory=list)
    schedule_auto_start: bool = False
    ai_tag: bool = True
    mention_sender: bool = False
    windows_notify: bool = False
    wechat_notify: bool = False

    def to_dict(self) -> Dict[str, Any]:
        return {
            "id": self.id,
            "name": self.name,
            "groupIds": list(self.group_ids),
            "people": list(self.people),
            "triggers": list(self.triggers),
            "triggerMode": self.trigger_mode,
            "excludeKeywords": list(self.exclude_keywords),
            "onlyAtMe": self.only_at_me,
            "replyText": self.reply_text,
            "replyDelaySeconds": self.reply_delay_seconds,
            "replyCooldownMinutes": self.reply_cooldown_minutes,
            "cooldownScope": self.cooldown_scope,
            "scheduleStart": self.schedule_start,
            "scheduleEnd": self.schedule_end,
            "scheduleDays": list(self.schedule_days),
            "scheduleAutoStart": self.schedule_auto_start,
            "aiTag": self.ai_tag,
            "mentionSender": self.mention_sender,
            "windowsNotify": self.windows_notify,
            "wechatNotify": self.wechat_notify,
        }

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "RuleConfig":
        if not isinstance(data, dict):
            raise ValueError("规则条目必须为 JSON 对象")
        return cls(
            id=str(data.get("id") or ""),
            name=str(data.get("name") or ""),
            group_ids=list(data.get("groupIds") or []),
            people=list(data.get("people") or []),
            triggers=list(data.get("triggers") or []),
            trigger_mode=str(data.get("triggerMode") or "any"),
            exclude_keywords=list(data.get("excludeKeywords") or []),
            only_at_me=bool(data.get("onlyAtMe", False)),
            reply_text=str(data.get("replyText") or ""),
            reply_delay_seconds=int(data.get("replyDelaySeconds", 0)),
            reply_cooldown_minutes=int(data.get("replyCooldownMinutes", 0)),
            cooldown_scope=str(data.get("cooldownScope") or "rule"),
            schedule_start=str(data.get("scheduleStart") or ""),
            schedule_end=str(data.get("scheduleEnd") or ""),
            schedule_days=list(data.get("scheduleDays") or []),
            schedule_auto_start=bool(data.get("scheduleAutoStart", False)),
            ai_tag=bool(data.get("aiTag", True)),
            mention_sender=bool(data.get("mentionSender", False)),
            windows_notify=bool(data.get("windowsNotify", False)),
            wechat_notify=bool(data.get("wechatNotify", False)),
        )


def validate_rule_input(raw: Dict[str, Any], rule_id: Optional[str] = None, *, is_new: bool = False) -> RuleConfig:
    if not isinstance(raw, dict):
        raise ValueError("规则输入必须为 JSON 对象")

    target_id = rule_id or str(raw.get("id") or "").strip() or str(uuid.uuid4())
    try:
        uuid.UUID(target_id)
    except ValueError as exc:
        raise ValueError("规则 ID 必须为有效的 UUID") from exc

    name = str(raw.get("name") or "").strip()
    if not name or len(name) > 80:
        raise ValueError("规则名称不能为空，且最多 80 个字符")

    group_ids = normalized_values(raw.get("groupIds", []), "群条目", 50)
    people = normalized_values(raw.get("people", []), "人员条目", 50)
    triggers = normalized_values(raw.get("triggers", []), "触发词", 100)
    exclude_keywords = normalized_values(raw.get("excludeKeywords", []), "排除词", 100)

    if not group_ids and not people:
        raise ValueError("群条目和人员至少填写一项")

    for group in group_ids:
        parse_group(group)
    for person in people:
        parse_person(person)

    trigger_mode = str(raw.get("triggerMode", "any")).strip().lower()
    if trigger_mode not in VALID_TRIGGER_MODES:
        raise ValueError(f"triggerMode 必须为 {', '.join(VALID_TRIGGER_MODES)} 之一")

    if trigger_mode == "regex":
        for pattern in triggers:
            compile_trigger_regex(pattern)

    reply_text = str(raw.get("replyText", "")).strip()
    if len(reply_text) > 4_000:
        raise ValueError("自动回复最多 4000 个字符")
    if reply_text and not split_reply_variants(reply_text):
        raise ValueError("自动回复内容不能只包含分隔符，留空表示仅提醒不回复")

    default_delay = 10 if is_new else 0
    default_cooldown = 3 if is_new else 0
    default_start = "08:00" if is_new else ""
    default_end = "22:00" if is_new else ""

    raw_delay = raw.get("replyDelaySeconds", default_delay)
    try:
        reply_delay_seconds = int(raw_delay)
    except (TypeError, ValueError) as exc:
        raise ValueError("延迟发送时间必须为整数秒") from exc
    if reply_delay_seconds < 0 or reply_delay_seconds > MAX_REPLY_DELAY_SECONDS:
        raise ValueError(f"延迟发送时间必须在 0 到 {MAX_REPLY_DELAY_SECONDS} 秒之间")

    raw_cooldown = raw.get("replyCooldownMinutes", default_cooldown)
    try:
        reply_cooldown_minutes = int(raw_cooldown)
    except (TypeError, ValueError) as exc:
        raise ValueError("自动回复冷却必须为整数分钟") from exc
    if reply_cooldown_minutes < 0 or reply_cooldown_minutes > MAX_REPLY_COOLDOWN_MINUTES:
        raise ValueError(f"自动回复冷却必须在 0 到 {MAX_REPLY_COOLDOWN_MINUTES} 分钟之间")

    cooldown_scope = str(raw.get("cooldownScope", "rule")).strip().lower()
    if cooldown_scope not in VALID_COOLDOWN_SCOPES:
        raise ValueError(f"cooldownScope 必须为 {', '.join(VALID_COOLDOWN_SCOPES)} 之一")

    if "scheduleStart" in raw or "scheduleEnd" in raw:
        s_start = str(raw.get("scheduleStart") or "")
        s_end = str(raw.get("scheduleEnd") or "")
    else:
        s_start, s_end = default_start, default_end
    schedule_start, schedule_end = normalize_schedule(s_start, s_end)
    schedule_days = normalize_schedule_days(raw.get("scheduleDays", []))

    return RuleConfig(
        id=target_id,
        name=name,
        group_ids=group_ids,
        people=people,
        triggers=triggers,
        trigger_mode=trigger_mode,
        exclude_keywords=exclude_keywords,
        only_at_me=bool(raw.get("onlyAtMe", False)),
        reply_text=reply_text,
        reply_delay_seconds=reply_delay_seconds,
        reply_cooldown_minutes=reply_cooldown_minutes,
        cooldown_scope=cooldown_scope,
        schedule_start=schedule_start,
        schedule_end=schedule_end,
        schedule_days=schedule_days,
        schedule_auto_start=bool(raw.get("scheduleAutoStart", False)),
        ai_tag=bool(raw.get("aiTag", True)),
        mention_sender=bool(raw.get("mentionSender", False)),
        windows_notify=bool(raw.get("windowsNotify", False)),
        wechat_notify=bool(raw.get("wechatNotify", False)),
    )


def compile_rule_regexes(rule: RuleConfig) -> List[re.Pattern]:
    if rule.trigger_mode != "regex":
        return []
    return [compile_trigger_regex(pattern) for pattern in rule.triggers]


def rule_has_schedule(rule: RuleConfig) -> bool:
    return bool(rule.schedule_start and rule.schedule_end)


def rule_has_schedule_constraints(rule: RuleConfig) -> bool:
    return rule_has_schedule(rule) or bool(rule.schedule_days)


def format_schedule_days(days: Sequence[int]) -> str:
    if not days or len(days) == 7:
        return "每天"
    days_list = list(days)
    if days_list == [1, 2, 3, 4, 5]:
        return "工作日"
    if days_list == [6, 7]:
        return "周末"
    labels = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
    return "、".join(labels[d - 1] for d in days_list if 1 <= d <= 7)


def format_schedule_summary(rule: RuleConfig) -> str:
    time_part = f"{rule.schedule_start}-{rule.schedule_end}" if rule_has_schedule(rule) else "全天"
    if not rule.schedule_days:
        return time_part
    return f"{format_schedule_days(rule.schedule_days)} {time_part}"


def in_schedule_window(now_minutes: int, start_minutes: int, end_minutes: int) -> bool:
    if start_minutes < end_minutes:
        return start_minutes <= now_minutes < end_minutes
    return now_minutes >= start_minutes or now_minutes < end_minutes


def schedule_window_key(
    rule: RuleConfig,
    date_val: dt.date,
    now_minutes: int,
) -> Optional[dt.date]:
    if not rule_has_schedule(rule):
        window_date = date_val
    else:
        try:
            start = parse_clock_minutes(rule.schedule_start)
            end = parse_clock_minutes(rule.schedule_end)
        except ValueError:
            return None
        if start == end or not in_schedule_window(now_minutes, start, end):
            return None
        if start > end and now_minutes < end:
            window_date = date_val - dt.timedelta(days=1)
        else:
            window_date = date_val

    if rule.schedule_days:
        weekday = window_date.isoweekday()  # Monday=1 .. Sunday=7
        if weekday not in rule.schedule_days:
            return None
    return window_date


def rule_in_schedule_on(rule: RuleConfig, date_val: dt.date, now_minutes: int) -> bool:
    return schedule_window_key(rule, date_val, now_minutes) is not None


def current_schedule_window_key(rule: RuleConfig, now: Optional[dt.datetime] = None) -> Optional[dt.date]:
    current = now or dt.datetime.now()
    return schedule_window_key(rule, current.date(), current.hour * 60 + current.minute)


def rule_in_schedule_now(rule: RuleConfig, now: Optional[dt.datetime] = None) -> bool:
    return current_schedule_window_key(rule, now) is not None


def rule_should_auto_start(
    rule: RuleConfig,
    running: bool,
    suppressed_window: Optional[dt.date],
    current_window: Optional[dt.date],
) -> bool:
    return (
        rule.schedule_auto_start
        and not running
        and current_window is not None
        and suppressed_window != current_window
    )


def auto_start_retry_delay_seconds(failures: int) -> int:
    if failures <= 1:
        minutes = 1
    elif failures == 2:
        minutes = 2
    elif failures == 3:
        minutes = 5
    elif failures == 4:
        minutes = 10
    else:
        minutes = 30
    return minutes * 60


def seconds_until_next_minute(second: int) -> int:
    return max(1, 60 - (second % 60))


_URL_TOKEN_RE = re.compile(r"https?://[^\s\x00-\x1f\u0080-\U0010ffff]+")
_INLINE_REPLY_SEP_RE = re.compile(
    r"(?:[-\uFF0D]{3,}|(?:\u2014[-\uFF0D]|[-\uFF0D]\u2014)[-\uFF0D\u2014]*)"
)
_ZERO_WIDTH_CHARS = frozenset("\u200b\u200c\u200d\ufeff")
_SINGLE_DASH_CHARS = frozenset("-\uFF0D\u2010\u2011\u2012\u2013")
_EM_DASH_CHARS = frozenset("\u2014\u2015\u2500")


def _is_reply_divider_line(line: str) -> bool:
    weight = 0
    has_em_dash = False
    for ch in line:
        if ch.isspace() or ch in _ZERO_WIDTH_CHARS:
            continue
        if ch in _SINGLE_DASH_CHARS:
            weight += 1
        elif ch in _EM_DASH_CHARS:
            weight += 2
            has_em_dash = True
        else:
            return False
    return weight >= 3 or has_em_dash


def _split_inline_reply_line(line: str) -> Optional[List[str]]:
    urls = [(m.start(), m.end()) for m in _URL_TOKEN_RE.finditer(line)]
    parts: List[str] = []
    last = 0
    found = False
    for match in _INLINE_REPLY_SEP_RE.finditer(line):
        start, end = match.start(), match.end()
        if any(start >= u_start and end <= u_end for u_start, u_end in urls):
            continue
        parts.append(line[last:start])
        last = end
        found = True
    if not found:
        return None
    parts.append(line[last:])
    return parts


def split_reply_variants(template: str) -> List[str]:
    normalized = (template or "").replace("\r\n", "\n").replace("\r", "\n")
    variants: List[str] = []
    current: List[str] = []

    def _flush() -> None:
        candidate = "\n".join(current).strip()
        if candidate:
            variants.append(candidate)
        current.clear()

    for line in normalized.split("\n"):
        if _is_reply_divider_line(line):
            _flush()
        else:
            parts = _split_inline_reply_line(line)
            if parts is not None:
                last_idx = len(parts) - 1
                for idx, part in enumerate(parts):
                    piece = part.strip()
                    if idx < last_idx:
                        if piece:
                            current.append(piece)
                        _flush()
                    elif piece:
                        current.append(piece)
            else:
                current.append(line)
    _flush()
    return variants


def reply_cooldown_remaining(
    last_reply_monotonic: Optional[float],
    cooldown_minutes: int,
    now_monotonic: float,
) -> Optional[float]:
    if cooldown_minutes <= 0 or last_reply_monotonic is None:
        return None
    elapsed = max(0.0, now_monotonic - last_reply_monotonic)
    remaining = (cooldown_minutes * 60.0) - elapsed
    return remaining if remaining > 0.0 else None


def reply_in_cooldown(last_reply_monotonic: Optional[float], cooldown_minutes: int, now_monotonic: float) -> bool:
    return reply_cooldown_remaining(last_reply_monotonic, cooldown_minutes, now_monotonic) is not None


def load_rules(data_dir: Path) -> List[RuleConfig]:
    with _CONFIG_IO_LOCK:
        path = config_path(data_dir)
        backup = _path_with_suffix(path, ".bak")
        if path.exists():
            source = path
        elif backup.exists():
            source = backup
        else:
            return []
        try:
            text = source.read_text(encoding="utf-8")
        except OSError as exc:
            raise ValueError(f"读取配置失败：{exc}") from exc
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError as exc:
            raise ValueError(f"配置文件格式错误：{exc}") from exc
        if not isinstance(parsed, dict) or not isinstance(parsed.get("rules", []), list):
            raise ValueError("配置文件格式错误：缺少 rules 数组")
        return [RuleConfig.from_dict(item) for item in parsed.get("rules", [])]


def save_rules(data_dir: Path, rules: Sequence[RuleConfig]) -> None:
    with _CONFIG_IO_LOCK:
        payload = {"rules": [rule.to_dict() for rule in rules]}
        data = json.dumps(payload, ensure_ascii=False, indent=2).encode("utf-8")
        write_file_atomic(config_path(data_dir), data, "配置")


def find_rule_by_ref(rules: Sequence[RuleConfig], ref: str) -> RuleConfig:
    needle = (ref or "").strip()
    if not needle:
        raise ValueError("请提供规则 ID 或规则名称")
    for rule in rules:
        if rule.id == needle:
            return rule
    exact_names = [rule for rule in rules if rule.name == needle]
    if len(exact_names) == 1:
        return exact_names[0]
    if len(exact_names) > 1:
        ids = ", ".join(r.id for r in exact_names)
        raise ValueError(f"存在 {len(exact_names)} 条同名规则“{needle}”，请改用规则 ID：{ids}")
    ci_names = [rule for rule in rules if rule.name.lower() == needle.lower()]
    if len(ci_names) == 1:
        return ci_names[0]
    raise ValueError(f"未找到规则：{needle}")


def parse_import_rules_json(raw: str) -> List[RuleConfig]:
    trimmed = (raw or "").strip()
    if not trimmed:
        raise ValueError("导入文件内容为空")
    try:
        parsed = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        raise ValueError("导入文件格式错误，需为导出的规则 JSON 文件") from exc

    if isinstance(parsed, dict) and isinstance(parsed.get("rules"), list):
        items = parsed["rules"]
    elif isinstance(parsed, list):
        items = parsed
    else:
        raise ValueError("导入文件格式错误，需为导出的规则 JSON 文件")

    if not items:
        raise ValueError("导入文件中不包含任何规则")
    if len(items) > MAX_RULES_IMPORT:
        raise ValueError(f"单次最多导入 {MAX_RULES_IMPORT} 条规则")

    validated: List[RuleConfig] = []
    for idx, item in enumerate(items, start=1):
        try:
            rule = validate_rule_input(item, rule_id=str(uuid.uuid4()), is_new=False)
        except ValueError as exc:
            raise ValueError(f"第 {idx} 条规则校验失败：{exc}") from exc
        validated.append(rule)
    return validated


def append_log(data_dir: Path, rule_id: str, message: str) -> None:
    _append_log_file(log_path(data_dir, rule_id), message)


def append_daemon_log(data_dir: Path, message: str) -> None:
    _append_log_file(daemon_log_path(data_dir), message)


def _append_log_file(path: Path, message: str) -> None:
    with _LOG_IO_LOCK:
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            if path.exists() and path.stat().st_size >= LOG_LIMIT_BYTES:
                backup = path.with_suffix(path.suffix + ".1")
                if backup.exists():
                    backup.unlink()
                os.replace(path, backup)
            timestamp = dt.datetime.now().strftime("%Y-%m-%d %H:%M:%S")
            line = (message or "").replace("\r", " ").replace("\n", " ")
            with open(path, "a", encoding="utf-8", errors="replace") as handle:
                handle.write(f"[{timestamp}] {line}\n")
        except OSError:
            pass


def format_log_line(line: str) -> str:
    if line.startswith("[") and "] " in line:
        raw_ts, body = line[1:].split("] ", 1)
        if 9 <= len(raw_ts) <= 11 and raw_ts.isdigit():
            try:
                formatted = dt.datetime.fromtimestamp(int(raw_ts)).strftime("%Y-%m-%d %H:%M:%S")
                return f"[{formatted}] {body}"
            except (OSError, OverflowError, ValueError):
                pass
    return line


def read_tail_log_lines(path: Path, max_lines: int = 100, keyword: str = "") -> List[str]:
    if not path.exists():
        return []
    try:
        size = path.stat().st_size
        truncated = size > LOG_TAIL_BYTES
        with open(path, "rb") as handle:
            if truncated:
                handle.seek(-LOG_TAIL_BYTES, os.SEEK_END)
            raw = handle.read()
    except OSError as exc:
        raise ValueError(f"读取日志失败：{exc}") from exc

    if truncated:
        nl = raw.find(b"\n")
        if nl != -1:
            raw = raw[nl + 1 :]
    text = raw.decode("utf-8", errors="replace")
    lines = [format_log_line(line) for line in text.splitlines()]
    kw = (keyword or "").strip().lower()
    if kw:
        lines = [line for line in lines if kw in line.lower()]
    if max_lines > 0 and len(lines) > max_lines:
        lines = lines[-max_lines:]
    return lines


def clear_rule_logs(data_dir: Path, rule_id: str) -> None:
    path = log_path(data_dir, rule_id)
    for target in (path, path.with_suffix(path.suffix + ".1")):
        try:
            if target.exists():
                target.unlink()
        except OSError:
            pass
