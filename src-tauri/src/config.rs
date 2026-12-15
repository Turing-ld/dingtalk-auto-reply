use chrono::{DateTime, Datelike, Local, NaiveDate, Timelike};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(windows)]
use std::{env, process::Command};

#[cfg(windows)]
use crate::dws::{hide_window, output_error};

pub(crate) const CONFIG_FILE: &str = "auto-reply-rules.json";
pub(crate) const SETTINGS_FILE: &str = "app-settings.json";
pub(crate) const LOG_LIMIT_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const LOG_TAIL_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_REPLY_DELAY_SECONDS: u64 = 86_400;
pub(crate) const MAX_REPLY_COOLDOWN_MINUTES: u64 = 1_440;

#[cfg(windows)]
const AUTOSTART_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const AUTOSTART_VALUE_NAME: &str = "DingTalk Auto Reply";

fn default_true() -> bool {
    true
}

fn default_reply_delay_seconds() -> u64 {
    10
}

fn default_reply_cooldown_minutes() -> u64 {
    3
}

fn default_schedule_start() -> String {
    "08:00".into()
}

fn default_schedule_end() -> String {
    "22:00".into()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TriggerMode {
    #[default]
    Any,
    All,
    Regex,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CooldownScope {
    #[default]
    Rule,
    Conversation,
    Sender,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuleConfig {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) group_ids: Vec<String>,
    #[serde(default)]
    pub(crate) people: Vec<String>,
    #[serde(default)]
    pub(crate) triggers: Vec<String>,
    #[serde(default)]
    pub(crate) trigger_mode: TriggerMode,
    #[serde(default)]
    pub(crate) exclude_keywords: Vec<String>,
    #[serde(default)]
    pub(crate) only_at_me: bool,
    pub(crate) reply_text: String,
    #[serde(default)]
    pub(crate) reply_delay_seconds: u64,
    #[serde(default)]
    pub(crate) reply_cooldown_minutes: u64,
    #[serde(default)]
    pub(crate) cooldown_scope: CooldownScope,
    #[serde(default)]
    pub(crate) schedule_start: String,
    #[serde(default)]
    pub(crate) schedule_end: String,
    #[serde(default)]
    pub(crate) schedule_days: Vec<u8>,
    #[serde(default)]
    pub(crate) schedule_auto_start: bool,
    #[serde(default = "default_true")]
    pub(crate) ai_tag: bool,
    #[serde(default)]
    pub(crate) mention_sender: bool,
    #[serde(default)]
    pub(crate) windows_notify: bool,
    #[serde(default)]
    pub(crate) wechat_notify: bool,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ConfigFile {
    #[serde(default)]
    pub(crate) rules: Vec<RuleConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SaveRuleInput {
    pub(crate) id: Option<String>,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) group_ids: Vec<String>,
    #[serde(default)]
    pub(crate) people: Vec<String>,
    #[serde(default)]
    pub(crate) triggers: Vec<String>,
    #[serde(default)]
    pub(crate) trigger_mode: TriggerMode,
    #[serde(default)]
    pub(crate) exclude_keywords: Vec<String>,
    #[serde(default)]
    pub(crate) only_at_me: bool,
    pub(crate) reply_text: String,
    #[serde(default = "default_reply_delay_seconds")]
    pub(crate) reply_delay_seconds: u64,
    #[serde(default = "default_reply_cooldown_minutes")]
    pub(crate) reply_cooldown_minutes: u64,
    #[serde(default)]
    pub(crate) cooldown_scope: CooldownScope,
    #[serde(default = "default_schedule_start")]
    pub(crate) schedule_start: String,
    #[serde(default = "default_schedule_end")]
    pub(crate) schedule_end: String,
    #[serde(default)]
    pub(crate) schedule_days: Vec<u8>,
    #[serde(default)]
    pub(crate) schedule_auto_start: bool,
    #[serde(default = "default_true")]
    pub(crate) ai_tag: bool,
    #[serde(default)]
    pub(crate) mention_sender: bool,
    #[serde(default)]
    pub(crate) windows_notify: bool,
    #[serde(default)]
    pub(crate) wechat_notify: bool,
    #[serde(default)]
    pub(crate) restart_if_running: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SaveRuleResult {
    pub(crate) id: String,
    pub(crate) restarted: bool,
    pub(crate) warning: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportRulesResult {
    pub(crate) imported: usize,
    pub(crate) total: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppSettings {
    #[serde(default = "default_true")]
    pub(crate) minimize_to_tray: bool,
    #[serde(default)]
    pub(crate) autostart: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            autostart: false,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppSettingsView {
    pub(crate) minimize_to_tray: bool,
    pub(crate) autostart: bool,
    pub(crate) tray_available: bool,
    pub(crate) autostart_supported: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuleView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) group_ids: Vec<String>,
    pub(crate) people: Vec<String>,
    pub(crate) triggers: Vec<String>,
    pub(crate) trigger_mode: TriggerMode,
    pub(crate) exclude_keywords: Vec<String>,
    pub(crate) only_at_me: bool,
    pub(crate) reply_text: String,
    pub(crate) reply_delay_seconds: u64,
    pub(crate) reply_cooldown_minutes: u64,
    pub(crate) cooldown_scope: CooldownScope,
    pub(crate) schedule_start: String,
    pub(crate) schedule_end: String,
    pub(crate) schedule_days: Vec<u8>,
    pub(crate) schedule_auto_start: bool,
    pub(crate) ai_tag: bool,
    pub(crate) mention_sender: bool,
    pub(crate) windows_notify: bool,
    pub(crate) wechat_notify: bool,
    pub(crate) running: bool,
}

impl RuleView {
    pub(crate) fn from_rule(rule: RuleConfig, running: bool) -> Self {
        Self {
            running,
            id: rule.id,
            name: rule.name,
            group_ids: rule.group_ids,
            people: rule.people,
            triggers: rule.triggers,
            trigger_mode: rule.trigger_mode,
            exclude_keywords: rule.exclude_keywords,
            only_at_me: rule.only_at_me,
            reply_text: rule.reply_text,
            reply_delay_seconds: rule.reply_delay_seconds,
            reply_cooldown_minutes: rule.reply_cooldown_minutes,
            cooldown_scope: rule.cooldown_scope,
            schedule_start: rule.schedule_start,
            schedule_end: rule.schedule_end,
            schedule_days: rule.schedule_days,
            schedule_auto_start: rule.schedule_auto_start,
            ai_tag: rule.ai_tag,
            mention_sender: rule.mention_sender,
            windows_notify: rule.windows_notify,
            wechat_notify: rule.wechat_notify,
        }
    }
}

pub(crate) fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONFIG_FILE)
}

pub(crate) fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE)
}

pub(crate) fn log_path(data_dir: &Path, rule_id: &str) -> PathBuf {
    data_dir.join(format!("rule-{rule_id}.log"))
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8], label: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建数据目录失败：{error}"))?;
    }
    let temporary = path_with_suffix(path, ".tmp");
    let backup = path_with_suffix(path, ".bak");
    let mut file =
        File::create(&temporary).map_err(|error| format!("写入{label}失败：{error}"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("写入{label}失败：{error}"))?;
    drop(file);

    if backup.exists() {
        fs::remove_file(&backup).map_err(|error| format!("清理{label}备份失败：{error}"))?;
    }
    let had_previous = path.exists();
    if had_previous {
        fs::rename(path, &backup).map_err(|error| format!("备份旧{label}失败：{error}"))?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        if had_previous {
            let _ = fs::rename(&backup, path);
        }
        let _ = fs::remove_file(&temporary);
        return Err(format!("保存{label}失败：{error}"));
    }
    if had_previous {
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

pub(crate) fn load_config(data_dir: &Path) -> Result<ConfigFile, String> {
    let path = config_path(data_dir);
    let backup = path_with_suffix(&path, ".bak");
    let source = if path.exists() {
        path
    } else if backup.exists() {
        backup
    } else {
        return Ok(ConfigFile::default());
    };
    let text = fs::read_to_string(&source).map_err(|error| format!("读取配置失败：{error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("配置文件格式错误：{error}"))
}

pub(crate) fn save_config(data_dir: &Path, config: &ConfigFile) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(config).map_err(|error| format!("序列化配置失败：{error}"))?;
    write_file_atomic(&config_path(data_dir), &bytes, "配置")
}

pub(crate) fn load_app_settings(data_dir: &Path) -> Result<AppSettings, String> {
    let path = settings_path(data_dir);
    let backup = path_with_suffix(&path, ".bak");
    let source = if path.exists() {
        path
    } else if backup.exists() {
        backup
    } else {
        return Ok(AppSettings::default());
    };
    let text = fs::read_to_string(&source).map_err(|error| format!("读取应用设置失败：{error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("应用设置格式错误：{error}"))
}

pub(crate) fn save_app_settings_file(data_dir: &Path, settings: &AppSettings) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("序列化应用设置失败：{error}"))?;
    write_file_atomic(&settings_path(data_dir), &bytes, "应用设置")
}

#[cfg(windows)]
pub(crate) fn query_windows_autostart() -> bool {
    let mut command = Command::new("reg.exe");
    command.args(["query", AUTOSTART_REG_KEY, "/v", AUTOSTART_VALUE_NAME]);
    hide_window(&mut command);
    command
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(not(windows))]
pub(crate) fn query_windows_autostart() -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn apply_windows_autostart(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = env::current_exe().map_err(|error| format!("读取程序路径失败：{error}"))?;
        let quoted = format!("\"{}\"", exe.display());
        let mut command = Command::new("reg.exe");
        command.args([
            "add",
            AUTOSTART_REG_KEY,
            "/v",
            AUTOSTART_VALUE_NAME,
            "/t",
            "REG_SZ",
            "/d",
            &quoted,
            "/f",
        ]);
        hide_window(&mut command);
        let output = command
            .output()
            .map_err(|error| format!("设置开机自启失败：{error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("设置开机自启失败：{}", output_error(&output)))
        }
    } else {
        if !query_windows_autostart() {
            return Ok(());
        }
        let mut command = Command::new("reg.exe");
        command.args(["delete", AUTOSTART_REG_KEY, "/v", AUTOSTART_VALUE_NAME, "/f"]);
        hide_window(&mut command);
        let output = command
            .output()
            .map_err(|error| format!("关闭开机自启失败：{error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("关闭开机自启失败：{}", output_error(&output)))
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn apply_windows_autostart(enabled: bool) -> Result<(), String> {
    if enabled {
        Err("开机自启目前仅支持 Windows".into())
    } else {
        Ok(())
    }
}

pub(crate) fn append_log(data_dir: &Path, rule_id: &str, message: &str) {
    let _ = fs::create_dir_all(data_dir);
    let path = log_path(data_dir, rule_id);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= LOG_LIMIT_BYTES) {
        let backup = path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(&path, backup);
    }
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = message.replace(['\r', '\n'], " ");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{timestamp}] {line}");
    }
}

pub(crate) fn format_log_line(line: &str) -> String {
    if let Some(rest) = line.strip_prefix('[')
        && let Some((raw_ts, body)) = rest.split_once("] ")
        && (9..=11).contains(&raw_ts.len())
        && raw_ts.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(secs) = raw_ts.parse::<i64>()
        && let Some(dt) = DateTime::from_timestamp(secs, 0)
    {
        let formatted = dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S");
        return format!("[{formatted}] {body}");
    }
    line.to_owned()
}

pub(crate) fn read_tail_log_lines(path: &Path, max_lines: usize) -> Result<Vec<String>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut file = File::open(path).map_err(|error| format!("读取日志失败：{error}"))?;
    let len = file
        .metadata()
        .map_err(|error| format!("读取日志信息失败：{error}"))?
        .len();
    let truncated = len > LOG_TAIL_BYTES;
    if truncated {
        file.seek(SeekFrom::End(-(LOG_TAIL_BYTES as i64)))
            .map_err(|error| format!("定位日志尾部失败：{error}"))?;
    }
    let mut buf = Vec::with_capacity((len.min(LOG_TAIL_BYTES)) as usize);
    file.read_to_end(&mut buf)
        .map_err(|error| format!("读取日志失败：{error}"))?;
    let slice = if truncated {
        buf.iter()
            .position(|&byte| byte == b'\n')
            .map(|idx| &buf[idx + 1..])
            .unwrap_or(&buf)
    } else {
        &buf
    };
    let text = String::from_utf8_lossy(slice);
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .take(max_lines)
        .map(format_log_line)
        .collect();
    lines.reverse();
    Ok(lines)
}

pub(crate) fn preview(value: &str) -> String {
    let mut result: String = value.chars().take(120).collect();
    if value.chars().count() > 120 {
        result.push('…');
    }
    result.replace(['\r', '\n'], " ")
}

fn normalized_values(
    values: Vec<String>,
    field: &str,
    limit: usize,
) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for raw in values {
        let value = raw.trim().to_string();
        if value.is_empty() {
            continue;
        }
        if value.chars().any(char::is_control) || value.chars().count() > 512 {
            return Err(format!("{field} 中包含无效值"));
        }
        if seen.insert(value.clone()) {
            result.push(value);
        }
    }
    if result.len() > limit {
        return Err(format!("{field} 最多填写 {limit} 项"));
    }
    Ok(result)
}

pub(crate) fn parse_clock_minutes(value: &str) -> Result<u16, String> {
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit)
    {
        return Err("每日运行时间必须使用 HH:MM 格式".into());
    }
    let hour: u16 = value[..2].parse().map_err(|_| "每日运行小时无效")?;
    let minute: u16 = value[3..].parse().map_err(|_| "每日运行分钟无效")?;
    if hour > 23 || minute > 59 {
        return Err("每日运行时间必须在 00:00 到 23:59 之间".into());
    }
    Ok(hour * 60 + minute)
}

pub(crate) fn normalize_schedule(start: String, end: String) -> Result<(String, String), String> {
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() && end.is_empty() {
        return Ok((String::new(), String::new()));
    }
    if start.is_empty() || end.is_empty() {
        return Err("每日开始时间和结束时间必须同时填写，或都留空".into());
    }
    let start_minutes = parse_clock_minutes(start)?;
    let end_minutes = parse_clock_minutes(end)?;
    if start_minutes == end_minutes {
        return Err("每日开始时间和结束时间不能相同；全天运行请都留空".into());
    }
    Ok((
        format!("{:02}:{:02}", start_minutes / 60, start_minutes % 60),
        format!("{:02}:{:02}", end_minutes / 60, end_minutes % 60),
    ))
}

pub(crate) fn rule_has_schedule(rule: &RuleConfig) -> bool {
    !rule.schedule_start.is_empty() && !rule.schedule_end.is_empty()
}

pub(crate) fn rule_has_schedule_constraints(rule: &RuleConfig) -> bool {
    rule_has_schedule(rule) || !rule.schedule_days.is_empty()
}

pub(crate) fn format_schedule_days(days: &[u8]) -> String {
    if days.is_empty() || days.len() == 7 {
        return "每天".into();
    }
    if days == [1, 2, 3, 4, 5] {
        return "工作日".into();
    }
    if days == [6, 7] {
        return "周末".into();
    }
    const LABELS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    days.iter()
        .filter_map(|day| LABELS.get(usize::from(*day).saturating_sub(1)).copied())
        .collect::<Vec<_>>()
        .join("、")
}

pub(crate) fn format_schedule_summary(rule: &RuleConfig) -> String {
    let time = if rule_has_schedule(rule) {
        format!("{}-{}", rule.schedule_start, rule.schedule_end)
    } else {
        "全天".into()
    };
    if rule.schedule_days.is_empty() {
        time
    } else {
        format!("{} {time}", format_schedule_days(&rule.schedule_days))
    }
}

pub(crate) fn normalize_schedule_days(days: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut normalized = Vec::new();
    for day in days {
        if !(1..=7).contains(&day) {
            return Err("生效星期必须在周一(1)到周日(7)之间".into());
        }
        if !normalized.contains(&day) {
            normalized.push(day);
        }
    }
    normalized.sort_unstable();
    if normalized.len() == 7 {
        normalized.clear();
    }
    Ok(normalized)
}

pub(crate) fn in_schedule_window(now: u16, start: u16, end: u16) -> bool {
    if start < end {
        now >= start && now < end
    } else {
        now >= start || now < end
    }
}

pub(crate) fn rule_in_schedule_on(rule: &RuleConfig, date: NaiveDate, now: u16) -> bool {
    schedule_window_key(rule, date, now).is_some()
}

pub(crate) fn rule_in_schedule_now(rule: &RuleConfig) -> bool {
    let now = Local::now();
    rule_in_schedule_on(
        rule,
        now.date_naive(),
        (now.hour() * 60 + now.minute()) as u16,
    )
}

pub(crate) fn reply_cooldown_remaining(
    last_reply_at: Option<Instant>,
    cooldown_minutes: u64,
    now: Instant,
) -> Option<Duration> {
    if cooldown_minutes == 0 {
        return None;
    }
    let sent = last_reply_at?;
    let window = Duration::from_secs(cooldown_minutes.saturating_mul(60));
    window
        .checked_sub(now.saturating_duration_since(sent))
        .filter(|remaining| !remaining.is_zero())
}

pub(crate) fn reply_in_cooldown(
    last_reply_at: Option<Instant>,
    cooldown_minutes: u64,
    now: Instant,
) -> bool {
    reply_cooldown_remaining(last_reply_at, cooldown_minutes, now).is_some()
}

fn is_zero_width(ch: char) -> bool {
    matches!(ch, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}')
}

fn is_reply_divider_line(line: &str) -> bool {
    let mut weight = 0_usize;
    let mut has_em_dash = false;
    for ch in line.chars() {
        if ch.is_whitespace() || is_zero_width(ch) {
            continue;
        }
        match ch {
            '-' | '\u{FF0D}' | '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' => {
                weight += 1;
            }
            '\u{2014}' | '\u{2015}' | '\u{2500}' => {
                weight += 2;
                has_em_dash = true;
            }
            _ => return false,
        }
    }
    weight >= 3 || has_em_dash
}

fn url_ranges(line: &str) -> Vec<(usize, usize)> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| {
        Regex::new(r"https?://[^\s\x00-\x1f\u{0080}-\u{10FFFF}]+").expect("valid URL regex")
    });
    re.find_iter(line).map(|m| (m.start(), m.end())).collect()
}

