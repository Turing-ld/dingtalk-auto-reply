use chrono::{DateTime, Local};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

use crate::{
    config::{
        CooldownScope, RuleConfig, TriggerMode, append_log, compile_rule_regexes,
        configured_group_id, load_config, parse_group, parse_person, preview,
        reply_cooldown_remaining, reply_in_cooldown, rule_in_schedule_now, split_reply_variants,
    },
    dws::{
        DwsRuntime, PersonSearchItem, choose_group_person_targets, dws_authenticated, dws_command,
        ensure_personal_event_bus, find_bool_field, find_dws, find_field, load_group_people,
        normalized_key, output_error, resolve_group_name, resolve_person_query, value_text,
    },
};

const RECENT_MESSAGE_LIMIT: usize = 1_000;
const RECENT_REPLY_TTL: Duration = Duration::from_secs(120);
const LISTENER_STABLE_DURATION: Duration = Duration::from_secs(60);
const REPLAY_GUARD_WINDOW: Duration = Duration::from_secs(10);
const CLOCK_SKEW_MATCH_TOLERANCE_MS: u64 = 5_000;
const CLOCK_SKEW_SAFETY_BUFFER_MS: u64 = 2_000;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DesktopNotification {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) windows: bool,
    pub(crate) wechat: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WorkerStdoutMessage {
    Ready { listener_count: usize },
    StartFailed { error: String },
    Notification(DesktopNotification),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceKind {
    Group,
    Person,
}

#[derive(Clone, Debug)]
struct EventSource {
    kind: SourceKind,
    target: String,
    label: String,
}

#[derive(Clone, Debug)]
struct ListenerSpec {
    args: Vec<String>,
    source: EventSource,
}

struct Listener {
    child: Child,
    label: String,
}

struct ListenerSlot {
    spec: ListenerSpec,
    listener: Option<Listener>,
    generation: u64,
    connected_at: Option<Instant>,
    consecutive_failures: u32,
    reconnect_at: Option<Instant>,
    reconnecting: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SelfIdentity {
    open_dingtalk_id: Option<String>,
    user_id: Option<String>,
    display_names: Vec<String>,
}

#[derive(Debug)]
struct EventFreshnessTracker {
    worker_started_at_ms: u64,
    worker_started_at: Instant,
    clock_ahead_ms: Option<u64>,
    skew_candidate: Option<(Instant, u64)>,
    behind_warned: bool,
    history_notice_written: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum FreshnessDecision {
    Accept { notice: Option<String> },
    IgnoreHistory { notice: Option<String> },
}

#[derive(Debug)]
struct MessageEvent {
    event_type: String,
    message_id: String,
    conversation_id: String,
    sender: String,
    sender_open_dingtalk_id: String,
    sender_user_id: String,
    content: String,
    occurred_at_ms: u64,
    ai_tagged: bool,
    is_group: Option<bool>,
    is_at_me: Option<bool>,
    mentioned_ids: Vec<String>,
}

enum WorkerSignal {
    Event(usize, u64, EventSource, String),
    Diagnostic(usize, u64, String, String),
    Closed(usize, u64, String),
    Reconnected {
        slot_idx: usize,
        generation: u64,
        result: Result<Listener, String>,
        auth_lost: bool,
    },
    ReplyFinished {
        conversation_id: String,
        cooldown_key: String,
        reply_text: String,
        sent_message_id: Option<String>,
        result: Result<(), String>,
    },
    Stop,
}

pub(crate) fn parse_worker_stdout_line(
    line: &str,
) -> Result<WorkerStdoutMessage, serde_json::Error> {
    if let Ok(message) = serde_json::from_str::<WorkerStdoutMessage>(line) {
        return Ok(message);
    }
    serde_json::from_str::<DesktopNotification>(line).map(WorkerStdoutMessage::Notification)
}

fn spawn_listener(
    dws: &DwsRuntime,
    slot_idx: usize,
    generation: u64,
    args: &[String],
    source: EventSource,
    sender: mpsc::Sender<WorkerSignal>,
) -> Result<Listener, String> {
    let mut command = dws_command(dws);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 {} 监听失败：{error}", source.label))?;
    let stdout = child.stdout.take().ok_or("无法读取 DWS 事件输出")?;
    let stderr = child.stderr.take().ok_or("无法读取 DWS 诊断输出")?;
    let label = source.label.clone();
    let event_sender = sender.clone();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) if !line.trim().is_empty() => {
                    if event_sender
                        .send(WorkerSignal::Event(
                            slot_idx,
                            generation,
                            source.clone(),
                            line,
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = event_sender.send(WorkerSignal::Diagnostic(
                        slot_idx,
                        generation,
                        source.label.clone(),
                        format!("读取事件失败：{error}"),
                    ));
                    break;
                }
            }
        }
        let _ = event_sender.send(WorkerSignal::Closed(slot_idx, generation, source.label));
    });
    let diagnostic_sender = sender;
    let diagnostic_label = label.clone();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                let _ = diagnostic_sender.send(WorkerSignal::Diagnostic(
                    slot_idx,
                    generation,
                    diagnostic_label.clone(),
                    line,
                ));
            }
        }
    });
    Ok(Listener { child, label })
}

fn nested_payload(mut value: Value) -> Value {
    if let Some(data) = value.get("data").and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str(data)
    {
        value = parsed;
    }
    value
}

fn detect_is_group(value: &Value, event_type: &str) -> Option<bool> {
    if event_type.to_ascii_lowercase().contains("group") {
        return Some(true);
    }
    if let Some(flag) = find_bool_field(
        value,
        &["is_group", "isGroup", "is_group_chat", "isGroupChat"],
    ) {
        return Some(flag);
    }
    if let Some(flag) = find_bool_field(
        value,
        &["is_single_chat", "isSingleChat", "is_direct", "isDirect"],
    ) {
        return Some(!flag);
    }
    if let Some(kind) = find_field(
        value,
        &[
            "conversation_type",
            "conversationType",
            "chat_type",
            "chatType",
            "conversation_scene",
            "conversationScene",
        ],
    ) {
        match kind.trim().to_ascii_lowercase().as_str() {
            "2" | "group" | "group_chat" | "groupchat" => return Some(true),
            "1" | "single" | "single_chat" | "singlechat" | "private" | "direct" | "o2o"
            | "p2p" | "dm" => return Some(false),
            _ => {}
        }
    }
    if find_field(
        value,
        &[
            "group_name",
            "groupName",
            "conversation_title",
            "conversationTitle",
        ],
    )
    .is_some_and(|title| !title.trim().is_empty())
    {
        return Some(true);
    }
    None
}

fn normalize_epoch_ms(raw: u64) -> u64 {
    if (1_000_000_000..100_000_000_000).contains(&raw) {
        raw.saturating_mul(1_000)
    } else {
        raw
    }
}

fn has_ai_marker(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            let key = normalized_key(key);
            ((key == "clawtype" || key == "agentproduct")
                && value_text(value).is_some_and(|text| !text.trim().is_empty()))
                || (key == "aitag" && value.as_bool() == Some(true))
                || has_ai_marker(value)
        }),
        Value::Array(values) => values.iter().any(has_ai_marker),
        _ => false,
    }
}

