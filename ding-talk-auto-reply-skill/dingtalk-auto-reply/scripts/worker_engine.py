#!/usr/bin/env python3
"""High-reliability DWS message listener and auto-reply worker engine.

Zero external dependencies (Python 3.8+ standard library only).
Ports all safeguards from src-tauri/src/worker.rs:
- History replay guard + automatic clock skew calibration
- Message deduplication (LRU 1000)
- Self-message / AI-tag / own-reply anti-loop protection
- Trigger modes (any/all/regex), exclude keywords, only-@me detection
- Template rendering ({sender}, {time}, {date}, {content}, {rule}) + `---` random rotation
- Delayed reply queue + scoped cooldown (rule/conversation/sender)
- Deterministic SHA-256 idempotency UUID
- Exponential backoff auto-reconnect + auth-loss detection
"""

from __future__ import annotations

import datetime as dt
import hashlib
import json
import math
import queue
import random
import re
import subprocess
import sys
import threading
import time
import uuid
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Deque, Dict, List, Optional, Sequence, Set, Tuple

from config_store import (
    RuleConfig,
    append_log,
    compile_rule_regexes,
    configured_group_id,
    parse_group,
    parse_person,
    preview,
    reply_cooldown_remaining,
    reply_in_cooldown,
    rule_in_schedule_now,
    split_reply_variants,
)
from dws_client import (
    DwsRuntime,
    choose_group_person_targets,
    dws_authenticated,
    dws_env,
    ensure_personal_event_bus,
    find_bool_field,
    find_field,
    load_group_people,
    normalized_key,
    output_error,
    resolve_group_name,
    resolve_person_query,
    run_dws,
    subprocess_kwargs,
    value_text,
)

RECENT_MESSAGE_LIMIT = 1_000
RECENT_REPLY_TTL_SECONDS = 120.0
LISTENER_STABLE_SECONDS = 60.0
REPLAY_GUARD_WINDOW_SECONDS = 10.0
CLOCK_SKEW_MATCH_TOLERANCE_MS = 5_000
CLOCK_SKEW_SAFETY_BUFFER_MS = 2_000


@dataclass(frozen=True)
class EventSource:
    kind: str  # "group" | "person"
    target: str
    label: str


@dataclass(frozen=True)
class ListenerSpec:
    args: List[str]
    source: EventSource


@dataclass
class SelfIdentity:
    open_dingtalk_id: Optional[str] = None
    user_id: Optional[str] = None
    display_names: List[str] = field(default_factory=list)


@dataclass
class MessageEvent:
    event_type: str
    message_id: str
    conversation_id: str
    sender: str
    sender_open_dingtalk_id: str
    sender_user_id: str
    content: str
    occurred_at_ms: int
    ai_tagged: bool
    is_group: Optional[bool]
    is_at_me: Optional[bool]
    mentioned_ids: List[str]


@dataclass
class ListenerSlot:
    spec: ListenerSpec
    proc: Optional[subprocess.Popen] = None
    generation: int = 1
    connected_at: Optional[float] = None
    consecutive_failures: int = 0
    reconnect_at: Optional[float] = None
    reconnecting: bool = False


def nested_payload(value: Any) -> Any:
    if isinstance(value, dict) and isinstance(value.get("data"), str):
        try:
            parsed = json.loads(value["data"])
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
    return value


def detect_is_group(value: Any, event_type: str) -> Optional[bool]:
    if "group" in (event_type or "").lower():
        return True
    flag = find_bool_field(value, ("is_group", "isGroup", "is_group_chat", "isGroupChat"))
    if flag is not None:
        return flag
    single_flag = find_bool_field(
        value, ("is_single_chat", "isSingleChat", "is_direct", "isDirect")
    )
    if single_flag is not None:
        return not single_flag
    kind = find_field(
        value,
        (
            "conversation_type",
            "conversationType",
            "chat_type",
            "chatType",
            "conversation_scene",
            "conversationScene",
        ),
    )
    if kind is not None:
        low = kind.strip().lower()
        if low in ("2", "group", "group_chat", "groupchat"):
            return True
        if low in ("1", "single", "single_chat", "singlechat", "private", "direct", "o2o", "p2p", "dm"):
            return False
    title = find_field(
        value, ("group_name", "groupName", "conversation_title", "conversationTitle")
    )
    if title and title.strip():
        return True
    return None


def normalize_epoch_ms(raw: int) -> int:
    if 1_000_000_000 <= raw < 100_000_000_000:
        return raw * 1_000
    return raw


def has_ai_marker(value: Any) -> bool:
    if isinstance(value, dict):
        for k, v in value.items():
            norm = normalized_key(str(k))
            if norm in ("clawtype", "agentproduct"):
                txt = value_text(v)
                if txt is not None and txt.strip():
                    return True
            if norm == "aitag" and v is True:
                return True
            if has_ai_marker(v):
                return True
    elif isinstance(value, list):
        return any(has_ai_marker(item) for item in value)
    return False


def collect_mentioned_ids(value: Any) -> List[str]:
    wanted = {
        normalized_key(k)
        for k in ("atusers", "atopenDingtalkids", "atuserids", "mentions", "atlist")
    }
    id_keys = {"opendingtalkid", "dingtalkid", "userid", "staffid", "id"}
    ids: List[str] = []
    seen: Set[str] = set()

    def push_id(raw: str) -> None:
        trimmed = (raw or "").strip()
        if trimmed and trimmed not in seen:
            seen.add(trimmed)
            ids.append(trimmed)

    def extract_item(item: Any) -> None:
        if isinstance(item, str):
            push_id(item)
        elif isinstance(item, dict):
            for k, v in item.items():
                if normalized_key(str(k)) in id_keys:
                    txt = value_text(v)
                    if txt is not None:
                        push_id(txt)

    def walk(node: Any) -> None:
        if isinstance(node, dict):
            for k, v in node.items():
                if normalized_key(str(k)) in wanted:
                    if isinstance(v, list):
                        for item in v:
                            extract_item(item)
                    elif isinstance(v, str):
                        for part in re.split(r"[,;]", v):
                            push_id(part)
                    else:
                        extract_item(v)
                else:
                    walk(v)
        elif isinstance(node, list):
            for item in node:
                walk(item)

    walk(value)
    return ids