fn split_inline_reply_line(line: &str) -> Option<Vec<&str>> {
    static INLINE_SEP_RE: OnceLock<Regex> = OnceLock::new();
    let re = INLINE_SEP_RE.get_or_init(|| {
        Regex::new(r"(?:[-\u{FF0D}]{3,}|(?:\u{2014}[-\u{FF0D}]|[-\u{FF0D}]\u{2014})[-\u{FF0D}\u{2014}]*)")
            .expect("valid inline separator regex")
    });
    let urls = url_ranges(line);
    let mut parts = Vec::new();
    let mut last = 0;
    let mut found = false;
    for m in re.find_iter(line) {
        if urls.iter().any(|&(start, end)| m.start() >= start && m.end() <= end) {
            continue;
        }
        parts.push(&line[last..m.start()]);
        last = m.end();
        found = true;
    }
    if !found {
        return None;
    }
    parts.push(&line[last..]);
    Some(parts)
}

pub(crate) fn split_reply_variants(template: &str) -> Vec<String> {
    let normalized = template.replace("\r\n", "\n").replace('\r', "\n");
    let mut variants = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let flush = |current: &mut Vec<&str>, variants: &mut Vec<String>| {
        let candidate = current.join("\n").trim().to_owned();
        if !candidate.is_empty() {
            variants.push(candidate);
        }
        current.clear();
    };
    for line in normalized.split('\n') {
        if is_reply_divider_line(line) {
            flush(&mut current, &mut variants);
        } else if let Some(parts) = split_inline_reply_line(line) {
            let last_idx = parts.len() - 1;
            for (idx, part) in parts.into_iter().enumerate() {
                let piece = part.trim();
                if idx < last_idx {
                    if !piece.is_empty() {
                        current.push(piece);
                    }
                    flush(&mut current, &mut variants);
                } else if !piece.is_empty() {
                    current.push(piece);
                }
            }
        } else {
            current.push(line);
        }
    }
    flush(&mut current, &mut variants);
    variants
}