fn collect_mentioned_ids(value: &Value) -> Vec<String> {
    const MENTION_KEYS: &[&str] = &[
        "atusers",
        "atopenDingtalkids",
        "atuserids",
        "mentions",
        "atlist",
    ];
    let wanted: HashSet<String> = MENTION_KEYS.iter().map(|key| normalized_key(key)).collect();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();

    fn push_id(ids: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            ids.push(trimmed.to_owned());
        }
    }

    fn extract_item(item: &Value, ids: &mut Vec<String>, seen: &mut HashSet<String>) {
        match item {
            Value::String(text) => push_id(ids, seen, text),
            Value::Object(map) => {
                for (key, val) in map {
                    let norm = normalized_key(key);
                    if matches!(
                        norm.as_str(),
                        "opendingtalkid" | "dingtalkid" | "userid" | "staffid" | "id"
                    ) && let Some(text) = value_text(val)
                    {
                        push_id(ids, seen, &text);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk(
        value: &Value,
        wanted: &HashSet<String>,
        ids: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) {
        match value {
            Value::Object(map) => {
                for (key, val) in map {
                    if wanted.contains(&normalized_key(key)) {
                        match val {
                            Value::Array(items) => {
                                for item in items {
                                    extract_item(item, ids, seen);
                                }
                            }
                            Value::String(text) => {
                                for part in text.split([',', ';']) {
                                    push_id(ids, seen, part);
                                }
                            }
                            _ => extract_item(val, ids, seen),
                        }
                    } else {
                        walk(val, wanted, ids, seen);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, wanted, ids, seen);
                }
            }
            _ => {}
        }
    }

    walk(value, &wanted, &mut ids, &mut seen);
    ids
}

fn parse_event(line: &str) -> Result<MessageEvent, String> {
    let value: Value = serde_json::from_str(line).map_err(|error| format!("无效 JSON：{error}"))?;
    let value = nested_payload(value);
    let raw_occurred_at = find_field(&value, &["event_time", "eventTime"])
        .or_else(|| find_field(&value, &["timestamp", "create_at", "createAt"]))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("事件缺少有效的 event_time 或 timestamp")?;
    let occurred_at_ms = normalize_epoch_ms(raw_occurred_at);
    let event_type = find_field(&value, &["type", "event_type", "eventType"]).unwrap_or_default();
    let is_group = detect_is_group(&value, &event_type);
    let is_at_me = find_bool_field(
        &value,
        &[
            "is_at_me",
            "isAtMe",
            "at_me",
            "atMe",
            "is_mentioned",
            "isMentioned",
        ],
    );
    let mentioned_ids = collect_mentioned_ids(&value);
    let event = MessageEvent {
        event_type,
        message_id: find_field(
            &value,
            &["message_id", "messageId", "openMessageId", "msgId"],
        )
        .unwrap_or_default(),
        conversation_id: find_field(
            &value,
            &["conversation_id", "conversationId", "openConversationId"],
        )
        .unwrap_or_default(),
        sender: find_field(&value, &["sender", "senderName"]).unwrap_or_default(),
        sender_open_dingtalk_id: find_field(
            &value,
            &[
                "sender_open_dingtalk_id",
                "senderOpenDingTalkId",
                "senderOpenDingtalkId",
            ],
        )
        .unwrap_or_default(),
        sender_user_id: find_field(
            &value,
            &[
                "sender_user_id",
                "senderUserId",
                "sender_staff_id",
                "senderStaffId",
            ],
        )
        .unwrap_or_default(),
        content: find_field(&value, &["content", "text", "messageContent"]).unwrap_or_default(),
        occurred_at_ms,
        ai_tagged: has_ai_marker(&value),
        is_group,
        is_at_me,
        mentioned_ids,
    };
    if event.message_id.is_empty()
        || event.conversation_id.is_empty()
        || event.sender_open_dingtalk_id.is_empty()
    {
        return Err("事件缺少 message_id、conversation_id 或 sender_open_dingtalk_id".into());
    }
    Ok(event)
}

#[cfg(test)]
fn is_new_event(event: &MessageEvent, worker_started_at_ms: u64) -> bool {
    event.occurred_at_ms >= worker_started_at_ms
}

impl EventFreshnessTracker {
    fn new(worker_started_at_ms: u64, worker_started_at: Instant) -> Self {
        Self {
            worker_started_at_ms,
            worker_started_at,
            clock_ahead_ms: None,
            skew_candidate: None,
            behind_warned: false,
            history_notice_written: false,
        }
    }

    fn evaluate(
        &mut self,
        event_time_ms: u64,
        listener_uptime: Duration,
        now: Instant,
    ) -> FreshnessDecision {
        let elapsed_ms = now
            .saturating_duration_since(self.worker_started_at)
            .as_millis() as u64;
        let local_now_ms = self.worker_started_at_ms.saturating_add(elapsed_ms);
        let effective_start_ms = match self.clock_ahead_ms {
            Some(ahead) => self
                .worker_started_at_ms
                .saturating_sub(ahead.saturating_add(CLOCK_SKEW_SAFETY_BUFFER_MS)),
            None => self.worker_started_at_ms,
        };

        if event_time_ms >= effective_start_ms {
            let notice = if !self.behind_warned
                && event_time_ms > local_now_ms.saturating_add(15_000)
            {
                self.behind_warned = true;
                Some(format!(
                    "检测到本机时间比钉钉服务器慢约 {} 秒，建议同步系统时间以避免误处理历史消息",
                    event_time_ms.saturating_sub(local_now_ms) / 1_000
                ))
            } else {
                None
            };
            return FreshnessDecision::Accept { notice };
        }

        let lag_ms = local_now_ms.saturating_sub(event_time_ms);
        if self.clock_ahead_ms.is_none() && listener_uptime >= REPLAY_GUARD_WINDOW {
            if let Some((prev_at, prev_lag)) = self.skew_candidate
                && now.saturating_duration_since(prev_at) >= Duration::from_secs(1)
                && prev_lag.abs_diff(lag_ms) <= CLOCK_SKEW_MATCH_TOLERANCE_MS
            {
                self.clock_ahead_ms = Some(lag_ms);
                self.skew_candidate = None;
                let calibrated_start = self
                    .worker_started_at_ms
                    .saturating_sub(lag_ms.saturating_add(CLOCK_SKEW_SAFETY_BUFFER_MS));
                if event_time_ms >= calibrated_start {
                    return FreshnessDecision::Accept {
                        notice: Some(format!(
                            "检测到本机时间比钉钉服务器快约 {} 秒，已自动校正历史消息过滤基线",
                            lag_ms / 1_000
                        )),
                    };
                }
            }
            self.skew_candidate = Some((now, lag_ms));
            return FreshnessDecision::IgnoreHistory {
                notice: Some(format!(
                    "已忽略时间戳早于启动时间的消息（差值约 {} 秒）；若这是刚收到的新消息，请校准本机系统时间",
                    lag_ms / 1_000
                )),
            };
        }

        let notice = if !self.history_notice_written {
            self.history_notice_written = true;
            Some("已忽略规则启动前的历史消息".into())
        } else {
            None
        };
        FreshnessDecision::IgnoreHistory { notice }
    }
}

fn content_mentions_name(content: &str, name: &str) -> bool {
    let needle = format!("@{}", name.trim()).to_lowercase();
    if needle.len() <= 1 {
        return false;
    }
    let haystack = content.to_lowercase();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(&needle) {
        let end = start + offset + needle.len();
        let next_char = haystack[end..].chars().next();
        if next_char.is_none_or(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | '.' | ':' | ';' | '!' | '?' | '，' | '。' | '：' | '；' | '！' | '？'
                )
        }) {
            return true;
        }
        start = end;
    }
    false
}

fn event_mentions_self(event: &MessageEvent, self_identity: &SelfIdentity) -> bool {
    if event.is_at_me == Some(true) {
        return true;
    }
    if event.mentioned_ids.iter().any(|id| {
        self_identity
            .open_dingtalk_id
            .as_deref()
            .is_some_and(|self_id| !self_id.is_empty() && self_id == id)
            || self_identity
                .user_id
                .as_deref()
                .is_some_and(|self_id| !self_id.is_empty() && self_id == id)
    }) {
        return true;
    }
    if event.is_at_me == Some(false) {
        return false;
    }
    self_identity
        .display_names
        .iter()
        .any(|name| content_mentions_name(&event.content, name))
}

fn content_matches_exclude(content: &str, exclude_keywords: &[String]) -> bool {
    if exclude_keywords.is_empty() {
        return false;
    }
    let lower = content.to_lowercase();
    exclude_keywords
        .iter()
        .any(|word| lower.contains(&word.to_lowercase()))
}

fn content_matches_triggers(
    content: &str,
    triggers: &[String],
    mode: TriggerMode,
    compiled_regexes: &[Regex],
) -> bool {
    if triggers.is_empty() {
        return true;
    }
    match mode {
        TriggerMode::Any => {
            let lower = content.to_lowercase();
            triggers
                .iter()
                .any(|trigger| lower.contains(&trigger.to_lowercase()))
        }
        TriggerMode::All => {
            let lower = content.to_lowercase();
            triggers
                .iter()
                .all(|trigger| lower.contains(&trigger.to_lowercase()))
        }
        TriggerMode::Regex => compiled_regexes.iter().any(|re| re.is_match(content)),
    }
}

fn rule_matches_with_context(
    rule: &RuleConfig,
    source: &EventSource,
    event: &MessageEvent,
    self_identity: &SelfIdentity,
    compiled_regexes: &[Regex],
) -> bool {
    if event.ai_tagged || event.content.is_empty() {
        return false;
    }
    match source.kind {
        SourceKind::Group => {
            if !rule.group_ids.contains(&source.target) {
                return false;
            }
        }
        SourceKind::Person => {
            if !rule.people.contains(&source.target) {
                return false;
            }
            if !rule.group_ids.is_empty()
                && !rule
                    .group_ids
                    .iter()
                    .filter_map(|group| configured_group_id(group))
                    .any(|group| group == event.conversation_id)
            {
                return false;
            }
        }
    }
    if rule.only_at_me
        && event_is_group(rule, source, event)
        && !event_mentions_self(event, self_identity)
    {
        return false;
    }
    if content_matches_exclude(&event.content, &rule.exclude_keywords) {
        return false;
    }
    content_matches_triggers(
        &event.content,
        &rule.triggers,
        rule.trigger_mode,
        compiled_regexes,
    )
}

#[cfg(test)]
fn rule_matches(rule: &RuleConfig, source: &EventSource, event: &MessageEvent) -> bool {
    let compiled = compile_rule_regexes(rule).unwrap_or_default();
    rule_matches_with_context(rule, source, event, &SelfIdentity::default(), &compiled)
}

struct InFlightReply {
    conversation_id: String,
    cooldown_key: String,
    reply_text: String,
}

#[derive(Debug, PartialEq, Eq)]
enum CooldownSkipReason {
    Active(Duration),
    InFlight,
    Pending,
}

fn cooldown_remaining_secs(remaining: Duration) -> u64 {
    remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0))
        .max(1)
}