def parse_event(line: str) -> MessageEvent:
    try:
        value = json.loads(line)
    except json.JSONDecodeError as exc:
        raise ValueError(f"无效 JSON：{exc}") from exc
    value = nested_payload(value)

    raw_ts_str = find_field(value, ("event_time", "eventTime")) or find_field(
        value, ("timestamp", "create_at", "createAt")
    )
    if raw_ts_str is None:
        raise ValueError("事件缺少有效的 event_time 或 timestamp")
    try:
        raw_occurred_at = int(float(raw_ts_str))
    except ValueError as exc:
        raise ValueError("事件缺少有效的 event_time 或 timestamp") from exc
    if raw_occurred_at < 0:
        raise ValueError("事件缺少有效的 event_time 或 timestamp")

    occurred_at_ms = normalize_epoch_ms(raw_occurred_at)
    event_type = find_field(value, ("type", "event_type", "eventType")) or ""
    is_group = detect_is_group(value, event_type)
    is_at_me = find_bool_field(
        value, ("is_at_me", "isAtMe", "at_me", "atMe", "is_mentioned", "isMentioned")
    )
    mentioned_ids = collect_mentioned_ids(value)

    event = MessageEvent(
        event_type=event_type,
        message_id=find_field(value, ("message_id", "messageId", "openMessageId", "msgId")) or "",
        conversation_id=find_field(
            value, ("conversation_id", "conversationId", "openConversationId")
        )
        or "",
        sender=find_field(value, ("sender", "senderName")) or "",
        sender_open_dingtalk_id=find_field(
            value,
            ("sender_open_dingtalk_id", "senderOpenDingTalkId", "senderOpenDingtalkId"),
        )
        or "",
        sender_user_id=find_field(
            value, ("sender_user_id", "senderUserId", "sender_staff_id", "senderStaffId")
        )
        or "",
        content=find_field(value, ("content", "text", "messageContent")) or "",
        occurred_at_ms=occurred_at_ms,
        ai_tagged=has_ai_marker(value),
        is_group=is_group,
        is_at_me=is_at_me,
        mentioned_ids=mentioned_ids,
    )
    if not event.message_id or not event.conversation_id or not event.sender_open_dingtalk_id:
        raise ValueError("事件缺少 message_id、conversation_id 或 sender_open_dingtalk_id")
    return event


class EventFreshnessTracker:
    def __init__(self, worker_started_at_ms: int, worker_started_at_mono: float) -> None:
        self.worker_started_at_ms = worker_started_at_ms
        self.worker_started_at_mono = worker_started_at_mono
        self.clock_ahead_ms: Optional[int] = None
        self.skew_candidate: Optional[Tuple[float, int]] = None
        self.behind_warned = False
        self.history_notice_written = False

    def evaluate(
        self,
        event_time_ms: int,
        listener_uptime_s: float,
        now_mono: float,
    ) -> Tuple[bool, Optional[str]]:
        elapsed_ms = max(0, int((now_mono - self.worker_started_at_mono) * 1000))
        local_now_ms = self.worker_started_at_ms + elapsed_ms
        if self.clock_ahead_ms is not None:
            effective_start_ms = max(
                0,
                self.worker_started_at_ms - (self.clock_ahead_ms + CLOCK_SKEW_SAFETY_BUFFER_MS),
            )
        else:
            effective_start_ms = self.worker_started_at_ms

        if event_time_ms >= effective_start_ms:
            notice: Optional[str] = None
            if not self.behind_warned and event_time_ms > local_now_ms + 15_000:
                self.behind_warned = True
                diff_s = (event_time_ms - local_now_ms) // 1000
                notice = f"检测到本机时间比钉钉服务器慢约 {diff_s} 秒，建议同步系统时间以避免误处理历史消息"
            return True, notice

        lag_ms = max(0, local_now_ms - event_time_ms)
        if self.clock_ahead_ms is None and listener_uptime_s >= REPLAY_GUARD_WINDOW_SECONDS:
            if self.skew_candidate is not None:
                prev_at, prev_lag = self.skew_candidate
                if (now_mono - prev_at) >= 1.0 and abs(prev_lag - lag_ms) <= CLOCK_SKEW_MATCH_TOLERANCE_MS:
                    self.clock_ahead_ms = lag_ms
                    self.skew_candidate = None
                    calibrated_start = max(
                        0,
                        self.worker_started_at_ms - (lag_ms + CLOCK_SKEW_SAFETY_BUFFER_MS),
                    )
                    if event_time_ms >= calibrated_start:
                        return (
                            True,
                            f"检测到本机时间比钉钉服务器快约 {lag_ms // 1000} 秒，已自动校正历史消息过滤基线",
                        )
            self.skew_candidate = (now_mono, lag_ms)
            return (
                False,
                f"已忽略时间戳早于启动时间的消息（差值约 {lag_ms // 1000} 秒）；若这是刚收到的新消息，请校准本机系统时间",
            )

        notice = None
        if not self.history_notice_written:
            self.history_notice_written = True
            notice = "已忽略规则启动前的历史消息"
        return False, notice


def content_mentions_name(content: str, name: str) -> bool:
    needle = f"@{name.strip()}".lower()
    if len(needle) <= 1:
        return False
    haystack = (content or "").lower()
    start = 0
    punct = set(",.:;!?，。：；！？")
    while True:
        offset = haystack.find(needle, start)
        if offset == -1:
            return False
        end = offset + len(needle)
        if end >= len(haystack):
            return True
        next_ch = haystack[end]
        if next_ch.isspace() or next_ch in punct:
            return True
        start = end