pub(crate) fn schedule_window_key(
    rule: &RuleConfig,
    date: NaiveDate,
    now: u16,
) -> Option<NaiveDate> {
    let window_date = if !rule_has_schedule(rule) {
        date
    } else {
        let (Ok(start), Ok(end)) = (
            parse_clock_minutes(&rule.schedule_start),
            parse_clock_minutes(&rule.schedule_end),
        ) else {
            return None;
        };
        if start == end || !in_schedule_window(now, start, end) {
            return None;
        }
        if start > end && now < end {
            date.pred_opt()?
        } else {
            date
        }
    };
    if !rule.schedule_days.is_empty() {
        let weekday = window_date.weekday().number_from_monday() as u8;
        if !rule.schedule_days.contains(&weekday) {
            return None;
        }
    }
    Some(window_date)
}

pub(crate) fn current_schedule_window_key(rule: &RuleConfig) -> Option<NaiveDate> {
    let now = Local::now();
    schedule_window_key(
        rule,
        now.date_naive(),
        (now.hour() * 60 + now.minute()) as u16,
    )
}

pub(crate) fn rule_should_auto_start(
    rule: &RuleConfig,
    running: bool,
    suppressed_window: Option<NaiveDate>,
    current_window: Option<NaiveDate>,
) -> bool {
    rule.schedule_auto_start
        && !running
        && current_window.is_some()
        && suppressed_window != current_window
}