fn check_enqueue_cooldown(
    scope_key: &str,
    cooldown_minutes: u64,
    delay_seconds: u64,
    now: Instant,
    last_replies_by_scope: &HashMap<String, Instant>,
    in_flight_scope: Option<&str>,
    latest_pending_due: Option<Instant>,
) -> Option<CooldownSkipReason> {
    if cooldown_minutes == 0 {
        return None;
    }
    if let Some(remaining) = reply_cooldown_remaining(
        last_replies_by_scope.get(scope_key).copied(),
        cooldown_minutes,
        now,
    ) {
        return Some(CooldownSkipReason::Active(remaining));
    }
    let cooldown = Duration::from_secs(cooldown_minutes.saturating_mul(60));
    let new_due = now + Duration::from_secs(delay_seconds);
    if in_flight_scope == Some(scope_key) && new_due < now + cooldown {
        return Some(CooldownSkipReason::InFlight);
    }
    if let Some(pending_due) = latest_pending_due
        && new_due < pending_due + cooldown
    {
        return Some(CooldownSkipReason::Pending);
    }
    None
}

fn cooldown_scope_key(scope: CooldownScope, event: &MessageEvent) -> String {
    match scope {
        CooldownScope::Rule => "__rule__".to_owned(),
        CooldownScope::Conversation => event.conversation_id.trim().to_owned(),
        CooldownScope::Sender => event.sender_open_dingtalk_id.trim().to_owned(),
    }
}

fn choose_reply_variant<'a>(variants: &'a [String], last_index: &mut Option<usize>) -> &'a str {
    if variants.len() <= 1 {
        *last_index = (!variants.is_empty()).then_some(0);
        return variants.first().map(String::as_str).unwrap_or("");
    }
    let bytes = Uuid::new_v4();
    let seed = usize::from(bytes.as_bytes()[0]) | (usize::from(bytes.as_bytes()[1]) << 8);
    let idx = if let Some(prev) = (*last_index).filter(|&i| i < variants.len()) {
        let pick = seed % (variants.len() - 1);
        if pick >= prev { pick + 1 } else { pick }
    } else {
        seed % variants.len()
    };
    *last_index = Some(idx);
    &variants[idx]
}

fn render_reply_template(
    template: &str,
    rule: &RuleConfig,
    event: &MessageEvent,
    now: &DateTime<Local>,
) -> String {
    let sender = if event.sender.trim().is_empty() {
        event.sender_open_dingtalk_id.as_str()
    } else {
        event.sender.trim()
    };
    let content_preview = preview(&event.content);
    let time_str = now.format("%H:%M").to_string();
    let date_str = now.format("%Y-%m-%d").to_string();
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(pos) = rest.find('{') {
        rendered.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if let Some(after) = tail.strip_prefix("{sender}") {
            rendered.push_str(sender);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{content}") {
            rendered.push_str(&content_preview);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{time}") {
            rendered.push_str(&time_str);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{date}") {
            rendered.push_str(&date_str);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{rule}") {
            rendered.push_str(&rule.name);
            rest = after;
        } else {
            rendered.push('{');
            rest = &tail[1..];
        }
    }
    rendered.push_str(rest);
    rendered
}

fn event_is_group(rule: &RuleConfig, source: &EventSource, event: &MessageEvent) -> bool {
    if let Some(is_group) = event.is_group {
        return is_group;
    }
    source.kind == SourceKind::Group || !rule.group_ids.is_empty()
}

fn reply_command_with_text(
    dws: &DwsRuntime,
    rule: &RuleConfig,
    event: &MessageEvent,
    source: &EventSource,
    reply_text: &str,
) -> Command {
    let is_group = event_is_group(rule, source, event);
    let mut command = dws_command(dws);
    if is_group && !rule.mention_sender {
        command
            .args(["chat", "message", "send"])
            .arg("--group")
            .arg(&event.conversation_id);
    } else {
        command
            .args(["chat", "message", "reply"])
            .arg("--conversation-id")
            .arg(&event.conversation_id)
            .arg("--ref-msg-id")
            .arg(&event.message_id)
            .arg("--ref-sender")
            .arg(&event.sender_open_dingtalk_id);
    }
    command
        .arg("--text")
        .arg(reply_text)
        .arg("--uuid")
        .arg(idempotency_uuid(&rule.id, &event.message_id))
        .arg(format!("--ai-tag={}", rule.ai_tag));
    if is_group && rule.mention_sender {
        command
            .arg("--at-open-dingtalk-ids")
            .arg(&event.sender_open_dingtalk_id);
    }
    command.args(["--yes", "--timeout", "30", "-f", "json"]);
    command
}

#[cfg(test)]
fn reply_command(
    dws: &DwsRuntime,
    rule: &RuleConfig,
    event: &MessageEvent,
    source: &EventSource,
) -> Command {
    reply_command_with_text(dws, rule, event, source, &rule.reply_text)
}

fn extract_sent_message_id(stdout: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    find_field(
        &value,
        &["message_id", "messageId", "openMessageId", "msgId"],
    )
    .map(|id| id.trim().to_owned())
    .filter(|id| !id.is_empty())
}

fn reply_message(
    dws: &DwsRuntime,
    rule: &RuleConfig,
    event: &MessageEvent,
    source: &EventSource,
    reply_text: &str,
) -> Result<Option<String>, String> {
    let output = reply_command_with_text(dws, rule, event, source, reply_text)
        .output()
        .map_err(|error| format!("执行 DWS 回复失败：{error}"))?;
    if output.status.success() {
        Ok(extract_sent_message_id(&output.stdout))
    } else {
        Err(output_error(&output))
    }
}

fn push_unique_name(names: &mut Vec<String>, candidate: Option<String>) {
    if let Some(raw) = candidate {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !names.iter().any(|existing| existing == trimmed) {
            names.push(trimmed.to_owned());
        }
    }
}

fn resolve_self_identity(runtime: &DwsRuntime, group_people: &[PersonSearchItem]) -> SelfIdentity {
    let mut identity = SelfIdentity::default();
    if let Ok(output) = dws_command(runtime)
        .args(["auth", "status", "-f", "json"])
        .output()
        && output.status.success()
        && let Ok(value) = serde_json::from_slice::<Value>(&output.stdout)
    {
        identity.user_id = find_field(&value, &["user_id", "userId", "staff_id", "staffId"])
            .filter(|id| !id.trim().is_empty());
        identity.open_dingtalk_id = find_field(
            &value,
            &["open_dingtalk_id", "openDingTalkId", "openDingtalkId"],
        )
        .filter(|id| !id.trim().is_empty());
        push_unique_name(
            &mut identity.display_names,
            find_field(
                &value,
                &["user_name", "userName", "nick", "name", "display_name"],
            ),
        );
    }

    let match_from_group = |identity: &mut SelfIdentity| {
        if let Some(user_id) = identity.user_id.as_deref()
            && let Some(person) = group_people
                .iter()
                .find(|person| !person.user_id.is_empty() && person.user_id == user_id)
        {
            if identity.open_dingtalk_id.is_none() && !person.open_ding_talk_id.trim().is_empty() {
                identity.open_dingtalk_id = Some(person.open_ding_talk_id.trim().to_owned());
            }
            push_unique_name(&mut identity.display_names, Some(person.name.clone()));
            push_unique_name(&mut identity.display_names, Some(person.nick.clone()));
            push_unique_name(&mut identity.display_names, person.flower_name.clone());
        }
    };
    match_from_group(&mut identity);

    if (identity.open_dingtalk_id.is_none()
        || identity.user_id.is_none()
        || identity.display_names.is_empty())
        && let Ok(output) = dws_command(runtime)
            .args(["contact", "user", "get-self", "--format", "json"])
            .output()
        && output.status.success()
        && let Ok(value) = serde_json::from_slice::<Value>(&output.stdout)
    {
        if identity.user_id.is_none() {
            identity.user_id = find_field(&value, &["user_id", "userId", "staff_id", "staffId"])
                .filter(|id| !id.trim().is_empty());
        }
        if identity.open_dingtalk_id.is_none() {
            identity.open_dingtalk_id = find_field(
                &value,
                &["open_dingtalk_id", "openDingTalkId", "openDingtalkId"],
            )
            .filter(|id| !id.trim().is_empty());
        }
        push_unique_name(
            &mut identity.display_names,
            find_field(&value, &["orgUserName", "userName", "name"]),
        );
        push_unique_name(
            &mut identity.display_names,
            find_field(&value, &["nick", "flowerName"]),
        );
    }
    match_from_group(&mut identity);
    identity
}