def event_mentions_self(event: MessageEvent, self_identity: SelfIdentity) -> bool:
    if event.is_at_me is True:
        return True
    for mid in event.mentioned_ids:
        if self_identity.open_dingtalk_id and self_identity.open_dingtalk_id == mid:
            return True
        if self_identity.user_id and self_identity.user_id == mid:
            return True
    if event.is_at_me is False:
        return False
    return any(content_mentions_name(event.content, name) for name in self_identity.display_names)


def content_matches_exclude(content: str, exclude_keywords: Sequence[str]) -> bool:
    if not exclude_keywords:
        return False
    lower = (content or "").lower()
    return any(word.lower() in lower for word in exclude_keywords)


def content_matches_triggers(
    content: str,
    triggers: Sequence[str],
    mode: str,
    compiled_regexes: Sequence[re.Pattern],
) -> bool:
    if not triggers:
        return True
    if mode == "any":
        lower = (content or "").lower()
        return any(t.lower() in lower for t in triggers)
    if mode == "all":
        lower = (content or "").lower()
        return all(t.lower() in lower for t in triggers)
    if mode == "regex":
        return any(pattern.search(content or "") is not None for pattern in compiled_regexes)
    return False


def event_is_group(rule: RuleConfig, source: EventSource, event: MessageEvent) -> bool:
    if event.is_group is not None:
        return event.is_group
    return source.kind == "group" or bool(rule.group_ids)


def rule_matches_with_context(
    rule: RuleConfig,
    source: EventSource,
    event: MessageEvent,
    self_identity: SelfIdentity,
    compiled_regexes: Sequence[re.Pattern],
) -> bool:
    if event.ai_tagged or not event.content:
        return False
    if source.kind == "group":
        if source.target not in rule.group_ids:
            return False
    else:
        if source.target not in rule.people:
            return False
        if rule.group_ids:
            allowed_cids = [configured_group_id(g) for g in rule.group_ids]
            if event.conversation_id not in [cid for cid in allowed_cids if cid]:
                return False

    if rule.only_at_me and event_is_group(rule, source, event):
        if not event_mentions_self(event, self_identity):
            return False
    if content_matches_exclude(event.content, rule.exclude_keywords):
        return False
    return content_matches_triggers(event.content, rule.triggers, rule.trigger_mode, compiled_regexes)


def cooldown_scope_key(scope: str, event: MessageEvent) -> str:
    if scope == "conversation":
        return event.conversation_id.strip()
    if scope == "sender":
        return event.sender_open_dingtalk_id.strip()
    return "__rule__"


def check_enqueue_cooldown(
    scope_key: str,
    cooldown_minutes: int,
    delay_seconds: int,
    now_mono: float,
    last_replies_by_scope: Dict[str, float],
    in_flight_scope: Optional[str],
    latest_pending_due: Optional[float],
) -> Optional[Tuple[str, float]]:
    if cooldown_minutes <= 0:
        return None
    remaining = reply_cooldown_remaining(
        last_replies_by_scope.get(scope_key),
        cooldown_minutes,
        now_mono,
    )
    if remaining is not None:
        return ("active", remaining)
    cooldown_s = cooldown_minutes * 60.0
    new_due = now_mono + delay_seconds
    if in_flight_scope == scope_key and new_due < now_mono + cooldown_s:
        return ("in_flight", 0.0)
    if latest_pending_due is not None and new_due < latest_pending_due + cooldown_s:
        return ("pending", 0.0)
    return None


def choose_reply_variant(
    variants: Sequence[str],
    last_index: Optional[int],
) -> Tuple[str, Optional[int]]:
    if not variants:
        return "", None
    if len(variants) == 1:
        return variants[0], 0
    if last_index is not None and 0 <= last_index < len(variants):
        pick = random.randrange(len(variants) - 1)
        idx = pick + 1 if pick >= last_index else pick
    else:
        idx = random.randrange(len(variants))
    return variants[idx], idx


_TEMPLATE_TOKEN_RE = re.compile(r"\{(?:sender|content|time|date|rule)\}")


def render_reply_template(
    template: str,
    rule: RuleConfig,
    event: MessageEvent,
    now: Optional[dt.datetime] = None,
) -> str:
    current = now or dt.datetime.now()
    sender = event.sender.strip() or event.sender_open_dingtalk_id
    values = {
        "{sender}": sender,
        "{content}": preview(event.content),
        "{time}": current.strftime("%H:%M"),
        "{date}": current.strftime("%Y-%m-%d"),
        "{rule}": rule.name,
    }
    return _TEMPLATE_TOKEN_RE.sub(lambda match: values[match.group(0)], template)


def idempotency_uuid(rule_id: str, event_id: str) -> str:
    digest = bytearray(
        hashlib.sha256(
            f"dingtalk-auto-reply:idempotency:v1:{rule_id}:{event_id}".encode("utf-8")
        ).digest()[:16]
    )
    digest[6] = (digest[6] & 0x0F) | 0x80
    digest[8] = (digest[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(digest)))


def reply_command_args(
    rule: RuleConfig,
    event: MessageEvent,
    source: EventSource,
    reply_text: str,
) -> List[str]:
    is_grp = event_is_group(rule, source, event)
    if is_grp and not rule.mention_sender:
        args = ["chat", "message", "send", "--group", event.conversation_id]
    else:
        args = [
            "chat",
            "message",
            "reply",
            "--conversation-id",
            event.conversation_id,
            "--ref-msg-id",
            event.message_id,
            "--ref-sender",
            event.sender_open_dingtalk_id,
        ]
    args.extend(
        [
            "--text",
            reply_text,
            "--uuid",
            idempotency_uuid(rule.id, event.message_id),
            f"--ai-tag={'true' if rule.ai_tag else 'false'}",
        ]
    )
    if is_grp and rule.mention_sender:
        args.extend(["--at-open-dingtalk-ids", event.sender_open_dingtalk_id])
    args.extend(["--yes", "--timeout", "30", "-f", "json"])
    return args