pub(crate) fn auto_start_retry_delay(failures: u32) -> Duration {
    let minutes = match failures {
        0 | 1 => 1,
        2 => 2,
        3 => 5,
        4 => 10,
        _ => 30,
    };
    Duration::from_secs(minutes * 60)
}

pub(crate) fn seconds_until_next_minute(second: u32) -> u64 {
    u64::from(60_u32.saturating_sub(second % 60)).max(1)
}

pub(crate) fn compile_trigger_regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .map_err(|error| format!("触发词正则无效（{pattern}）：{error}"))
}

pub(crate) fn compile_rule_regexes(rule: &RuleConfig) -> Result<Vec<Regex>, String> {
    if rule.trigger_mode != TriggerMode::Regex {
        return Ok(Vec::new());
    }
    rule.triggers
        .iter()
        .map(|pattern| compile_trigger_regex(pattern))
        .collect()
}

pub(crate) fn parse_group(value: &str) -> Result<(&'static str, String), String> {
    let value = value.trim();
    if let Some(name) = value.strip_prefix("name:") {
        let name = name.trim();
        if !name.is_empty() {
            return Ok(("--chat-query", name.to_string()));
        }
        return Err("群条目 name: 后必须填写群名".into());
    }
    if let Some(id) = value.strip_prefix("id:") {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(("--chat-id", id.to_string()));
        }
        return Err("群条目 id: 后必须填写 openConversationId".into());
    }
    if value.is_empty() {
        Err("群条目不能为空".into())
    } else {
        Ok(("--chat-id", value.to_string()))
    }
}