fn self_explicitly_targeted(
    identity: &SelfIdentity,
    resolved_people: &[(String, &'static str, String)],
) -> bool {
    resolved_people.iter().any(|(_, flag, id)| {
        (*flag == "--open-dingtalk-id"
            && identity
                .open_dingtalk_id
                .as_deref()
                .is_some_and(|self_id| self_id == id))
            || (*flag == "--user"
                && identity
                    .user_id
                    .as_deref()
                    .is_some_and(|self_id| self_id == id))
    })
}

fn is_self_event(identity: &SelfIdentity, event: &MessageEvent) -> bool {
    identity
        .open_dingtalk_id
        .as_deref()
        .is_some_and(|self_id| !self_id.is_empty() && self_id == event.sender_open_dingtalk_id)
        || identity
            .user_id
            .as_deref()
            .is_some_and(|self_id| !self_id.is_empty() && self_id == event.sender_user_id)
}

fn matches_own_recent_reply(reply_text: &str, event_content: &str, mention_sender: bool) -> bool {
    let expected = reply_text.trim();
    let actual = event_content.trim();
    if expected.is_empty() || actual.is_empty() {
        return false;
    }
    if actual == expected {
        return true;
    }
    if mention_sender
        && actual.starts_with('@')
        && let Some(prefix) = actual.strip_suffix(expected)
    {
        return prefix.chars().last().is_some_and(char::is_whitespace);
    }
    false
}

fn record_recent_message(
    recent_order: &mut VecDeque<String>,
    recent_messages: &mut HashSet<String>,
    message_id: String,
) -> bool {
    if !recent_messages.insert(message_id.clone()) {
        return false;
    }
    recent_order.push_back(message_id);
    if recent_order.len() > RECENT_MESSAGE_LIMIT
        && let Some(oldest) = recent_order.pop_front()
    {
        recent_messages.remove(&oldest);
    }
    true
}

fn reconnect_backoff(attempt: u32) -> Duration {
    let seconds = match attempt {
        0 | 1 => 2,
        2 => 5,
        3 => 10,
        4 => 20,
        5 => 30,
        _ => 60,
    };
    Duration::from_secs(seconds)
}

fn emit_worker_stdout(message: &WorkerStdoutMessage) -> Result<(), String> {
    let line = serde_json::to_string(message).map_err(|error| error.to_string())?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}").map_err(|error| error.to_string())?;
    stdout.flush().map_err(|error| error.to_string())
}

fn fail_worker_startup(data_dir: &Path, rule_id: &str, error: String) {
    append_log(data_dir, rule_id, &error);
    let _ = emit_worker_stdout(&WorkerStdoutMessage::StartFailed { error });
}

fn notification_for(rule: &RuleConfig, event: &MessageEvent) -> DesktopNotification {
    let sender = if event.sender.trim().is_empty() {
        &event.sender_open_dingtalk_id
    } else {
        &event.sender
    };
    DesktopNotification {
        title: format!("钉钉新消息 · {}", rule.name),
        body: format!("{}\n{}", preview(sender), preview(&event.content)),
        windows: rule.windows_notify,
        wechat: rule.wechat_notify,
    }
}

fn idempotency_uuid(rule_id: &str, event_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"dingtalk-auto-reply:idempotency:v1:");
    hasher.update(rule_id.as_bytes());
    hasher.update(b":");
    hasher.update(event_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

fn stop_listeners(listeners: &mut [Listener]) {
    for listener in listeners.iter_mut() {
        drop(listener.child.stdin.take());
    }
    for _ in 0..50 {
        let running = listeners
            .iter_mut()
            .any(|listener| matches!(listener.child.try_wait(), Ok(None)));
        if !running {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    for listener in listeners {
        if matches!(listener.child.try_wait(), Ok(None) | Err(_)) {
            let _ = listener.child.kill();
        }
        let _ = listener.child.wait();
    }
}

fn stop_listener_slots(slots: &mut [ListenerSlot]) {
    let mut active: Vec<Listener> = slots
        .iter_mut()
        .filter_map(|slot| slot.listener.take())
        .collect();
    if !active.is_empty() {
        stop_listeners(&mut active);
    }
}

fn schedule_slot_reconnect(
    slot: &mut ListenerSlot,
    data_dir: &Path,
    rule_id: &str,
    reason: &str,
) {
    if let Some(mut listener) = slot.listener.take() {
        let _ = listener.child.wait();
    }
    if slot
        .connected_at
        .is_some_and(|at| at.elapsed() >= LISTENER_STABLE_DURATION)
    {
        slot.consecutive_failures = 0;
    }
    slot.connected_at = None;
    slot.generation = slot.generation.wrapping_add(1);
    slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
    let delay = reconnect_backoff(slot.consecutive_failures);
    slot.reconnect_at = Some(Instant::now() + delay);
    if slot.consecutive_failures <= 5 || slot.consecutive_failures.is_multiple_of(5) {
        append_log(
            data_dir,
            rule_id,
            &format!(
                "{} {reason}，将在 {} 秒后自动重连（第 {} 次）",
                slot.spec.source.label,
                delay.as_secs(),
                slot.consecutive_failures
            ),
        );
    }
}

pub fn run_worker(rule_id: &str, data_directory: &str) {
    let worker_started_at = Instant::now();
    let worker_started_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let data_dir = PathBuf::from(data_directory);
    let config = match load_config(&data_dir) {
        Ok(config) => config,
        Err(error) => {
            fail_worker_startup(&data_dir, rule_id, error);
            return;
        }
    };
    let Some(mut rule) = config.rules.into_iter().find(|rule| rule.id == rule_id) else {
        fail_worker_startup(&data_dir, rule_id, "规则不存在，监听退出".into());
        return;
    };
    let Some(dws) = find_dws(&data_dir) else {
        fail_worker_startup(&data_dir, rule_id, "未找到 DWS，监听退出".into());
        return;
    };
    let (sender, receiver) = mpsc::channel();
    let stop_sender = sender.clone();
    let stop_requested = Arc::new(AtomicBool::new(false));
    let stop_flag = stop_requested.clone();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        stop_flag.store(true, Ordering::Release);
        let _ = stop_sender.send(WorkerSignal::Stop);
    });

    let mut group_people: Vec<PersonSearchItem> = Vec::new();
    let mut resolved_people: Vec<(String, &'static str, String)> = Vec::new();
    let mut specs: Vec<ListenerSpec> = Vec::new();

    if rule.people.is_empty() {
        let mut seen_group_targets = HashSet::new();
        for group in &rule.group_ids {
            let (flag, target) = match parse_group(group) {
                Ok(value) => value,
                Err(error) => {
                    fail_worker_startup(&data_dir, rule_id, error);
                    return;
                }
            };
            let (resolved_flag, resolved_target) = if flag == "--chat-query" {
                match resolve_group_name(&dws, &target) {
                    Ok(chat_id) => ("--chat-id", chat_id),
                    Err(error) => {
                        fail_worker_startup(&data_dir, rule_id, error);
                        return;
                    }
                }
            } else {
                (flag, target)
            };
            if !seen_group_targets.insert(resolved_target.clone()) {
                continue;
            }
            let source = EventSource {
                kind: SourceKind::Group,
                target: group.clone(),
                label: format!("群 {group}"),
            };
            let args = vec![
                "event".to_string(),
                "+listen-im".to_string(),
                "--kind".to_string(),
                "group".to_string(),
                resolved_flag.to_string(),
                resolved_target,
                "--events".to_string(),
                "message".to_string(),
                "--format".to_string(),
                "ndjson".to_string(),
            ];
            specs.push(ListenerSpec { args, source });
        }
    } else {
        let mut resolved_groups = Vec::with_capacity(rule.group_ids.len());
        for group in &rule.group_ids {
            let (flag, target) = match parse_group(group) {
                Ok(value) => value,
                Err(error) => {
                    fail_worker_startup(&data_dir, rule_id, error);
                    return;
                }
            };
            let target = if flag == "--chat-query" {
                match resolve_group_name(&dws, &target) {
                    Ok(value) => value,
                    Err(error) => {
                        fail_worker_startup(&data_dir, rule_id, error);
                        return;
                    }
                }
            } else {
                target
            };
            resolved_groups.push(target);
        }
        rule.group_ids = resolved_groups;

        let mut parsed_people = Vec::with_capacity(rule.people.len());
        for person in &rule.people {
            match parse_person(person) {
                Ok((flag, target)) => parsed_people.push((person.clone(), flag, target)),
                Err(error) => {
                    fail_worker_startup(&data_dir, rule_id, error);
                    return;
                }
            }
        }
        if !rule.group_ids.is_empty()
            && parsed_people
                .iter()
                .any(|(_, flag, _)| *flag == "--user-query")
        {
            match load_group_people(&dws, &rule.group_ids) {
                Ok(people) => group_people = people,
                Err(error) => {
                    fail_worker_startup(&data_dir, rule_id, error);
                    return;
                }
            }
        }

        let mut seen_person_targets = HashSet::new();
        for (person, flag, target) in parsed_people {
            if flag == "--user-query" && !rule.group_ids.is_empty() {
                match choose_group_person_targets(&group_people, &target) {
                    Ok(targets) => {
                        for target in targets {
                            if seen_person_targets.insert(("--open-dingtalk-id", target.clone())) {
                                resolved_people.push((person.clone(), "--open-dingtalk-id", target));
                            }
                        }
                    }
                    Err(error) => {
                        fail_worker_startup(&data_dir, rule_id, error);
                        return;
                    }
                }
                continue;
            }
            let (flag, target) = if flag == "--user-query" {
                match resolve_person_query(&dws, &target) {
                    Ok(value) => value,
                    Err(error) => {
                        fail_worker_startup(&data_dir, rule_id, error);
                        return;
                    }
                }
            } else {
                (flag, target)
            };
            if seen_person_targets.insert((flag, target.clone())) {
                resolved_people.push((person, flag, target));
            }
        }

        for (person, flag, id) in &resolved_people {
            let source = EventSource {
                kind: SourceKind::Person,
                target: person.clone(),
                label: format!("人员 {person}"),
            };
            let args = vec![
                "event".to_string(),
                "consume".to_string(),
                "user_im_message_receive_user".to_string(),
                (*flag).to_string(),
                id.clone(),
                "--flatten".to_string(),
                "-f".to_string(),
                "ndjson".to_string(),
            ];
            specs.push(ListenerSpec { args, source });
        }
    }

    if specs.is_empty() {
        fail_worker_startup(&data_dir, rule_id, "未解析到可监听的目标，监听退出".into());
        return;
    }

    let compiled_regexes = match compile_rule_regexes(&rule) {
        Ok(regexes) => regexes,
        Err(error) => {
            fail_worker_startup(&data_dir, rule_id, error);
            return;
        }
    };

    let self_identity = resolve_self_identity(&dws, &group_people);
    let ignore_self_messages = !self_explicitly_targeted(&self_identity, &resolved_people);

    let mut slots = Vec::with_capacity(specs.len());
    for (slot_idx, spec) in specs.into_iter().enumerate() {
        match spawn_listener(
            &dws,
            slot_idx,
            1,
            &spec.args,
            spec.source.clone(),
            sender.clone(),
        ) {
            Ok(listener) => slots.push(ListenerSlot {
                spec,
                listener: Some(listener),
                generation: 1,
                connected_at: Some(Instant::now()),
                consecutive_failures: 0,
                reconnect_at: None,
                reconnecting: false,
            }),
            Err(error) => {
                stop_listener_slots(&mut slots);
                fail_worker_startup(&data_dir, rule_id, error);
                return;
            }
        }
    }

    let mut early_events: VecDeque<(usize, u64, EventSource, String)> = VecDeque::new();
    let mut last_diagnostics: HashMap<usize, String> = HashMap::new();
    let startup_verify_deadline = Instant::now() + Duration::from_millis(350);
    while Instant::now() < startup_verify_deadline {
        if stop_requested.load(Ordering::Acquire) {
            stop_listener_slots(&mut slots);
            return;
        }
        let remain = startup_verify_deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remain.min(Duration::from_millis(50))) {
            Ok(WorkerSignal::Stop) => {
                stop_listener_slots(&mut slots);
                return;
            }
            Ok(WorkerSignal::Event(slot_idx, generation, source, line)) => {
                early_events.push_back((slot_idx, generation, source, line));
            }
            Ok(WorkerSignal::Diagnostic(slot_idx, _, label, line)) => {
                last_diagnostics.insert(slot_idx, line.clone());
                let important = line.contains("ready")
                    || line.to_lowercase().contains("error")
                    || line.contains("失败")
                    || line.contains("退出");
                if important {
                    append_log(&data_dir, rule_id, &format!("{label}: {}", preview(&line)));
                }
            }
            Ok(WorkerSignal::Closed(slot_idx, _, label)) => {
                let detail = last_diagnostics
                    .get(&slot_idx)
                    .map(|line| format!("{label} 监听启动失败：{}", preview(line)))
                    .unwrap_or_else(|| format!("{label} 监听启动后立即退出"));
                stop_listener_slots(&mut slots);
                fail_worker_startup(&data_dir, rule_id, detail);
                return;
            }
            Ok(WorkerSignal::Reconnected { .. } | WorkerSignal::ReplyFinished { .. }) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_listener_slots(&mut slots);
                fail_worker_startup(&data_dir, rule_id, "事件通道意外关闭，监听退出".into());
                return;
            }
        }
    }
    for (slot_idx, slot) in slots.iter_mut().enumerate() {
        if let Some(listener) = slot.listener.as_mut()
            && let Ok(Some(status)) = listener.child.try_wait()
        {
            let detail = last_diagnostics
                .get(&slot_idx)
                .map(|line| format!("{} 监听启动失败：{}", listener.label, preview(line)))
                .unwrap_or_else(|| format!("{} 监听启动后立即退出：{status}", listener.label));
            stop_listener_slots(&mut slots);
            fail_worker_startup(&data_dir, rule_id, detail);
            return;
        }
    }

    append_log(
        &data_dir,
        rule_id,
        &format!("已启动 {} 个 DWS 事件监听器", slots.len()),
    );
    let _ = emit_worker_stdout(&WorkerStdoutMessage::Ready {
        listener_count: slots.len(),
    });

    let reply_variants = split_reply_variants(&rule.reply_text);
    let mut last_variant_index: Option<usize> = None;

    let mut recent_order = VecDeque::new();
    let mut recent_messages = HashSet::new();
    let mut recent_replies: VecDeque<(String, String, Instant)> = VecDeque::new();
    let mut last_replies_by_scope: HashMap<String, Instant> = HashMap::new();
    let mut in_flight_reply: Option<InFlightReply> = None;
    // ponytail: one ordered queue is enough because every message uses the rule's fixed delay.
    let mut pending_replies: VecDeque<(Instant, EventSource, MessageEvent)> = VecDeque::new();
    let worker_bus_start = Arc::new(Mutex::new(()));
    let mut freshness = EventFreshnessTracker::new(worker_started_at_ms, worker_started_at);
    let mut should_stop = false;

    let handle_event = |slot_idx: usize,
                        generation: u64,
                        source: EventSource,
                        line: String,
                        slots: &[ListenerSlot],
                        freshness: &mut EventFreshnessTracker,
                        recent_order: &mut VecDeque<String>,
                        recent_messages: &mut HashSet<String>,
                        recent_replies: &mut VecDeque<(String, String, Instant)>,
                        in_flight_reply: Option<&InFlightReply>,
                        last_replies_by_scope: &HashMap<String, Instant>,
                        pending_replies: &mut VecDeque<(Instant, EventSource, MessageEvent)>| {
        let Some(slot) = slots.get(slot_idx) else {
            return;
        };
        if slot.generation != generation {
            return;
        }
        let event = match parse_event(&line) {
            Ok(event) => event,
            Err(error) => {
                append_log(&data_dir, rule_id, &format!("忽略无法解析的事件：{error}"));
                return;
            }
        };
        let listener_uptime = slot
            .connected_at
            .map(|connected| connected.elapsed())
            .unwrap_or_default();
        match freshness.evaluate(event.occurred_at_ms, listener_uptime, Instant::now()) {
            FreshnessDecision::Accept { notice } => {
                if let Some(notice) = notice {
                    append_log(&data_dir, rule_id, &notice);
                }
            }
            FreshnessDecision::IgnoreHistory { notice } => {
                if let Some(notice) = notice {
                    append_log(&data_dir, rule_id, &notice);
                }
                return;
            }
        }
        if !record_recent_message(recent_order, recent_messages, event.message_id.clone()) {
            return;
        }
        if ignore_self_messages && is_self_event(&self_identity, &event) {
            return;
        }
        recent_replies.retain(|(_, _, sent)| sent.elapsed() <= RECENT_REPLY_TTL);
        let is_own_recent_reply = in_flight_reply.is_some_and(|flight| {
            flight.conversation_id == event.conversation_id
                && matches_own_recent_reply(&flight.reply_text, &event.content, rule.mention_sender)
        }) || recent_replies.iter().any(|(conversation, text, _)| {
            conversation == &event.conversation_id
                && matches_own_recent_reply(text, &event.content, rule.mention_sender)
        });
        if is_own_recent_reply
            || !rule_matches_with_context(&rule, &source, &event, &self_identity, &compiled_regexes)
        {
            return;
        }
        append_log(
            &data_dir,
            rule_id,
            &format!(
                "命中消息 type={} sender={} content={}",
                event.event_type,
                if event.sender.is_empty() {
                    &event.sender_open_dingtalk_id
                } else {
                    &event.sender
                },
                preview(&event.content)
            ),
        );
        let notification = notification_for(&rule, &event);
        if (rule.windows_notify || rule.wechat_notify)
            && let Err(error) = emit_worker_stdout(&WorkerStdoutMessage::Notification(notification))
        {
            append_log(&data_dir, rule_id, &format!("通知请求发送失败：{error}"));
        }
        if reply_variants.is_empty() {
            append_log(&data_dir, rule_id, "自动回复为空，已记录命中但未发送消息");
            return;
        }
        let now = Instant::now();
        let scope_key = cooldown_scope_key(rule.cooldown_scope, &event);
        let latest_pending_due = pending_replies
            .iter()
            .rev()
            .find(|(_, _, pending_event)| {
                cooldown_scope_key(rule.cooldown_scope, pending_event) == scope_key
            })
            .map(|(due, _, _)| *due);
        if let Some(reason) = check_enqueue_cooldown(
            &scope_key,
            rule.reply_cooldown_minutes,
            rule.reply_delay_seconds,
            now,
            last_replies_by_scope,
            in_flight_reply.map(|flight| flight.cooldown_key.as_str()),
            latest_pending_due,
        ) {
            let log_msg = match reason {
                CooldownSkipReason::Active(remaining) => format!(
                    "自动回复冷却中（{} 分钟，剩余约 {} 秒），已跳过本次回复",
                    rule.reply_cooldown_minutes,
                    cooldown_remaining_secs(remaining)
                ),
                CooldownSkipReason::InFlight => {
                    "自动回复冷却中（同范围已有回复正在发送），已跳过本次回复".to_owned()
                }
                CooldownSkipReason::Pending => {
                    "自动回复冷却中（同范围已有待发送回复），已跳过本次回复".to_owned()
                }
            };
            append_log(&data_dir, rule_id, &log_msg);
            return;
        }
        if rule.reply_delay_seconds > 0 {
            append_log(
                &data_dir,
                rule_id,
                &format!("自动回复将在 {} 秒后发送", rule.reply_delay_seconds),
            );
        }
        pending_replies.push_back((
            now + Duration::from_secs(rule.reply_delay_seconds),
            source,
            event,
        ));
    };

    while let Some((slot_idx, generation, source, line)) = early_events.pop_front() {
        handle_event(
            slot_idx,
            generation,
            source,
            line,
            &slots,
            &mut freshness,
            &mut recent_order,
            &mut recent_messages,
            &mut recent_replies,
            in_flight_reply.as_ref(),
            &last_replies_by_scope,
            &mut pending_replies,
        );
    }

    while !should_stop {
        if stop_requested.load(Ordering::Acquire) {
            break;
        }
        while in_flight_reply.is_none()
            && pending_replies
                .front()
                .is_some_and(|(due, _, _)| *due <= Instant::now())
        {
            if stop_requested.load(Ordering::Acquire) {
                should_stop = true;
                break;
            }
            let (_, source, event) = pending_replies.pop_front().expect("已检查待发送队列");
            if !rule_in_schedule_now(&rule) {
                append_log(&data_dir, rule_id, "发送时已超出运行时段，取消自动回复");
                continue;
            }
            let scope_key = cooldown_scope_key(rule.cooldown_scope, &event);
            if let Some(remaining) = reply_cooldown_remaining(
                last_replies_by_scope.get(&scope_key).copied(),
                rule.reply_cooldown_minutes,
                Instant::now(),
            ) {
                append_log(
                    &data_dir,
                    rule_id,
                    &format!(
                        "自动回复冷却中（{} 分钟，剩余约 {} 秒），已跳过本次回复",
                        rule.reply_cooldown_minutes,
                        cooldown_remaining_secs(remaining)
                    ),
                );
                continue;
            }
            let chosen_template = choose_reply_variant(&reply_variants, &mut last_variant_index);
            let rendered_text = render_reply_template(chosen_template, &rule, &event, &Local::now());
            if rendered_text.trim().is_empty() {
                continue;
            }
            in_flight_reply = Some(InFlightReply {
                conversation_id: event.conversation_id.clone(),
                cooldown_key: scope_key.clone(),
                reply_text: rendered_text.clone(),
            });
            let reply_dws = dws.clone();
            let reply_rule = rule.clone();
            let reply_sender = sender.clone();
            thread::spawn(move || {
                let conversation_id = event.conversation_id.clone();
                let outcome =
                    reply_message(&reply_dws, &reply_rule, &event, &source, &rendered_text);
                let (sent_message_id, result) = match outcome {
                    Ok(sent_id) => (sent_id, Ok(())),
                    Err(error) => (None, Err(error)),
                };
                let _ = reply_sender.send(WorkerSignal::ReplyFinished {
                    conversation_id,
                    cooldown_key: scope_key,
                    reply_text: rendered_text,
                    sent_message_id,
                    result,
                });
            });
        }
        if should_stop {
            break;
        }

        let now = Instant::now();
        for (slot_idx, slot) in slots.iter_mut().enumerate() {
            if slot.listener.is_none()
                && !slot.reconnecting
                && slot.reconnect_at.is_some_and(|at| at <= now)
            {
                slot.reconnecting = true;
                slot.reconnect_at = None;
                slot.generation = slot.generation.wrapping_add(1);
                let generation = slot.generation;
                let failures = slot.consecutive_failures;
                let spec = slot.spec.clone();
                let reconnect_dws = dws.clone();
                let reconnect_sender = sender.clone();
                let reconnect_bus_lock = Arc::clone(&worker_bus_start);
                thread::spawn(move || {
                    if failures >= 2 && !dws_authenticated(&reconnect_dws) {
                        let _ = reconnect_sender.send(WorkerSignal::Reconnected {
                            slot_idx,
                            generation,
                            result: Err("DWS 授权已失效，请重新扫码授权".into()),
                            auth_lost: true,
                        });
                        return;
                    }
                    let bus_result = {
                        let _guard = reconnect_bus_lock.lock();
                        ensure_personal_event_bus(&reconnect_dws)
                    };
                    if let Err(error) = bus_result {
                        let _ = reconnect_sender.send(WorkerSignal::Reconnected {
                            slot_idx,
                            generation,
                            result: Err(error),
                            auth_lost: false,
                        });
                        return;
                    }
                    let result = spawn_listener(
                        &reconnect_dws,
                        slot_idx,
                        generation,
                        &spec.args,
                        spec.source,
                        reconnect_sender.clone(),
                    );
                    let _ = reconnect_sender.send(WorkerSignal::Reconnected {
                        slot_idx,
                        generation,
                        result,
                        auth_lost: false,
                    });
                });
            }
        }

        let mut wait = Duration::from_millis(500);
        if in_flight_reply.is_none()
            && let Some((due, _, _)) = pending_replies.front()
        {
            wait = wait.min(due.saturating_duration_since(Instant::now()));
        }
        for slot in &slots {
            if let Some(reconnect_at) = slot.reconnect_at {
                wait = wait.min(reconnect_at.saturating_duration_since(Instant::now()));
            }
        }

        match receiver.recv_timeout(wait) {
            Ok(WorkerSignal::Stop) => should_stop = true,
            Ok(WorkerSignal::Closed(slot_idx, generation, _label)) => {
                if let Some(slot) = slots.get_mut(slot_idx)
                    && slot.generation == generation
                    && !stop_requested.load(Ordering::Acquire)
                {
                    schedule_slot_reconnect(slot, &data_dir, rule_id, "监听已断开");
                }
            }
            Ok(WorkerSignal::Reconnected {
                slot_idx,
                generation,
                result,
                auth_lost,
            }) => {
                if stop_requested.load(Ordering::Acquire) || should_stop {
                    if let Ok(mut listener) = result {
                        stop_listeners(std::slice::from_mut(&mut listener));
                    }
                    should_stop = true;
                    continue;
                }
                let Some(slot) = slots.get_mut(slot_idx) else {
                    if let Ok(mut listener) = result {
                        stop_listeners(std::slice::from_mut(&mut listener));
                    }
                    continue;
                };
                if slot.generation != generation {
                    if let Ok(mut listener) = result {
                        stop_listeners(std::slice::from_mut(&mut listener));
                    }
                    continue;
                }
                slot.reconnecting = false;
                if auth_lost {
                    append_log(
                        &data_dir,
                        rule_id,
                        "DWS 授权已失效，规则自动停止，请重新扫码授权",
                    );
                    should_stop = true;
                    continue;
                }
                match result {
                    Ok(listener) => {
                        slot.listener = Some(listener);
                        slot.connected_at = Some(Instant::now());
                        append_log(
                            &data_dir,
                            rule_id,
                            &format!("{} 监听已自动重连", slot.spec.source.label),
                        );
                    }
                    Err(error) => {
                        schedule_slot_reconnect(
                            slot,
                            &data_dir,
                            rule_id,
                            &format!("重连失败：{}", preview(&error)),
                        );
                    }
                }
            }
            Ok(WorkerSignal::ReplyFinished {
                conversation_id,
                cooldown_key,
                reply_text,
                sent_message_id,
                result,
            }) => {
                in_flight_reply = None;
                match result {
                    Ok(()) => {
                        let sent_at = Instant::now();
                        if rule.reply_cooldown_minutes > 0 {
                            last_replies_by_scope.insert(cooldown_key, sent_at);
                            if last_replies_by_scope.len() > 256 {
                                last_replies_by_scope.retain(|_, sent| {
                                    reply_in_cooldown(
                                        Some(*sent),
                                        rule.reply_cooldown_minutes,
                                        sent_at,
                                    )
                                });
                            }
                        }
                        if let Some(msg_id) = sent_message_id {
                            record_recent_message(&mut recent_order, &mut recent_messages, msg_id);
                        }
                        let summary = preview(&reply_text);
                        recent_replies.push_back((conversation_id, reply_text, sent_at));
                        append_log(&data_dir, rule_id, &format!("自动回复成功：{summary}"));
                    }
                    Err(error) => append_log(
                        &data_dir,
                        rule_id,
                        &format!("自动回复失败：{}", preview(&error)),
                    ),
                }
            }
            Ok(WorkerSignal::Diagnostic(slot_idx, generation, label, line)) => {
                if slots
                    .get(slot_idx)
                    .is_some_and(|slot| slot.generation == generation)
                {
                    let important = line.contains("ready")
                        || line.to_lowercase().contains("error")
                        || line.contains("失败")
                        || line.contains("退出");
                    if important {
                        append_log(&data_dir, rule_id, &format!("{label}: {}", preview(&line)));
                    }
                }
            }
            Ok(WorkerSignal::Event(slot_idx, generation, source, line)) => {
                handle_event(
                    slot_idx,
                    generation,
                    source,
                    line,
                    &slots,
                    &mut freshness,
                    &mut recent_order,
                    &mut recent_messages,
                    &mut recent_replies,
                    in_flight_reply.as_ref(),
                    &last_replies_by_scope,
                    &mut pending_replies,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for slot in &mut slots {
                    if let Some(listener) = slot.listener.as_mut()
                        && let Ok(Some(status)) = listener.child.try_wait()
                    {
                        schedule_slot_reconnect(
                            slot,
                            &data_dir,
                            rule_id,
                            &format!("监听进程退出：{status}"),
                        );
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => should_stop = true,
        }
        if should_stop || stop_requested.load(Ordering::Acquire) {
            should_stop = true;
        }
    }
    if !pending_replies.is_empty() {
        append_log(
            &data_dir,
            rule_id,
            &format!("已取消 {} 条待发送自动回复", pending_replies.len()),
        );
    }
    stop_listener_slots(&mut slots);
    append_log(&data_dir, rule_id, "工作进程已退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{compile_trigger_regex, sample_rule};

    #[test]
    fn parses_flattened_dws_event() {
        let event = parse_event(
            r#"{"type":"user_im_message_receive_group","event_id":"evt-1","message_id":"msg-1","conversation_id":"cid-test","sender":"张三","sender_open_dingtalk_id":"Di-test","content":"请报价","event_time":1000}"#,
        )
        .unwrap();
        assert_eq!(event.message_id, "msg-1");
        assert_eq!(event.sender, "张三");
        assert_eq!(event.content, "请报价");
        assert!(is_new_event(&event, 1000));
        assert!(!is_new_event(&event, 1001));
    }

    #[test]
    fn reply_command_uses_configured_text_and_switches() {
        let mut rule = sample_rule();
        rule.reply_text = "自动回复".into();
        rule.ai_tag = false;
        rule.mention_sender = true;
        let event = MessageEvent {
            event_type: "user_im_message_receive_group".into(),
            message_id: "msg".into(),
            conversation_id: "cid".into(),
            sender: "张三".into(),
            sender_open_dingtalk_id: "Di-test".into(),
            sender_user_id: String::new(),
            content: "消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
            is_group: Some(true),
            is_at_me: None,
            mentioned_ids: Vec::new(),
        };
        let dws = DwsRuntime {
            program: "dws.exe".into(),
            script: None,
            display_path: "dws.exe".into(),
        };
        let group = EventSource {
            kind: SourceKind::Group,
            target: "cid".into(),
            label: String::new(),
        };
        let args = |rule: &RuleConfig| {
            reply_command(&dws, rule, &event, &group)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        let enabled = args(&rule);
        let text = enabled.iter().position(|arg| arg == "--text").unwrap();
        let mention = enabled
            .iter()
            .position(|arg| arg == "--at-open-dingtalk-ids")
            .unwrap();
        assert_eq!(enabled[text + 1], "自动回复");
        assert!(!enabled.iter().any(|arg| arg == "@-"));
        assert!(
            enabled
                .windows(3)
                .any(|args| args == ["chat", "message", "reply"])
        );
        assert!(enabled.iter().any(|arg| arg == "--ai-tag=false"));
        assert_eq!(enabled[mention + 1], "Di-test");

        rule.ai_tag = true;
        rule.mention_sender = false;
        let disabled = args(&rule);
        assert!(
            disabled
                .windows(3)
                .any(|args| args == ["chat", "message", "send"])
        );
        assert!(disabled.windows(2).any(|args| args == ["--group", "cid"]));
        assert!(disabled.iter().any(|arg| arg == "--ai-tag=true"));
        assert!(!disabled.iter().any(|arg| arg == "--at-open-dingtalk-ids"));
        assert!(!disabled.iter().any(|arg| arg == "--ref-msg-id"));
    }

    #[test]
    fn notification_uses_sender_id_as_fallback() {
        let event = MessageEvent {
            event_type: String::new(),
            message_id: "msg".into(),
            conversation_id: "cid".into(),
            sender: String::new(),
            sender_open_dingtalk_id: "Di-test".into(),
            sender_user_id: String::new(),
            content: "新消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
            is_group: None,
            is_at_me: None,
            mentioned_ids: Vec::new(),
        };
        let notification = notification_for(&sample_rule(), &event);
        assert_eq!(notification.body, "Di-test\n新消息");
    }

    #[test]
    fn named_group_listener_matches_its_resolved_conversation() {
        let mut rule = sample_rule();
        rule.group_ids = vec!["name:项目冲刺".into()];
        rule.people.clear();
        rule.triggers.clear();
        let source = EventSource {
            kind: SourceKind::Group,
            target: "name:项目冲刺".into(),
            label: String::new(),
        };
        let event = MessageEvent {
            event_type: "user_im_message_receive_group".into(),
            message_id: "msg-1".into(),
            conversation_id: "cid-resolved".into(),
            sender: "张三".into(),
            sender_open_dingtalk_id: "Di-test".into(),
            sender_user_id: String::new(),
            content: "任意消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
            is_group: Some(true),
            is_at_me: None,
            mentioned_ids: Vec::new(),
        };
        assert!(rule_matches(&rule, &source, &event));
    }

    #[test]
    fn group_person_and_trigger_must_all_match() {
        let rule = sample_rule();
        let source = EventSource {
            kind: SourceKind::Person,
            target: "open:Di-test".into(),
            label: String::new(),
        };
        let matching = MessageEvent {
            event_type: "user_im_message_receive_user".into(),
            message_id: "msg-1".into(),
            conversation_id: "cid-test".into(),
            sender: "张三".into(),
            sender_open_dingtalk_id: "Di-test".into(),
            sender_user_id: String::new(),
            content: "URGENT：请报价".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
            is_group: Some(true),
            is_at_me: None,
            mentioned_ids: Vec::new(),
        };
        assert!(rule_matches(&rule, &source, &matching));
        let mut wrong_group = matching;
        wrong_group.conversation_id = "cid-other".into();
        assert!(!rule_matches(&rule, &source, &wrong_group));
    }

    #[test]
    fn ai_tagged_messages_are_ignored() {
        let mut value = serde_json::json!({
            "message_id": "msg-1",
            "conversation_id": "cid-test",
            "sender_open_dingtalk_id": "Di-test",
            "content": "报价",
            "clawType": "openClaw"
        });
        assert!(has_ai_marker(&value));
        value.as_object_mut().unwrap().remove("clawType");
        assert!(!has_ai_marker(&value));
    }

    #[test]
    fn idempotency_key_is_a_stable_sha256_uuid() {
        let first = idempotency_uuid("rule-1", "event-1");
        assert_eq!(first, idempotency_uuid("rule-1", "event-1"));
        assert_ne!(first, idempotency_uuid("rule-1", "event-2"));
        assert_ne!(first, idempotency_uuid("rule-2", "event-1"));
        let parsed = Uuid::parse_str(&first).unwrap();
        assert_eq!(parsed.get_version_num(), 8);
    }

    #[test]
    fn person_only_rule_uses_event_conversation_type_for_group_reply() {
        let mut person_rule = sample_rule();
        person_rule.group_ids.clear();
        person_rule.mention_sender = false;
        let source = EventSource {
            kind: SourceKind::Person,
            target: "open:Di-test".into(),
            label: String::new(),
        };
        let dws = DwsRuntime {
            program: "dws.exe".into(),
            script: None,
            display_path: "dws.exe".into(),
        };

        let group_event = parse_event(
            r#"{"type":"user_im_message_receive_user","message_id":"m1","conversation_id":"cid-g","conversation_type":2,"sender":"张三","sender_open_dingtalk_id":"Di-test","content":"报价","event_time":1700000000000}"#,
        )
        .unwrap();
        assert_eq!(group_event.is_group, Some(true));
        let group_args: Vec<String> = reply_command(&dws, &person_rule, &group_event, &source)
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(group_args.windows(3).any(|w| w == ["chat", "message", "send"]));
        assert!(!group_args.iter().any(|arg| arg == "--at-open-dingtalk-ids"));

        person_rule.mention_sender = true;
        let mention_args: Vec<String> = reply_command(&dws, &person_rule, &group_event, &source)
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            mention_args
                .windows(3)
                .any(|w| w == ["chat", "message", "reply"])
        );
        assert!(
            mention_args
                .windows(2)
                .any(|w| w == ["--at-open-dingtalk-ids", "Di-test"])
        );

        let dm_event = parse_event(
            r#"{"type":"user_im_message_receive_user","message_id":"m2","conversation_id":"cid-dm","chatType":"single","sender":"张三","sender_open_dingtalk_id":"Di-test","content":"报价","event_time":1700000000000}"#,
        )
        .unwrap();
        assert_eq!(dm_event.is_group, Some(false));
        let dm_args: Vec<String> = reply_command(&dws, &person_rule, &dm_event, &source)
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(dm_args.windows(3).any(|w| w == ["chat", "message", "reply"]));
        assert!(!dm_args.iter().any(|arg| arg == "--at-open-dingtalk-ids"));
    }

    #[test]
    fn freshness_tracker_calibrates_fast_local_clock_and_normalizes_seconds() {
        let secs_event = parse_event(
            r#"{"type":"user_im_message_receive_group","message_id":"m1","conversation_id":"cid","sender_open_dingtalk_id":"Di-1","content":"hi","timestamp":1700000000}"#,
        )
        .unwrap();
        assert_eq!(secs_event.occurred_at_ms, 1_700_000_000_000);

        let start_instant = Instant::now();
        let server_start_ms = 1_700_000_000_000_u64;
        let local_start_ms = server_start_ms + 600_000;
        let mut tracker = EventFreshnessTracker::new(local_start_ms, start_instant);

        assert!(matches!(
            tracker.evaluate(
                server_start_ms - 1_800_000,
                Duration::from_secs(2),
                start_instant + Duration::from_secs(2)
            ),
            FreshnessDecision::IgnoreHistory { notice: Some(_) }
        ));

        let t1 = start_instant + Duration::from_secs(12);
        assert!(matches!(
            tracker.evaluate(server_start_ms + 12_000, Duration::from_secs(12), t1),
            FreshnessDecision::IgnoreHistory { notice: Some(msg) } if msg.contains("校准本机系统时间")
        ));

        let t2 = start_instant + Duration::from_secs(20);
        assert!(matches!(
            tracker.evaluate(server_start_ms + 20_000, Duration::from_secs(20), t2),
            FreshnessDecision::Accept { notice: Some(msg) } if msg.contains("已自动校正")
        ));

        let t3 = start_instant + Duration::from_secs(25);
        assert!(matches!(
            tracker.evaluate(server_start_ms - 1_800_000, Duration::from_secs(25), t3),
            FreshnessDecision::IgnoreHistory { .. }
        ));
    }

    #[test]
    fn self_loop_defense_handles_self_identity_sent_id_and_at_mention_echo() {
        assert_eq!(
            extract_sent_message_id(br#"{"result":{"openMessageId":"msg-sent-99"}}"#).as_deref(),
            Some("msg-sent-99")
        );
        assert!(matches_own_recent_reply("收到", "收到", false));
        assert!(matches_own_recent_reply("收到", "@张三 收到", true));
        assert!(!matches_own_recent_reply("收到", "@张三 请回复收到", true));
        assert!(!matches_own_recent_reply("收到", "@张三 收到", false));

        let self_id = SelfIdentity {
            open_dingtalk_id: Some("Di-self".into()),
            user_id: Some("u-self".into()),
            display_names: Vec::new(),
        };
        assert!(!self_explicitly_targeted(&self_id, &[]));
        assert!(self_explicitly_targeted(
            &self_id,
            &[("name:我自己".into(), "--open-dingtalk-id", "Di-self".into())]
        ));

        let self_event = parse_event(
            r#"{"type":"user_im_message_receive_group","message_id":"m1","conversation_id":"cid","sender_open_dingtalk_id":"Di-self","content":"报价","event_time":1700000000000}"#,
        )
        .unwrap();
        assert!(is_self_event(&self_id, &self_event));
    }

    #[test]
    fn worker_stdout_protocol_and_reconnect_backoff() {
        let ready = serde_json::to_string(&WorkerStdoutMessage::Ready { listener_count: 2 }).unwrap();
        assert!(matches!(
            parse_worker_stdout_line(&ready).unwrap(),
            WorkerStdoutMessage::Ready { listener_count: 2 }
        ));

        let failed = serde_json::to_string(&WorkerStdoutMessage::StartFailed {
            error: "未找到群".into(),
        })
        .unwrap();
        assert!(matches!(
            parse_worker_stdout_line(&failed).unwrap(),
            WorkerStdoutMessage::StartFailed { error } if error == "未找到群"
        ));

        let legacy = r#"{"title":"t","body":"b","windows":true,"wechat":false}"#;
        assert!(matches!(
            parse_worker_stdout_line(legacy).unwrap(),
            WorkerStdoutMessage::Notification(n) if n.title == "t" && n.windows
        ));

        assert_eq!(reconnect_backoff(1), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(5));
        assert_eq!(reconnect_backoff(6), Duration::from_secs(60));
        assert_eq!(reconnect_backoff(100), Duration::from_secs(60));
    }

    #[test]
    fn trigger_modes_excludes_and_only_at_me_matching() {
        let mut r = sample_rule();
        r.people.clear();
        r.group_ids = vec!["cid-g".into()];
        r.triggers = vec!["报价".into(), "紧急".into()];
        r.trigger_mode = TriggerMode::All;
        r.exclude_keywords = vec!["已报价".into(), "不用回".into()];
        let source = EventSource {
            kind: SourceKind::Group,
            target: "cid-g".into(),
            label: String::new(),
        };
        let mk_event = |json: &str| parse_event(json).unwrap();

        let partial = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"1","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"请报价","event_time":1700000000000}"#,
        );
        assert!(!rule_matches(&r, &source, &partial));

        let both = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"2","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"紧急，请尽快报价","event_time":1700000000000}"#,
        );
        assert!(rule_matches(&r, &source, &both));

        let excluded = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"3","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"紧急：已报价，不用回","event_time":1700000000000}"#,
        );
        assert!(!rule_matches(&r, &source, &excluded));

        r.trigger_mode = TriggerMode::Regex;
        r.triggers = vec![r"订单\s*#\d{4,}".into()];
        let regex_hit = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"4","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"查下 订单 #20261 状态","event_time":1700000000000}"#,
        );
        let regex_miss = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"5","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"查下订单状态","event_time":1700000000000}"#,
        );
        assert!(rule_matches(&r, &source, &regex_hit));
        assert!(!rule_matches(&r, &source, &regex_miss));
        assert!(compile_trigger_regex("[invalid").is_err());

        r.triggers.clear();
        r.trigger_mode = TriggerMode::Any;
        r.only_at_me = true;
        let self_id = SelfIdentity {
            open_dingtalk_id: Some("Di-me".into()),
            user_id: Some("u-me".into()),
            display_names: vec!["王小明".into()],
        };
        let not_mentioned = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"6","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"大家好","event_time":1700000000000}"#,
        );
        assert!(!rule_matches_with_context(
            &r,
            &source,
            &not_mentioned,
            &self_id,
            &[]
        ));

        let mentioned_by_id = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"7","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","atUsers":[{"openDingTalkId":"Di-me"}],"content":"看下这个","event_time":1700000000000}"#,
        );
        assert!(rule_matches_with_context(
            &r,
            &source,
            &mentioned_by_id,
            &self_id,
            &[]
        ));

        let mentioned_by_text = mk_event(
            r#"{"type":"user_im_message_receive_group","message_id":"8","conversation_id":"cid-g","sender_open_dingtalk_id":"Di-1","content":"@王小明 请确认","event_time":1700000000000}"#,
        );
        assert!(rule_matches_with_context(
            &r,
            &source,
            &mentioned_by_text,
            &self_id,
            &[]
        ));
    }

    #[test]
    fn cooldown_scope_templates_and_random_reply_variants() {
        let mut r = sample_rule();
        r.name = "售后值班".into();
        let event = parse_event(
            r#"{"type":"user_im_message_receive_group","message_id":"m1","conversation_id":"cid-A","sender":"李四","sender_open_dingtalk_id":"Di-lisi","content":"请问发货了吗","event_time":1700000000000}"#,
        )
        .unwrap();
        assert_eq!(cooldown_scope_key(CooldownScope::Rule, &event), "__rule__");
        assert_eq!(
            cooldown_scope_key(CooldownScope::Conversation, &event),
            "cid-A"
        );
        assert_eq!(
            cooldown_scope_key(CooldownScope::Sender, &event),
            "Di-lisi"
        );

        let variants = split_reply_variants(
            "你好 {sender}，收到：{content}\n---\n{sender} 您好，[{rule}] 已收到（{date} {time}）",
        );
        assert_eq!(variants.len(), 2);
        let mut last = None;
        let first = choose_reply_variant(&variants, &mut last);
        let second = choose_reply_variant(&variants, &mut last);
        assert_ne!(first, second);

        let now = Local::now();
        let rendered = render_reply_template(&variants[0], &r, &event, &now);
        assert_eq!(rendered, "你好 李四，收到：请问发货了吗");
        let rendered_second = render_reply_template(&variants[1], &r, &event, &now);
        assert!(rendered_second.contains("李四"));
        assert!(rendered_second.contains("售后值班"));
        assert!(rendered_second.contains(&now.format("%Y-%m-%d").to_string()));

        // Single-pass template rendering does not expand tokens inside incoming message content
        let mut injected = event;
        injected.content = "请查收 {rule} 与 {time}".into();
        let safe_rendered = render_reply_template("收到：{content}", &r, &injected, &now);
        assert_eq!(safe_rendered, "收到：请查收 {rule} 与 {time}");

        // Cooldown burst protection covers active window, in-flight, and pending replies in same scope
        let t0 = Instant::now();
        let mut last_map = HashMap::new();
        assert_eq!(
            check_enqueue_cooldown("cid-A", 0, 10, t0, &last_map, Some("cid-A"), Some(t0 + Duration::from_secs(10))),
            None
        );
        assert_eq!(
            check_enqueue_cooldown("cid-A", 3, 10, t0 + Duration::from_secs(2), &last_map, None, Some(t0 + Duration::from_secs(10))),
            Some(CooldownSkipReason::Pending)
        );
        assert_eq!(
            check_enqueue_cooldown("cid-B", 3, 10, t0 + Duration::from_secs(2), &last_map, Some("cid-A"), None),
            None
        );
        assert_eq!(
            check_enqueue_cooldown("cid-A", 3, 10, t0 + Duration::from_secs(10), &last_map, Some("cid-A"), None),
            Some(CooldownSkipReason::InFlight)
        );
        // When delay > cooldown, a later message outside pending_due + cooldown is allowed
        assert_eq!(
            check_enqueue_cooldown("cid-A", 1, 120, t0 + Duration::from_secs(70), &last_map, None, Some(t0 + Duration::from_secs(120))),
            None
        );
        last_map.insert("cid-A".to_owned(), t0);
        assert_eq!(
            check_enqueue_cooldown("cid-A", 1, 10, t0 + Duration::from_secs(15), &last_map, None, None),
            Some(CooldownSkipReason::Active(Duration::from_secs(45)))
        );
        assert_eq!(cooldown_remaining_secs(Duration::from_millis(500)), 1);
        assert_eq!(cooldown_remaining_secs(Duration::from_secs(45)), 45);
    }
}