def extract_sent_message_id(raw_stdout: bytes) -> Optional[str]:
    try:
        value = json.loads(raw_stdout.decode("utf-8", errors="replace"))
    except json.JSONDecodeError:
        return None
    mid = find_field(value, ("message_id", "messageId", "openMessageId", "msgId"))
    if mid:
        mid = mid.strip()
    return mid or None


def _push_unique_name(names: List[str], candidate: Optional[str]) -> None:
    if candidate:
        trimmed = candidate.strip()
        if trimmed and trimmed not in names:
            names.append(trimmed)


def resolve_self_identity(
    runtime: DwsRuntime,
    group_people: Sequence[Dict[str, str]],
) -> SelfIdentity:
    identity = SelfIdentity()
    try:
        proc = run_dws(runtime, ["auth", "status", "-f", "json"], timeout=15.0)
        if proc.returncode == 0:
            value = json.loads(proc.stdout.decode("utf-8", errors="replace"))
            uid = find_field(value, ("user_id", "userId", "staff_id", "staffId"))
            oid = find_field(value, ("open_dingtalk_id", "openDingTalkId", "openDingtalkId"))
            identity.user_id = uid.strip() if uid and uid.strip() else None
            identity.open_dingtalk_id = oid.strip() if oid and oid.strip() else None
            _push_unique_name(
                identity.display_names,
                find_field(value, ("user_name", "userName", "nick", "name", "display_name")),
            )
    except Exception:
        pass

    def _match_from_group() -> None:
        if not identity.user_id:
            return
        for person in group_people:
            if person.get("userId") and person["userId"] == identity.user_id:
                if not identity.open_dingtalk_id and person.get("openDingTalkId", "").strip():
                    identity.open_dingtalk_id = person["openDingTalkId"].strip()
                _push_unique_name(identity.display_names, person.get("name"))
                _push_unique_name(identity.display_names, person.get("nick"))
                _push_unique_name(identity.display_names, person.get("flowerName"))
                break

    _match_from_group()

    if not identity.open_dingtalk_id or not identity.user_id or not identity.display_names:
        try:
            proc = run_dws(runtime, ["contact", "user", "get-self", "--format", "json"], timeout=15.0)
            if proc.returncode == 0:
                value = json.loads(proc.stdout.decode("utf-8", errors="replace"))
                if not identity.user_id:
                    uid = find_field(value, ("user_id", "userId", "staff_id", "staffId"))
                    identity.user_id = uid.strip() if uid and uid.strip() else None
                if not identity.open_dingtalk_id:
                    oid = find_field(value, ("open_dingtalk_id", "openDingTalkId", "openDingtalkId"))
                    identity.open_dingtalk_id = oid.strip() if oid and oid.strip() else None
                _push_unique_name(
                    identity.display_names,
                    find_field(value, ("orgUserName", "userName", "name")),
                )
                _push_unique_name(
                    identity.display_names,
                    find_field(value, ("nick", "flowerName")),
                )
        except Exception:
            pass
    _match_from_group()
    return identity


def self_explicitly_targeted(
    identity: SelfIdentity,
    resolved_people: Sequence[Tuple[str, str, str]],
) -> bool:
    for _, flag, pid in resolved_people:
        if flag == "--open-dingtalk-id" and identity.open_dingtalk_id == pid:
            return True
        if flag == "--user" and identity.user_id == pid:
            return True
    return False


def is_self_event(identity: SelfIdentity, event: MessageEvent) -> bool:
    if identity.open_dingtalk_id and identity.open_dingtalk_id == event.sender_open_dingtalk_id:
        return True
    if identity.user_id and identity.user_id == event.sender_user_id:
        return True
    return False


def matches_own_recent_reply(reply_text: str, event_content: str, mention_sender: bool) -> bool:
    expected = (reply_text or "").strip()
    actual = (event_content or "").strip()
    if not expected or not actual:
        return False
    if actual == expected:
        return True
    if mention_sender and actual.startswith("@") and actual.endswith(expected):
        prefix = actual[: -len(expected)]
        return bool(prefix) and prefix[-1].isspace()
    return False


def reconnect_backoff_seconds(attempt: int) -> int:
    table = {0: 2, 1: 2, 2: 5, 3: 10, 4: 20, 5: 30}
    return table.get(attempt, 60)