pub(crate) fn configured_group_id(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.starts_with("name:") {
        None
    } else {
        Some(value.strip_prefix("id:").unwrap_or(value).trim())
    }
}

pub(crate) fn parse_person(value: &str) -> Result<(&'static str, String), String> {
    let value = value.trim();
    if let Some(id) = value.strip_prefix("user:") {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(("--user", id.to_string()));
        }
        return Err("人员条目 user: 后必须填写 userId".into());
    }
    if let Some(id) = value.strip_prefix("open:") {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(("--open-dingtalk-id", id.to_string()));
        }
        return Err("人员条目 open: 后必须填写 openDingTalkId".into());
    }
    if let Some(query) = value
        .strip_prefix("name:")
        .or_else(|| value.strip_prefix("nick:"))
    {
        let query = query.trim();
        if !query.is_empty() {
            return Ok(("--user-query", query.to_string()));
        }
        return Err("人员条目 name:/nick: 后必须填写姓名或昵称".into());
    }
    if value.starts_with(['D', 'd']) {
        Ok(("--open-dingtalk-id", value.to_string()))
    } else if !value.is_empty() {
        Ok(("--user", value.to_string()))
    } else {
        Err("人员 ID 不能为空".into())
    }
}

pub(crate) fn validate_rule(input: SaveRuleInput, id: String) -> Result<RuleConfig, String> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 80 {
        return Err("规则名称不能为空，且最多 80 个字符".into());
    }
    let group_ids = normalized_values(input.group_ids, "群条目", 50)?;
    let people = normalized_values(input.people, "人员条目", 50)?;
    let triggers = normalized_values(input.triggers, "触发词", 100)?;
    let exclude_keywords = normalized_values(input.exclude_keywords, "排除词", 100)?;
    if group_ids.is_empty() && people.is_empty() {
        return Err("群条目和人员至少填写一项".into());
    }
    for group in &group_ids {
        parse_group(group)?;
    }
    for person in &people {
        parse_person(person)?;
    }
    if input.trigger_mode == TriggerMode::Regex {
        for pattern in &triggers {
            compile_trigger_regex(pattern)?;
        }
    }
    let reply_text = input.reply_text.trim().to_string();
    if reply_text.chars().count() > 4_000 {
        return Err("自动回复最多 4000 个字符".into());
    }
    if !reply_text.is_empty() && split_reply_variants(&reply_text).is_empty() {
        return Err("自动回复内容不能只包含分隔符，留空表示仅提醒不回复".into());
    }
    if input.reply_delay_seconds > MAX_REPLY_DELAY_SECONDS {
        return Err(format!(
            "延迟发送时间必须在 0 到 {MAX_REPLY_DELAY_SECONDS} 秒之间"
        ));
    }
    if input.reply_cooldown_minutes > MAX_REPLY_COOLDOWN_MINUTES {
        return Err(format!(
            "自动回复冷却必须在 0 到 {MAX_REPLY_COOLDOWN_MINUTES} 分钟之间"
        ));
    }
    let (schedule_start, schedule_end) =
        normalize_schedule(input.schedule_start, input.schedule_end)?;
    let schedule_days = normalize_schedule_days(input.schedule_days)?;
    Ok(RuleConfig {
        id,
        name,
        group_ids,
        people,
        triggers,
        trigger_mode: input.trigger_mode,
        exclude_keywords,
        only_at_me: input.only_at_me,
        reply_text,
        reply_delay_seconds: input.reply_delay_seconds,
        reply_cooldown_minutes: input.reply_cooldown_minutes,
        cooldown_scope: input.cooldown_scope,
        schedule_start,
        schedule_end,
        schedule_days,
        schedule_auto_start: input.schedule_auto_start,
        ai_tag: input.ai_tag,
        mention_sender: input.mention_sender,
        windows_notify: input.windows_notify,
        wechat_notify: input.wechat_notify,
    })
}

pub(crate) fn parse_import_rules_json(raw: &str) -> Result<Vec<RuleConfig>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("导入文件内容为空".into());
    }
    let parsed: Vec<RuleConfig> = if let Ok(config) = serde_json::from_str::<ConfigFile>(trimmed) {
        config.rules
    } else if let Ok(rules) = serde_json::from_str::<Vec<RuleConfig>>(trimmed) {
        rules
    } else {
        return Err("导入文件格式错误，需为导出的规则 JSON 文件".into());
    };
    if parsed.is_empty() {
        return Err("导入文件中不包含任何规则".into());
    }
    if parsed.len() > 200 {
        return Err("单次最多导入 200 条规则".into());
    }
    let mut validated = Vec::with_capacity(parsed.len());
    for (index, item) in parsed.into_iter().enumerate() {
        let input = SaveRuleInput {
            id: None,
            name: item.name,
            group_ids: item.group_ids,
            people: item.people,
            triggers: item.triggers,
            trigger_mode: item.trigger_mode,
            exclude_keywords: item.exclude_keywords,
            only_at_me: item.only_at_me,
            reply_text: item.reply_text,
            reply_delay_seconds: item.reply_delay_seconds,
            reply_cooldown_minutes: item.reply_cooldown_minutes,
            cooldown_scope: item.cooldown_scope,
            schedule_start: item.schedule_start,
            schedule_end: item.schedule_end,
            schedule_days: item.schedule_days,
            schedule_auto_start: item.schedule_auto_start,
            ai_tag: item.ai_tag,
            mention_sender: item.mention_sender,
            windows_notify: item.windows_notify,
            wechat_notify: item.wechat_notify,
            restart_if_running: false,
        };
        let rule = validate_rule(input, Uuid::new_v4().to_string())
            .map_err(|error| format!("第 {} 条规则校验失败：{error}", index + 1))?;
        validated.push(rule);
    }
    Ok(validated)
}

#[cfg(test)]
pub(crate) fn sample_rule() -> RuleConfig {
    RuleConfig {
        id: Uuid::new_v4().to_string(),
        name: "测试规则".into(),
        group_ids: vec!["cid-test".into()],
        people: vec!["open:Di-test".into()],
        triggers: vec!["报价".into(), "URGENT".into()],
        trigger_mode: TriggerMode::Any,
        exclude_keywords: Vec::new(),
        only_at_me: false,
        reply_text: "收到".into(),
        reply_delay_seconds: 0,
        reply_cooldown_minutes: 0,
        cooldown_scope: CooldownScope::Rule,
        schedule_start: String::new(),
        schedule_end: String::new(),
        schedule_days: Vec::new(),
        schedule_auto_start: false,
        ai_tag: true,
        mention_sender: false,
        windows_notify: false,
        wechat_notify: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn old_rules_keep_notifications_disabled() {
        let rule: RuleConfig = serde_json::from_str(
            r#"{"id":"old","name":"旧规则","groupIds":["cid"],"replyText":"收到"}"#,
        )
        .unwrap();
        assert!(!rule.windows_notify);
        assert!(!rule.wechat_notify);
        assert!(rule.ai_tag);
        assert!(!rule.mention_sender);
        assert_eq!(rule.reply_delay_seconds, 0);
        assert_eq!(rule.reply_cooldown_minutes, 0);
        assert!(rule.schedule_start.is_empty());
        assert!(rule.schedule_end.is_empty());
        assert!(!rule.schedule_auto_start);

        let input: SaveRuleInput =
            serde_json::from_str(r#"{"id":null,"name":"旧请求","replyText":""}"#).unwrap();
        assert_eq!(input.reply_delay_seconds, 10);
        assert_eq!(input.reply_cooldown_minutes, 3);
        assert_eq!(input.schedule_start, "08:00");
        assert_eq!(input.schedule_end, "22:00");
        assert!(!input.schedule_auto_start);
    }

    #[test]
    fn daily_schedule_handles_daytime_and_overnight_boundaries() {
        assert!(in_schedule_window(8 * 60, 8 * 60, 22 * 60));
        assert!(in_schedule_window(22 * 60 - 1, 8 * 60, 22 * 60));
        assert!(!in_schedule_window(22 * 60, 8 * 60, 22 * 60));
        assert!(in_schedule_window(23 * 60, 22 * 60, 8 * 60));
        assert!(in_schedule_window(7 * 60 + 59, 22 * 60, 8 * 60));
        assert!(!in_schedule_window(8 * 60, 22 * 60, 8 * 60));
        assert!(normalize_schedule("08:00".into(), "22:00".into()).is_ok());
        assert!(normalize_schedule("08:00".into(), String::new()).is_err());
        assert!(normalize_schedule("08:00".into(), "08:00".into()).is_err());

        let mut scheduled = sample_rule();
        scheduled.schedule_start = "08:00".into();
        scheduled.schedule_end = "22:00".into();
        scheduled.schedule_auto_start = true;
        let date = NaiveDate::from_ymd_opt(2026, 8, 11).unwrap();
        let daytime = schedule_window_key(&scheduled, date, 12 * 60);
        assert_eq!(daytime, Some(date));
        assert!(rule_should_auto_start(&scheduled, false, None, daytime));
        assert!(!rule_should_auto_start(
            &scheduled,
            false,
            Some(date),
            daytime
        ));

        scheduled.schedule_start = "22:00".into();
        scheduled.schedule_end = "08:00".into();
        assert_eq!(
            schedule_window_key(&scheduled, date, 7 * 60),
            date.pred_opt()
        );
    }

    #[test]
    fn weekday_schedule_handles_workdays_weekends_overnight_and_backoff() {
        assert_eq!(
            normalize_schedule_days(vec![5, 1, 3, 1]).unwrap(),
            vec![1, 3, 5]
        );
        assert_eq!(
            normalize_schedule_days(vec![1, 2, 3, 4, 5, 6, 7]).unwrap(),
            Vec::<u8>::new()
        );
        assert!(normalize_schedule_days(vec![0]).is_err());
        assert!(normalize_schedule_days(vec![8]).is_err());

        let friday = NaiveDate::from_ymd_opt(2026, 8, 14).unwrap();
        let saturday = NaiveDate::from_ymd_opt(2026, 8, 15).unwrap();
        let sunday = NaiveDate::from_ymd_opt(2026, 8, 16).unwrap();

        let mut work_overnight = sample_rule();
        work_overnight.schedule_start = "18:30".into();
        work_overnight.schedule_end = "08:30".into();
        work_overnight.schedule_days = vec![1, 2, 3, 4, 5];
        assert!(rule_in_schedule_on(&work_overnight, friday, 22 * 60));
        assert_eq!(
            schedule_window_key(&work_overnight, saturday, 3 * 60),
            Some(friday)
        );
        assert!(!rule_in_schedule_on(&work_overnight, saturday, 22 * 60));

        let mut weekend_all_day = sample_rule();
        weekend_all_day.schedule_days = vec![6, 7];
        assert!(!rule_in_schedule_on(&weekend_all_day, friday, 12 * 60));
        assert!(rule_in_schedule_on(&weekend_all_day, saturday, 12 * 60));
        assert!(rule_in_schedule_on(&weekend_all_day, sunday, 23 * 60));
        assert_eq!(format_schedule_summary(&weekend_all_day), "周末 全天");

        assert_eq!(seconds_until_next_minute(0), 60);
        assert_eq!(seconds_until_next_minute(45), 15);
        assert_eq!(auto_start_retry_delay(1), Duration::from_secs(60));
        assert_eq!(auto_start_retry_delay(3), Duration::from_secs(300));
        assert_eq!(auto_start_retry_delay(10), Duration::from_secs(1800));
    }

    #[test]
    fn reply_cooldown_ends_at_the_configured_boundary() {
        let sent = Instant::now();
        assert!(!reply_in_cooldown(None, 5, sent));
        assert!(!reply_in_cooldown(Some(sent), 0, sent));
        assert_eq!(
            reply_cooldown_remaining(Some(sent), 5, sent + Duration::from_secs(299)),
            Some(Duration::from_secs(1))
        );
        assert!(reply_in_cooldown(
            Some(sent),
            5,
            sent + Duration::from_secs(299)
        ));
        assert_eq!(
            reply_cooldown_remaining(Some(sent), 5, sent + Duration::from_secs(300)),
            None
        );
        assert!(!reply_in_cooldown(
            Some(sent),
            5,
            sent + Duration::from_secs(300)
        ));
    }

    #[test]
    fn split_reply_variants_handles_smart_dashes_ime_inline_and_urls() {
        assert_eq!(split_reply_variants("话术一\n---\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n-----\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n- - -\n话术二"), vec!["话术一", "话术二"]);
        // macOS Smart Dashes (`---` -> `—-`, `----` -> `——`, single `—`) and Chinese IME (`－－－`, `———`)
        assert_eq!(split_reply_variants("话术一\n—-\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n——\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n———\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n－－－\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n—\n话术二"), vec!["话术一", "话术二"]);
        // Inline separators & missing newlines around `---`
        assert_eq!(split_reply_variants("话术一---话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一 --- 话术二 --- 话术三"), vec!["话术一", "话术二", "话术三"]);
        assert_eq!(split_reply_variants("话术一---\n话术二"), vec!["话术一", "话术二"]);
        assert_eq!(split_reply_variants("话术一\n---话术二\n第二行"), vec!["话术一", "话术二\n第二行"]);
        assert_eq!(split_reply_variants("话术一—-话术二"), vec!["话术一", "话术二"]);
        // Normal prose dashes & URLs must NOT split
        assert_eq!(
            split_reply_variants("我 12 月 16 日—12 月 18 日休假中\n紧急事务请联系 @李四"),
            vec!["我 12 月 16 日—12 月 18 日休假中\n紧急事务请联系 @李四"]
        );
        assert_eq!(
            split_reply_variants("你好——我现在在开会，电话 400-800-1234"),
            vec!["你好——我现在在开会，电话 400-800-1234"]
        );
        assert_eq!(
            split_reply_variants("资料地址：https://example.com/a---b --- 收到马上处理"),
            vec!["资料地址：https://example.com/a---b", "收到马上处理"]
        );
        assert!(split_reply_variants("---\n   \n———").is_empty());

        assert!(
            validate_rule(
                SaveRuleInput {
                    id: None,
                    name: "仅分隔符".into(),
                    group_ids: vec!["cid-test".into()],
                    people: vec![],
                    triggers: vec![],
                    trigger_mode: TriggerMode::Any,
                    exclude_keywords: vec![],
                    only_at_me: false,
                    reply_text: "---\n---".into(),
                    reply_delay_seconds: 0,
                    reply_cooldown_minutes: 0,
                    cooldown_scope: CooldownScope::Rule,
                    schedule_start: String::new(),
                    schedule_end: String::new(),
                    schedule_days: vec![],
                    schedule_auto_start: false,
                    ai_tag: true,
                    mention_sender: false,
                    windows_notify: false,
                    wechat_notify: false,
                    restart_if_running: false,
                },
                "rule-sep-only".into(),
            )
            .is_err()
        );
    }

    #[test]
    fn parses_group_name_prefixed_id_and_raw_id() {
        assert_eq!(
            parse_group("name: 项目冲刺").unwrap(),
            ("--chat-query", "项目冲刺".into())
        );
        assert_eq!(
            parse_group("id: cid-test").unwrap(),
            ("--chat-id", "cid-test".into())
        );
        assert_eq!(
            parse_group("cid-legacy").unwrap(),
            ("--chat-id", "cid-legacy".into())
        );
        assert_eq!(
            parse_person("name: 张三").unwrap(),
            ("--user-query", "张三".into())
        );
        assert_eq!(
            parse_person("nick: 小张").unwrap(),
            ("--user-query", "小张".into())
        );
        assert!(parse_person("name:").is_err());
    }

    #[test]
    fn empty_reply_and_named_group_with_person_are_valid() {
        let valid = validate_rule(
            SaveRuleInput {
                id: None,
                name: "只记录".into(),
                group_ids: vec!["name:项目冲刺".into()],
                people: vec![],
                triggers: vec![],
                trigger_mode: TriggerMode::Any,
                exclude_keywords: vec![],
                only_at_me: false,
                reply_text: "".into(),
                reply_delay_seconds: 0,
                reply_cooldown_minutes: 0,
                cooldown_scope: CooldownScope::Rule,
                schedule_start: String::new(),
                schedule_end: String::new(),
                schedule_days: vec![],
                schedule_auto_start: false,
                ai_tag: true,
                mention_sender: false,
                windows_notify: true,
                wechat_notify: false,
                restart_if_running: false,
            },
            "rule-1".into(),
        )
        .unwrap();
        assert!(valid.reply_text.is_empty());

        let combined = validate_rule(
            SaveRuleInput {
                id: None,
                name: "群与人员组合".into(),
                group_ids: vec!["name:项目冲刺".into()],
                people: vec!["name:张三".into()],
                triggers: vec![],
                trigger_mode: TriggerMode::Any,
                exclude_keywords: vec![],
                only_at_me: false,
                reply_text: "收到".into(),
                reply_delay_seconds: MAX_REPLY_DELAY_SECONDS,
                reply_cooldown_minutes: MAX_REPLY_COOLDOWN_MINUTES,
                cooldown_scope: CooldownScope::Rule,
                schedule_start: "08:00".into(),
                schedule_end: "22:00".into(),
                schedule_days: vec![],
                schedule_auto_start: true,
                ai_tag: true,
                mention_sender: false,
                windows_notify: false,
                wechat_notify: false,
                restart_if_running: false,
            },
            "rule-2".into(),
        )
        .unwrap();
        assert_eq!(combined.group_ids, ["name:项目冲刺"]);
        assert_eq!(combined.people, ["name:张三"]);
        assert_eq!(combined.reply_delay_seconds, MAX_REPLY_DELAY_SECONDS);
        assert_eq!(combined.reply_cooldown_minutes, MAX_REPLY_COOLDOWN_MINUTES);
        assert_eq!(combined.schedule_start, "08:00");
        assert_eq!(combined.schedule_end, "22:00");
        assert!(combined.schedule_auto_start);

        assert!(
            validate_rule(
                SaveRuleInput {
                    id: None,
                    name: "延迟过长".into(),
                    group_ids: vec!["cid-test".into()],
                    people: vec![],
                    triggers: vec![],
                    trigger_mode: TriggerMode::Any,
                    exclude_keywords: vec![],
                    only_at_me: false,
                    reply_text: "收到".into(),
                    reply_delay_seconds: MAX_REPLY_DELAY_SECONDS + 1,
                    reply_cooldown_minutes: 0,
                    cooldown_scope: CooldownScope::Rule,
                    schedule_start: String::new(),
                    schedule_end: String::new(),
                    schedule_days: vec![],
                    schedule_auto_start: false,
                    ai_tag: true,
                    mention_sender: false,
                    windows_notify: false,
                    wechat_notify: false,
                    restart_if_running: false,
                },
                "rule-3".into(),
            )
            .is_err()
        );
    }

    #[test]
    fn save_config_writes_atomically_and_recovers_from_backup() {
        let data_dir = env::temp_dir().join(format!("atomic-config-test-{}", Uuid::new_v4()));
        let mut config = ConfigFile {
            rules: vec![sample_rule()],
        };
        save_config(&data_dir, &config).unwrap();
        assert!(config_path(&data_dir).exists());
        assert!(!data_dir.join(format!("{CONFIG_FILE}.tmp")).exists());
        assert!(!data_dir.join(format!("{CONFIG_FILE}.bak")).exists());

        config.rules[0].name = "更新后的规则".into();
        save_config(&data_dir, &config).unwrap();
        let loaded = load_config(&data_dir).unwrap();
        assert_eq!(loaded.rules[0].name, "更新后的规则");

        let backup = data_dir.join(format!("{CONFIG_FILE}.bak"));
        fs::rename(config_path(&data_dir), &backup).unwrap();
        let recovered = load_config(&data_dir).unwrap();
        assert_eq!(recovered.rules[0].name, "更新后的规则");

        let _ = fs::remove_dir_all(data_dir);
    }

    #[test]
    fn formats_legacy_unix_log_lines_and_reads_tail_efficiently() {
        let legacy = format_log_line("[1700000000] 命中消息 hello");
        assert!(!legacy.starts_with("[1700000000]"));
        assert!(legacy.ends_with("] 命中消息 hello"));
        assert_eq!(
            format_log_line("[2026-12-14 19:30:00] 规则监听已启动"),
            "[2026-12-14 19:30:00] 规则监听已启动"
        );

        let dir = env::temp_dir().join(format!("tail-log-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rule-test.log");
        {
            let mut file = File::create(&path).unwrap();
            for i in 0..1_200 {
                writeln!(
                    file,
                    "[2026-12-14 10:00:00] line-{i:04} 填充内容填充内容填充内容填充内容填充内容填充内容"
                )
                .unwrap();
            }
        }
        assert!(fs::metadata(&path).unwrap().len() > LOG_TAIL_BYTES);
        let tail = read_tail_log_lines(&path, 100).unwrap();
        assert_eq!(tail.len(), 100);
        assert!(tail.first().unwrap().contains("line-1100"));
        assert!(tail.last().unwrap().contains("line-1199"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn app_settings_persist_atomically() {
        let dir = env::temp_dir().join(format!("app-settings-test-{}", Uuid::new_v4()));
        assert!(load_app_settings(&dir).unwrap().minimize_to_tray);
        save_app_settings_file(
            &dir,
            &AppSettings {
                minimize_to_tray: false,
                autostart: false,
            },
        )
        .unwrap();
        let loaded = load_app_settings(&dir).unwrap();
        assert!(!loaded.minimize_to_tray);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn import_rules_validates_config_and_bare_array() {
        let json = r#"{"rules":[{"id":"old-id","name":"导入规则","groupIds":["name:研发群"],"replyText":"收到","scheduleDays":[1,2,3,4,5],"triggerMode":"all","cooldownScope":"conversation"}]}"#;
        let imported = parse_import_rules_json(json).unwrap();
        assert_eq!(imported.len(), 1);
        assert_ne!(imported[0].id, "old-id");
        assert_eq!(imported[0].schedule_days, vec![1, 2, 3, 4, 5]);
        assert_eq!(imported[0].trigger_mode, TriggerMode::All);
        assert_eq!(imported[0].cooldown_scope, CooldownScope::Conversation);

        let invalid_regex = r#"[{"id":"bad","name":"坏正则","groupIds":["cid-1"],"triggers":["[unclosed"],"triggerMode":"regex","replyText":"ok"}]"#;
        assert!(parse_import_rules_json(invalid_regex).is_err());
    }
}