def force_stop_process_tree(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    if sys.platform == "win32":
        try:
            subprocess.run(
                ["taskkill.exe", "/PID", str(proc.pid), "/T", "/F"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10.0,
                **subprocess_kwargs(hide_window=True),
            )
        except Exception:
            try:
                proc.kill()
            except OSError:
                pass
    else:
        try:
            proc.terminate()
            proc.wait(timeout=1.0)
        except Exception:
            try:
                proc.kill()
            except OSError:
                pass
    try:
        proc.wait(timeout=2.0)
    except Exception:
        pass


def stop_listener_procs(procs: Sequence[subprocess.Popen]) -> None:
    active = [p for p in procs if p is not None]
    if not active:
        return
    for proc in active:
        try:
            if proc.stdin:
                proc.stdin.close()
        except OSError:
            pass
    deadline = time.monotonic() + 2.5
    while time.monotonic() < deadline:
        if all(proc.poll() is not None for proc in active):
            return
        time.sleep(0.05)
    for proc in active:
        force_stop_process_tree(proc)


NotificationCallback = Callable[[str, str, str, bool, bool], None]
ExitCallback = Callable[[str, str], None]


class RuleWorker:
    """Manages DWS listener subprocesses and auto-reply lifecycle for a single RuleConfig."""

    def __init__(
        self,
        rule: RuleConfig,
        data_dir: Path,
        dws: DwsRuntime,
        *,
        bus_lock: Optional[threading.Lock] = None,
        on_notification: Optional[NotificationCallback] = None,
        on_exit: Optional[ExitCallback] = None,
        startup_verify_seconds: float = 0.35,
    ) -> None:
        self.rule = RuleConfig.from_dict(rule.to_dict())
        self.data_dir = data_dir
        self.dws = dws
        self.bus_lock = bus_lock or threading.Lock()
        self.on_notification = on_notification
        self.on_exit = on_exit
        self.startup_verify_seconds = startup_verify_seconds

        self._stop_event = threading.Event()
        self._signals: queue.Queue = queue.Queue()
        self._thread: Optional[threading.Thread] = None
        self._ready_event = threading.Event()
        self._startup_error: Optional[str] = None
        self._listener_count: int = 0
        self._started_at_mono = time.monotonic()
        self._started_at_ms = int(time.time() * 1000)

    def is_alive(self) -> bool:
        return self._thread is not None and self._thread.is_alive()

    def start(self, timeout: float = 30.0) -> int:
        self._thread = threading.Thread(
            target=self._run,
            name=f"rule-worker-{self.rule.id[:8]}",
            daemon=True,
        )
        self._thread.start()
        if not self._ready_event.wait(timeout=timeout):
            self.stop()
            raise ValueError("等待规则监听就绪超时，请检查网络或 DWS 状态")
        if self._startup_error is not None:
            raise ValueError(self._startup_error)
        return self._listener_count

    def stop(self, timeout: float = 6.0) -> None:
        self._stop_event.set()
        self._signals.put(("stop",))
        if self._thread is not None and self._thread.is_alive():
            self._thread.join(timeout=timeout)

    def _fail_startup(self, error: str) -> None:
        self._startup_error = error
        append_log(self.data_dir, self.rule.id, error)
        self._ready_event.set()

    def _spawn_listener(self, slot_idx: int, generation: int, spec: ListenerSpec) -> subprocess.Popen:
        try:
            proc = subprocess.Popen(
                self.dws.build_argv(spec.args),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=dws_env(),
                **subprocess_kwargs(hide_window=True),
            )
        except OSError as exc:
            raise ValueError(f"启动 {spec.source.label} 监听失败：{exc}") from exc

        def _read_stdout() -> None:
            try:
                assert proc.stdout is not None
                for raw in iter(proc.stdout.readline, b""):
                    line = raw.decode("utf-8", errors="replace").strip()
                    if line:
                        self._signals.put(("event", slot_idx, generation, spec.source, line))
            except Exception as exc:
                self._signals.put(
                    ("diagnostic", slot_idx, generation, spec.source.label, f"读取事件失败：{exc}")
                )
            finally:
                try:
                    if proc.stdout is not None:
                        proc.stdout.close()
                except OSError:
                    pass
                self._signals.put(("closed", slot_idx, generation, spec.source.label))

        def _read_stderr() -> None:
            try:
                assert proc.stderr is not None
                for raw in iter(proc.stderr.readline, b""):
                    line = raw.decode("utf-8", errors="replace").strip()
                    if line:
                        self._signals.put(("diagnostic", slot_idx, generation, spec.source.label, line))
            except Exception:
                pass
            finally:
                try:
                    if proc.stderr is not None:
                        proc.stderr.close()
                except OSError:
                    pass

        threading.Thread(target=_read_stdout, daemon=True).start()
        threading.Thread(target=_read_stderr, daemon=True).start()
        return proc

    def _build_specs(self) -> Tuple[List[ListenerSpec], List[Dict[str, str]], List[Tuple[str, str, str]]]:
        group_people: List[Dict[str, str]] = []
        resolved_people: List[Tuple[str, str, str]] = []
        specs: List[ListenerSpec] = []

        if not self.rule.people:
            seen_group_targets: Set[str] = set()
            for group in self.rule.group_ids:
                flag, target = parse_group(group)
                if flag == "--chat-query":
                    resolved_flag, resolved_target = "--chat-id", resolve_group_name(self.dws, target)
                else:
                    resolved_flag, resolved_target = flag, target
                if resolved_target in seen_group_targets:
                    continue
                seen_group_targets.add(resolved_target)
                source = EventSource(kind="group", target=group, label=f"群 {group}")
                args = [
                    "event",
                    "+listen-im",
                    "--kind",
                    "group",
                    resolved_flag,
                    resolved_target,
                    "--events",
                    "message",
                    "--format",
                    "ndjson",
                ]
                specs.append(ListenerSpec(args=args, source=source))
        else:
            resolved_groups: List[str] = []
            for group in self.rule.group_ids:
                flag, target = parse_group(group)
                cid = resolve_group_name(self.dws, target) if flag == "--chat-query" else target
                resolved_groups.append(cid)
            self.rule.group_ids = resolved_groups

            parsed_people: List[Tuple[str, str, str]] = []
            for person in self.rule.people:
                flag, target = parse_person(person)
                parsed_people.append((person, flag, target))

            if self.rule.group_ids and any(flag == "--user-query" for _, flag, _ in parsed_people):
                group_people = load_group_people(self.dws, self.rule.group_ids)

            seen_person_targets: Set[Tuple[str, str]] = set()
            for person, flag, target in parsed_people:
                if flag == "--user-query" and self.rule.group_ids:
                    for oid in choose_group_person_targets(group_people, target):
                        key = ("--open-dingtalk-id", oid)
                        if key not in seen_person_targets:
                            seen_person_targets.add(key)
                            resolved_people.append((person, "--open-dingtalk-id", oid))
                    continue
                if flag == "--user-query":
                    r_flag, r_target = resolve_person_query(self.dws, target)
                else:
                    r_flag, r_target = flag, target
                key = (r_flag, r_target)
                if key not in seen_person_targets:
                    seen_person_targets.add(key)
                    resolved_people.append((person, r_flag, r_target))

            for person, flag, pid in resolved_people:
                source = EventSource(kind="person", target=person, label=f"人员 {person}")
                args = [
                    "event",
                    "consume",
                    "user_im_message_receive_user",
                    flag,
                    pid,
                    "--flatten",
                    "-f",
                    "ndjson",
                ]
                specs.append(ListenerSpec(args=args, source=source))

        if not specs:
            raise ValueError("未解析到可监听的目标，监听退出")
        return specs, group_people, resolved_people

    def _run(self) -> None:
        exit_reason = "正常停止"
        slots: List[ListenerSlot] = []
        pending_replies: Deque[Tuple[float, EventSource, MessageEvent]] = deque()
        try:
            specs, group_people, resolved_people = self._build_specs()
            compiled_regexes = compile_rule_regexes(self.rule)
        except Exception as exc:
            self._fail_startup(str(exc))
            return

        self_identity = resolve_self_identity(self.dws, group_people)
        ignore_self_messages = not self_explicitly_targeted(self_identity, resolved_people)

        for slot_idx, spec in enumerate(specs):
            try:
                proc = self._spawn_listener(slot_idx, 1, spec)
                slots.append(
                    ListenerSlot(
                        spec=spec,
                        proc=proc,
                        generation=1,
                        connected_at=time.monotonic(),
                    )
                )
            except Exception as exc:
                stop_listener_procs([s.proc for s in slots if s.proc is not None])
                self._fail_startup(str(exc))
                return

        # Startup verification window (catches immediate DWS errors before signaling Ready)
        early_events: Deque[Tuple[int, int, EventSource, str]] = deque()
        last_diagnostics: Dict[int, str] = {}
        verify_deadline = time.monotonic() + self.startup_verify_seconds
        while time.monotonic() < verify_deadline:
            if self._stop_event.is_set():
                stop_listener_procs([s.proc for s in slots if s.proc is not None])
                self._fail_startup("监听启动被取消")
                return
            remain = max(0.01, min(0.05, verify_deadline - time.monotonic()))
            try:
                sig = self._signals.get(timeout=remain)
            except queue.Empty:
                continue
            kind = sig[0]
            if kind == "stop":
                stop_listener_procs([s.proc for s in slots if s.proc is not None])
                self._fail_startup("监听启动被取消")
                return
            if kind == "event":
                early_events.append((sig[1], sig[2], sig[3], sig[4]))
            elif kind == "diagnostic":
                slot_idx, _, label, line = sig[1], sig[2], sig[3], sig[4]
                last_diagnostics[slot_idx] = line
                if self._is_important_diag(line):
                    append_log(self.data_dir, self.rule.id, f"{label}: {preview(line)}")
            elif kind == "closed":
                slot_idx, _, label = sig[1], sig[2], sig[3]
                diag = last_diagnostics.get(slot_idx)
                detail = (
                    f"{label} 监听启动失败：{preview(diag)}"
                    if diag
                    else f"{label} 监听启动后立即退出"
                )
                stop_listener_procs([s.proc for s in slots if s.proc is not None])
                self._fail_startup(detail)
                return

        for slot_idx, slot in enumerate(slots):
            if slot.proc is not None:
                code = slot.proc.poll()
                if code is not None:
                    diag = last_diagnostics.get(slot_idx)
                    detail = (
                        f"{slot.spec.source.label} 监听启动失败：{preview(diag)}"
                        if diag
                        else f"{slot.spec.source.label} 监听启动后立即退出：exit {code}"
                    )
                    stop_listener_procs([s.proc for s in slots if s.proc is not None])
                    self._fail_startup(detail)
                    return

        self._listener_count = len(slots)
        append_log(self.data_dir, self.rule.id, f"已启动 {len(slots)} 个 DWS 事件监听器")
        self._ready_event.set()

        reply_variants = split_reply_variants(self.rule.reply_text)
        last_variant_index: Optional[int] = None
        recent_order: Deque[str] = deque()
        recent_messages: Set[str] = set()
        recent_replies: Deque[Tuple[str, str, float]] = deque()
        last_replies_by_scope: Dict[str, float] = {}
        in_flight_reply: Optional[Tuple[str, str, str]] = None  # (conversation_id, cooldown_key, reply_text)
        freshness = EventFreshnessTracker(self._started_at_ms, self._started_at_mono)

        def record_recent_message(message_id: str) -> bool:
            if message_id in recent_messages:
                return False
            recent_messages.add(message_id)
            recent_order.append(message_id)
            if len(recent_order) > RECENT_MESSAGE_LIMIT:
                oldest = recent_order.popleft()
                recent_messages.discard(oldest)
            return True

        def schedule_reconnect(slot: ListenerSlot, reason: str) -> None:
            if slot.proc is not None:
                try:
                    slot.proc.poll()
                except Exception:
                    pass
                slot.proc = None
            if slot.connected_at is not None and (time.monotonic() - slot.connected_at) >= LISTENER_STABLE_SECONDS:
                slot.consecutive_failures = 0
            slot.connected_at = None
            slot.generation += 1
            slot.consecutive_failures += 1
            delay = reconnect_backoff_seconds(slot.consecutive_failures)
            slot.reconnect_at = time.monotonic() + delay
            if slot.consecutive_failures <= 5 or slot.consecutive_failures % 5 == 0:
                append_log(
                    self.data_dir,
                    self.rule.id,
                    f"{slot.spec.source.label} {reason}，将在 {delay} 秒后自动重连（第 {slot.consecutive_failures} 次）",
                )

        def handle_event(slot_idx: int, generation: int, source: EventSource, line: str) -> None:
            if slot_idx < 0 or slot_idx >= len(slots):
                return
            slot = slots[slot_idx]
            if slot.generation != generation:
                return
            try:
                event = parse_event(line)
            except ValueError as exc:
                append_log(self.data_dir, self.rule.id, f"忽略无法解析的事件：{exc}")
                return

            now_mono = time.monotonic()
            uptime = (now_mono - slot.connected_at) if slot.connected_at is not None else 0.0
            accepted, notice = freshness.evaluate(event.occurred_at_ms, uptime, now_mono)
            if notice:
                append_log(self.data_dir, self.rule.id, notice)
            if not accepted:
                return

            if not record_recent_message(event.message_id):
                return
            if ignore_self_messages and is_self_event(self_identity, event):
                return

            while recent_replies and (now_mono - recent_replies[0][2]) > RECENT_REPLY_TTL_SECONDS:
                recent_replies.popleft()
            is_in_flight_echo = (
                in_flight_reply is not None
                and in_flight_reply[0] == event.conversation_id
                and matches_own_recent_reply(in_flight_reply[2], event.content, self.rule.mention_sender)
            )
            if is_in_flight_echo or any(
                conv == event.conversation_id
                and matches_own_recent_reply(rtext, event.content, self.rule.mention_sender)
                for conv, rtext, _ in recent_replies
            ):
                return

            if not rule_matches_with_context(
                self.rule, source, event, self_identity, compiled_regexes
            ):
                return

            sender_label = event.sender.strip() or event.sender_open_dingtalk_id
            append_log(
                self.data_dir,
                self.rule.id,
                f"命中消息 type={event.event_type} sender={sender_label} content={preview(event.content)}",
            )

            if (self.rule.windows_notify or self.rule.wechat_notify) and self.on_notification:
                title = f"钉钉新消息 · {self.rule.name}"
                body = f"{preview(sender_label)}\n{preview(event.content)}"
                try:
                    self.on_notification(
                        self.rule.id,
                        title,
                        body,
                        self.rule.windows_notify,
                        self.rule.wechat_notify,
                    )
                except Exception as exc:
                    append_log(self.data_dir, self.rule.id, f"通知请求发送失败：{preview(str(exc))}")

            if not reply_variants:
                append_log(self.data_dir, self.rule.id, "自动回复为空，已记录命中但未发送消息")
                return

            scope_key = cooldown_scope_key(self.rule.cooldown_scope, event)
            latest_pending_due: Optional[float] = None
            for due, _, pending_event in reversed(pending_replies):
                if cooldown_scope_key(self.rule.cooldown_scope, pending_event) == scope_key:
                    latest_pending_due = due
                    break
            skip = check_enqueue_cooldown(
                scope_key,
                self.rule.reply_cooldown_minutes,
                self.rule.reply_delay_seconds,
                now_mono,
                last_replies_by_scope,
                in_flight_reply[1] if in_flight_reply is not None else None,
                latest_pending_due,
            )
            if skip is not None:
                reason, remaining = skip
                if reason == "active":
                    rem_secs = max(1, math.ceil(remaining))
                    msg = f"自动回复冷却中（{self.rule.reply_cooldown_minutes} 分钟，剩余约 {rem_secs} 秒），已跳过本次回复"
                elif reason == "in_flight":
                    msg = "自动回复冷却中（同范围已有回复正在发送），已跳过本次回复"
                else:
                    msg = "自动回复冷却中（同范围已有待发送回复），已跳过本次回复"
                append_log(self.data_dir, self.rule.id, msg)
                return

            if self.rule.reply_delay_seconds > 0:
                append_log(
                    self.data_dir,
                    self.rule.id,
                    f"自动回复将在 {self.rule.reply_delay_seconds} 秒后发送",
                )
            pending_replies.append((now_mono + self.rule.reply_delay_seconds, source, event))

        while early_events:
            handle_event(*early_events.popleft())

        should_stop = False
        while not should_stop and not self._stop_event.is_set():
            # Drain due pending replies (one in flight at a time, preserving order)
            while (
                in_flight_reply is None
                and pending_replies
                and pending_replies[0][0] <= time.monotonic()
            ):
                if self._stop_event.is_set():
                    should_stop = True
                    break
                _, source, event = pending_replies.popleft()
                if not rule_in_schedule_now(self.rule):
                    append_log(self.data_dir, self.rule.id, "发送时已超出运行时段，取消自动回复")
                    continue
                scope_key = cooldown_scope_key(self.rule.cooldown_scope, event)
                remaining = reply_cooldown_remaining(
                    last_replies_by_scope.get(scope_key),
                    self.rule.reply_cooldown_minutes,
                    time.monotonic(),
                )
                if remaining is not None:
                    rem_secs = max(1, math.ceil(remaining))
                    append_log(
                        self.data_dir,
                        self.rule.id,
                        f"自动回复冷却中（{self.rule.reply_cooldown_minutes} 分钟，剩余约 {rem_secs} 秒），已跳过本次回复",
                    )
                    continue
                chosen_tpl, last_variant_index = choose_reply_variant(reply_variants, last_variant_index)
                rendered = render_reply_template(chosen_tpl, self.rule, event)
                if not rendered.strip():
                    continue
                in_flight_reply = (event.conversation_id, scope_key, rendered)
                args = reply_command_args(self.rule, event, source, rendered)

                def _send_reply(
                    cmd_args: List[str] = args,
                    conv_id: str = event.conversation_id,
                    c_key: str = scope_key,
                    text: str = rendered,
                ) -> None:
                    sent_id: Optional[str] = None
                    err: Optional[str] = None
                    try:
                        proc = run_dws(self.dws, cmd_args, timeout=40.0)
                        if proc.returncode == 0:
                            sent_id = extract_sent_message_id(proc.stdout)
                        else:
                            err = output_error(proc)
                    except Exception as exc:
                        err = f"执行 DWS 回复失败：{exc}"
                    self._signals.put(("reply_finished", conv_id, c_key, text, sent_id, err))

                threading.Thread(target=_send_reply, daemon=True).start()

            if should_stop or self._stop_event.is_set():
                break

            # Trigger scheduled reconnects
            now_mono = time.monotonic()
            for slot_idx, slot in enumerate(slots):
                if (
                    slot.proc is None
                    and not slot.reconnecting
                    and slot.reconnect_at is not None
                    and slot.reconnect_at <= now_mono
                ):
                    slot.reconnecting = True
                    slot.reconnect_at = None
                    slot.generation += 1
                    gen = slot.generation
                    failures = slot.consecutive_failures
                    spec = slot.spec

                    def _do_reconnect(
                        s_idx: int = slot_idx,
                        s_gen: int = gen,
                        s_fail: int = failures,
                        s_spec: ListenerSpec = spec,
                    ) -> None:
                        if s_fail >= 2 and not dws_authenticated(self.dws):
                            self._signals.put(
                                ("reconnected", s_idx, s_gen, None, "DWS 授权已失效，请重新扫码授权", True)
                            )
                            return
                        try:
                            with self.bus_lock:
                                ensure_personal_event_bus(self.dws)
                        except Exception as exc:
                            self._signals.put(("reconnected", s_idx, s_gen, None, str(exc), False))
                            return
                        try:
                            proc = self._spawn_listener(s_idx, s_gen, s_spec)
                            self._signals.put(("reconnected", s_idx, s_gen, proc, None, False))
                        except Exception as exc:
                            self._signals.put(("reconnected", s_idx, s_gen, None, str(exc), False))

                    threading.Thread(target=_do_reconnect, daemon=True).start()

            wait = 0.5
            now_mono = time.monotonic()
            if in_flight_reply is None and pending_replies:
                wait = min(wait, max(0.01, pending_replies[0][0] - now_mono))
            for slot in slots:
                if slot.reconnect_at is not None:
                    wait = min(wait, max(0.01, slot.reconnect_at - now_mono))

            try:
                sig = self._signals.get(timeout=wait)
            except queue.Empty:
                for slot in slots:
                    if slot.proc is not None:
                        code = slot.proc.poll()
                        if code is not None:
                            schedule_reconnect(slot, f"监听进程退出：exit {code}")
                continue

            kind = sig[0]
            if kind == "stop":
                should_stop = True
            elif kind == "event":
                handle_event(sig[1], sig[2], sig[3], sig[4])
            elif kind == "diagnostic":
                slot_idx, gen, label, line = sig[1], sig[2], sig[3], sig[4]
                if 0 <= slot_idx < len(slots) and slots[slot_idx].generation == gen:
                    if self._is_important_diag(line):
                        append_log(self.data_dir, self.rule.id, f"{label}: {preview(line)}")
            elif kind == "closed":
                slot_idx, gen = sig[1], sig[2]
                if (
                    0 <= slot_idx < len(slots)
                    and slots[slot_idx].generation == gen
                    and not self._stop_event.is_set()
                ):
                    schedule_reconnect(slots[slot_idx], "监听已断开")
            elif kind == "reconnected":
                slot_idx, gen, proc, err, auth_lost = sig[1], sig[2], sig[3], sig[4], sig[5]
                if self._stop_event.is_set() or should_stop:
                    if proc is not None:
                        stop_listener_procs([proc])
                    should_stop = True
                    continue
                if slot_idx < 0 or slot_idx >= len(slots) or slots[slot_idx].generation != gen:
                    if proc is not None:
                        stop_listener_procs([proc])
                    continue
                slot = slots[slot_idx]
                slot.reconnecting = False
                if auth_lost:
                    append_log(
                        self.data_dir,
                        self.rule.id,
                        "DWS 授权已失效，规则自动停止，请重新扫码授权",
                    )
                    exit_reason = "DWS 授权失效"
                    should_stop = True
                    continue
                if proc is not None and err is None:
                    slot.proc = proc
                    slot.connected_at = time.monotonic()
                    append_log(self.data_dir, self.rule.id, f"{slot.spec.source.label} 监听已自动重连")
                else:
                    schedule_reconnect(slot, f"重连失败：{preview(str(err))}")
            elif kind == "reply_finished":
                conv_id, c_key, rtext, sent_id, err = sig[1], sig[2], sig[3], sig[4], sig[5]
                in_flight_reply = None
                if err is None:
                    sent_at = time.monotonic()
                    if self.rule.reply_cooldown_minutes > 0:
                        last_replies_by_scope[c_key] = sent_at
                        if len(last_replies_by_scope) > 256:
                            last_replies_by_scope = {
                                k: v
                                for k, v in last_replies_by_scope.items()
                                if reply_in_cooldown(v, self.rule.reply_cooldown_minutes, sent_at)
                            }
                    if sent_id:
                        record_recent_message(sent_id)
                    recent_replies.append((conv_id, rtext, sent_at))
                    append_log(self.data_dir, self.rule.id, f"自动回复成功：{preview(rtext)}")
                else:
                    append_log(self.data_dir, self.rule.id, f"自动回复失败：{preview(err)}")

        if pending_replies:
            append_log(self.data_dir, self.rule.id, f"已取消 {len(pending_replies)} 条待发送自动回复")
        stop_listener_procs([s.proc for s in slots if s.proc is not None])
        append_log(self.data_dir, self.rule.id, "工作进程已退出")
        if self.on_exit:
            try:
                self.on_exit(self.rule.id, exit_reason)
            except Exception:
                pass

    @staticmethod
    def _is_important_diag(line: str) -> bool:
        low = line.lower()
        return "ready" in low or "error" in low or "失败" in line or "退出" in line
