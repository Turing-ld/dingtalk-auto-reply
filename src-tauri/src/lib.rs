use chrono::{Local, NaiveDate, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;
use uuid::Uuid;

mod wechat;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CONFIG_FILE: &str = "auto-reply-rules.json";
const LOG_LIMIT_BYTES: u64 = 2 * 1024 * 1024;
const RECENT_MESSAGE_LIMIT: usize = 1_000;
const RECENT_REPLY_TTL: Duration = Duration::from_secs(120);
const MAX_REPLY_DELAY_SECONDS: u64 = 86_400;
const MAX_REPLY_COOLDOWN_MINUTES: u64 = 1_440;
const DWS_VERSION: &str = "v1.0.57";
const DWS_WINDOWS_AMD64_URL: &str = "https://github.com/DingTalk-Real-AI/dingtalk-workspace-cli/releases/download/v1.0.57/dws-windows-amd64.zip";
const DWS_WINDOWS_AMD64_MIRRORS: &[&str] = &[
    "https://cdn.jsdelivr.net/npm/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
    "https://unpkg.com/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
];
const DWS_NPM_TARBALL_URL: &str = "https://registry.npmmirror.com/dingtalk-workspace-cli/-/dingtalk-workspace-cli-1.0.57.tgz";
const DWS_WINDOWS_AMD64_SHA256: &str =
    "db574ed014217f871acafed95bc0dd9ed760bae032601259b985465907791990";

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
const INSTALL_DWS_POWERSHELL: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$installDir = $env:DWS_CURSOR_INSTALL_DIR
$workDir = Join-Path $installDir ('.dws-install-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $workDir -Force | Out-Null
function Save-Url([string]$Url, [string]$Dest, [int]$MaxTime) {
  Remove-Item -LiteralPath $Dest -Force -ErrorAction SilentlyContinue
  $curl = Join-Path $env:SystemRoot 'System32\curl.exe'
  if (Test-Path -LiteralPath $curl) {
    & $curl -fL -sS --connect-timeout 12 --retry 2 --max-time $MaxTime -o $Dest $Url
    if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $Dest)) { return $true }
    Remove-Item -LiteralPath $Dest -Force -ErrorAction SilentlyContinue
    return $false
  }
  try {
    Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -TimeoutSec $MaxTime
    return (Test-Path -LiteralPath $Dest)
  } catch {
    Remove-Item -LiteralPath $Dest -Force -ErrorAction SilentlyContinue
    return $false
  }
}
function Test-DwsSha([string]$Path) {
  if (-not (Test-Path -LiteralPath $Path)) { return $false }
  $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
  return $actual -eq $env:DWS_CURSOR_EXPECTED_SHA
}
try {
  $archive = Join-Path $workDir 'dws.zip'
  $urls = New-Object System.Collections.Generic.List[string]
  if ($env:DWS_CURSOR_DOWNLOAD_URL) { $urls.Add($env:DWS_CURSOR_DOWNLOAD_URL) }
  if ($env:DWS_CURSOR_MIRROR_URLS) {
    foreach ($part in ($env:DWS_CURSOR_MIRROR_URLS -split '\|')) {
      if (-not [string]::IsNullOrWhiteSpace($part)) { $urls.Add($part.Trim()) }
    }
  }
  $verified = $false
  $index = 0
  foreach ($url in $urls) {
    $max = 25
    if ($index -gt 0) { $max = 120 }
    $index++
    if ((Save-Url $url $archive $max) -and (Test-DwsSha $archive)) { $verified = $true; break }
    Remove-Item -LiteralPath $archive -Force -ErrorAction SilentlyContinue
  }
  if (-not $verified) {
    $tgz = Join-Path $workDir 'pkg.tgz'
    if (-not (Save-Url $env:DWS_CURSOR_NPM_TARBALL $tgz 180)) {
      throw '下载 DWS 安装包失败：GitHub 不可达，国内镜像也下载失败'
    }
    $pkgDir = Join-Path $workDir 'pkg'
    New-Item -ItemType Directory -Path $pkgDir -Force | Out-Null
    $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
    & $tar -xzf $tgz -C $pkgDir package/assets/dws-windows-amd64.zip
    if ($LASTEXITCODE -ne 0) { throw '解压国内镜像安装包失败' }
    $embedded = Join-Path $pkgDir 'package\assets\dws-windows-amd64.zip'
    if (-not (Test-Path -LiteralPath $embedded)) { throw '国内镜像安装包中没有 Windows 版 DWS' }
    Move-Item -LiteralPath $embedded -Destination $archive -Force
    if (-not (Test-DwsSha $archive)) { throw 'DWS 安装包 SHA-256 校验失败' }
  }
  $extractDir = Join-Path $workDir 'extract'
  Expand-Archive -LiteralPath $archive -DestinationPath $extractDir -Force
  $binary = Get-ChildItem -LiteralPath $extractDir -Filter 'dws.exe' -File -Recurse | Select-Object -First 1
  if ($null -eq $binary) { throw 'DWS 安装包中没有 dws.exe' }
  Move-Item -LiteralPath $binary.FullName -Destination (Join-Path $installDir 'dws.exe') -Force
} finally {
  Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
}
"#;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuleConfig {
    id: String,
    name: String,
    #[serde(default)]
    group_ids: Vec<String>,
    #[serde(default)]
    people: Vec<String>,
    #[serde(default)]
    triggers: Vec<String>,
    reply_text: String,
    #[serde(default)]
    reply_delay_seconds: u64,
    #[serde(default)]
    reply_cooldown_minutes: u64,
    #[serde(default)]
    schedule_start: String,
    #[serde(default)]
    schedule_end: String,
    #[serde(default)]
    schedule_auto_start: bool,
    #[serde(default = "default_true")]
    ai_tag: bool,
    #[serde(default)]
    mention_sender: bool,
    #[serde(default)]
    windows_notify: bool,
    #[serde(default)]
    wechat_notify: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct ConfigFile {
    #[serde(default)]
    rules: Vec<RuleConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveRuleInput {
    id: Option<String>,
    name: String,
    #[serde(default)]
    group_ids: Vec<String>,
    #[serde(default)]
    people: Vec<String>,
    #[serde(default)]
    triggers: Vec<String>,
    reply_text: String,
    #[serde(default = "default_reply_delay_seconds")]
    reply_delay_seconds: u64,
    #[serde(default = "default_reply_cooldown_minutes")]
    reply_cooldown_minutes: u64,
    #[serde(default = "default_schedule_start")]
    schedule_start: String,
    #[serde(default = "default_schedule_end")]
    schedule_end: String,
    #[serde(default)]
    schedule_auto_start: bool,
    #[serde(default = "default_true")]
    ai_tag: bool,
    #[serde(default)]
    mention_sender: bool,
    #[serde(default)]
    windows_notify: bool,
    #[serde(default)]
    wechat_notify: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuleView {
    id: String,
    name: String,
    group_ids: Vec<String>,
    people: Vec<String>,
    triggers: Vec<String>,
    reply_text: String,
    reply_delay_seconds: u64,
    reply_cooldown_minutes: u64,
    schedule_start: String,
    schedule_end: String,
    schedule_auto_start: bool,
    ai_tag: bool,
    mention_sender: bool,
    windows_notify: bool,
    wechat_notify: bool,
    running: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopNotification {
    title: String,
    body: String,
    windows: bool,
    wechat: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvironmentView {
    dws_available: bool,
    dws_path: Option<String>,
    authenticated: bool,
}

#[derive(Clone, Debug)]
struct DwsRuntime {
    program: PathBuf,
    script: Option<PathBuf>,
    display_path: PathBuf,
}

struct AppState {
    app: tauri::AppHandle,
    data_dir: PathBuf,
    workers: Mutex<HashMap<String, Child>>,
    suppressed_auto_starts: Mutex<HashMap<String, NaiveDate>>,
    lifecycle_ops: Mutex<()>,
    scheduler_stop: Arc<AtomicBool>,
    bus_start: Mutex<()>,
    wechat_login: Arc<Mutex<Option<wechat::LoginSession>>>,
    wechat_poller: Mutex<Option<wechat::Poller>>,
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

#[derive(Debug)]
struct MessageEvent {
    event_type: String,
    message_id: String,
    conversation_id: String,
    sender: String,
    sender_open_dingtalk_id: String,
    content: String,
    occurred_at_ms: u64,
    ai_tagged: bool,
}

enum WorkerSignal {
    Event(EventSource, String),
    Diagnostic(String, String),
    Closed(String),
    Stop,
}

struct Listener {
    child: Child,
    label: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupSearchItem {
    #[serde(default)]
    title: String,
    open_conversation_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupSearchResult {
    #[serde(default)]
    groups: Vec<GroupSearchItem>,
    has_more: Option<bool>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct GroupSearchResponse {
    result: GroupSearchResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonSearchItem {
    #[serde(default)]
    name: String,
    #[serde(default)]
    nick: String,
    #[serde(default)]
    flower_name: Option<String>,
    #[serde(default, deserialize_with = "null_string")]
    user_id: String,
    #[serde(default, alias = "openDingtalkId")]
    open_ding_talk_id: String,
}

fn null_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonSearchResponse {
    #[serde(default)]
    result: Vec<PersonSearchItem>,
    has_more: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupMembersResponse {
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    failed_count: usize,
    #[serde(default)]
    users: Vec<PersonSearchItem>,
}

fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
}

fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONFIG_FILE)
}

fn log_path(data_dir: &Path, rule_id: &str) -> PathBuf {
    data_dir.join(format!("rule-{rule_id}.log"))
}

fn load_config(data_dir: &Path) -> Result<ConfigFile, String> {
    let path = config_path(data_dir);
    if !path.exists() {
        return Ok(ConfigFile::default());
    }
    let text = fs::read_to_string(&path).map_err(|error| format!("读取配置失败：{error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("配置文件格式错误：{error}"))
}

fn save_config(data_dir: &Path, config: &ConfigFile) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|error| format!("创建数据目录失败：{error}"))?;
    let bytes =
        serde_json::to_vec_pretty(config).map_err(|error| format!("序列化配置失败：{error}"))?;
    let path = config_path(data_dir);
    let temporary = data_dir.join(format!("{CONFIG_FILE}.tmp"));
    fs::write(&temporary, bytes).map_err(|error| format!("写入配置失败：{error}"))?;
    if path.exists() {
        fs::remove_file(&path).map_err(|error| format!("替换配置失败：{error}"))?;
    }
    fs::rename(&temporary, &path).map_err(|error| format!("保存配置失败：{error}"))
}

fn append_log(data_dir: &Path, rule_id: &str, message: &str) {
    let _ = fs::create_dir_all(data_dir);
    let path = log_path(data_dir, rule_id);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= LOG_LIMIT_BYTES) {
        let backup = path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(&path, backup);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let line = message.replace(['\r', '\n'], " ");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{timestamp}] {line}");
    }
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

fn parse_clock_minutes(value: &str) -> Result<u16, String> {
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

fn normalize_schedule(start: String, end: String) -> Result<(String, String), String> {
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

fn rule_has_schedule(rule: &RuleConfig) -> bool {
    !rule.schedule_start.is_empty() && !rule.schedule_end.is_empty()
}

fn in_schedule_window(now: u16, start: u16, end: u16) -> bool {
    if start < end {
        now >= start && now < end
    } else {
        now >= start || now < end
    }
}

fn rule_in_schedule_at(rule: &RuleConfig, now: u16) -> bool {
    if !rule_has_schedule(rule) {
        return true;
    }
    let (Ok(start), Ok(end)) = (
        parse_clock_minutes(&rule.schedule_start),
        parse_clock_minutes(&rule.schedule_end),
    ) else {
        return false;
    };
    start != end && in_schedule_window(now, start, end)
}

fn local_minutes_now() -> u16 {
    let now = Local::now();
    (now.hour() * 60 + now.minute()) as u16
}

fn reply_in_cooldown(last_reply_at: Option<Instant>, cooldown_minutes: u64, now: Instant) -> bool {
    cooldown_minutes > 0
        && last_reply_at.is_some_and(|sent| {
            now.saturating_duration_since(sent)
                < Duration::from_secs(cooldown_minutes.saturating_mul(60))
        })
}

fn schedule_window_key(rule: &RuleConfig, date: NaiveDate, now: u16) -> Option<NaiveDate> {
    if !rule_has_schedule(rule) {
        return Some(date);
    }
    let (Ok(start), Ok(end)) = (
        parse_clock_minutes(&rule.schedule_start),
        parse_clock_minutes(&rule.schedule_end),
    ) else {
        return None;
    };
    if !in_schedule_window(now, start, end) {
        return None;
    }
    if start > end && now < end {
        date.pred_opt()
    } else {
        Some(date)
    }
}

fn current_schedule_window_key(rule: &RuleConfig) -> Option<NaiveDate> {
    let now = Local::now();
    schedule_window_key(
        rule,
        now.date_naive(),
        (now.hour() * 60 + now.minute()) as u16,
    )
}

fn rule_should_auto_start(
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

fn validate_rule(input: SaveRuleInput, id: String) -> Result<RuleConfig, String> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 80 {
        return Err("规则名称不能为空，且最多 80 个字符".into());
    }
    let group_ids = normalized_values(input.group_ids, "群条目", 50)?;
    let people = normalized_values(input.people, "人员条目", 50)?;
    let triggers = normalized_values(input.triggers, "触发词", 100)?;
    if group_ids.is_empty() && people.is_empty() {
        return Err("群条目和人员至少填写一项".into());
    }
    for group in &group_ids {
        parse_group(group)?;
    }
    for person in &people {
        parse_person(person)?;
    }
    let reply_text = input.reply_text.trim().to_string();
    if reply_text.chars().count() > 4_000 {
        return Err("自动回复最多 4000 个字符".into());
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
    Ok(RuleConfig {
        id,
        name,
        group_ids,
        people,
        triggers,
        reply_text,
        reply_delay_seconds: input.reply_delay_seconds,
        reply_cooldown_minutes: input.reply_cooldown_minutes,
        schedule_start,
        schedule_end,
        schedule_auto_start: input.schedule_auto_start,
        ai_tag: input.ai_tag,
        mention_sender: input.mention_sender,
        windows_notify: input.windows_notify,
        wechat_notify: input.wechat_notify,
    })
}

fn path_command(name: &str) -> Option<PathBuf> {
    let mut command = Command::new("where.exe");
    command.arg(name);
    hide_window(&mut command);
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn dws_runtime(path: PathBuf) -> Option<DwsRuntime> {
    if !path.is_file() {
        return None;
    }
    let extension = path.extension()?.to_string_lossy();
    if extension.eq_ignore_ascii_case("exe") {
        return Some(DwsRuntime {
            program: path.clone(),
            script: None,
            display_path: path,
        });
    }
    if !extension.eq_ignore_ascii_case("cmd") {
        return None;
    }
    let npm_root = path.parent()?;
    let package_root = npm_root.join("node_modules").join("dingtalk-workspace-cli");
    let vendor = package_root.join("vendor").join("dws.exe");
    if vendor.is_file() {
        return Some(DwsRuntime {
            program: vendor,
            script: None,
            display_path: path,
        });
    }
    let script = package_root.join("bin").join("dws.js");
    if !script.is_file() {
        return None;
    }
    let bundled_node = npm_root.join("node.exe");
    let program = if bundled_node.is_file() {
        bundled_node
    } else {
        path_command("node.exe")?
    };
    Some(DwsRuntime {
        program,
        script: Some(script),
        display_path: path,
    })
}

fn managed_dws_path(data_dir: &Path) -> PathBuf {
    data_dir.join("dws").join("dws.exe")
}

fn find_dws(data_dir: &Path) -> Option<DwsRuntime> {
    if let Some(runtime) = dws_runtime(managed_dws_path(data_dir)) {
        return Some(runtime);
    }
    if let Some(runtime) = env::var_os("DWS_PATH")
        .map(PathBuf::from)
        .and_then(dws_runtime)
    {
        return Some(runtime);
    }
    if let Some(home) = env::var_os("USERPROFILE") {
        let bin = PathBuf::from(home).join(".local").join("bin");
        for name in ["dws.exe", "dws.cmd"] {
            if let Some(runtime) = dws_runtime(bin.join(name)) {
                return Some(runtime);
            }
        }
    }
    if let Some(app_data) = env::var_os("APPDATA")
        && let Some(runtime) = dws_runtime(PathBuf::from(app_data).join("npm").join("dws.cmd"))
    {
        return Some(runtime);
    }
    ["dws.exe", "dws.cmd"]
        .into_iter()
        .find_map(|name| path_command(name).and_then(dws_runtime))
}

fn dws_command(runtime: &DwsRuntime) -> Command {
    let mut command = Command::new(&runtime.program);
    if let Some(script) = &runtime.script {
        command.arg(script);
    }
    command.env_remove("DWS_AGENT_PRODUCT");
    command.env_remove("DWS_EVENT_BUS_READY_FD");
    hide_window(&mut command);
    command
}

fn event_bus_running_json(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    value.pointer("/bus/entry/state").and_then(Value::as_str) == Some("running")
        && value
            .pointer("/bus/entry/holder_pid")
            .and_then(Value::as_u64)
            .is_some_and(|pid| pid > 0)
        && value
            .pointer("/bus/live/source_state/state")
            .and_then(Value::as_str)
            == Some("connected")
}

#[cfg(windows)]
fn event_bus_running(runtime: &DwsRuntime) -> bool {
    dws_command(runtime)
        .args(["event", "status", "--format", "json"])
        .output()
        .is_ok_and(|output| output.status.success() && event_bus_running_json(&output.stdout))
}

#[cfg(windows)]
fn ensure_personal_event_bus(runtime: &DwsRuntime) -> Result<(), String> {
    if event_bus_running(runtime) {
        return Ok(());
    }

    // ponytail: DWS v1.0.57 cannot auto-fork its bus on Windows; remove after upstream fixes it.
    let mut bus = dws_command(runtime)
        .args([
            "event",
            "_bus",
            "--source-kind",
            "personal_stream",
            "--stream-source-id",
            "open",
            "--stream-ticket-mode",
            "normal",
            "--idle-timeout",
            "1m",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("启动 DWS Windows 事件总线失败：{error}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if event_bus_running(runtime) {
            return Ok(());
        }
        if let Some(status) = bus
            .try_wait()
            .map_err(|error| format!("检查 DWS Windows 事件总线失败：{error}"))?
        {
            if event_bus_running(runtime) {
                return Ok(());
            }
            return Err(format!("DWS Windows 事件总线提前退出：{status}"));
        }
        if Instant::now() >= deadline {
            return Err("等待 DWS Windows 事件总线就绪超时".into());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(not(windows))]
fn ensure_personal_event_bus(_runtime: &DwsRuntime) -> Result<(), String> {
    Ok(())
}

fn dws_authenticated(runtime: &DwsRuntime) -> bool {
    let Ok(output) = dws_command(runtime)
        .args(["auth", "status", "-f", "json"])
        .output()
    else {
        return false;
    };
    output.status.success() && auth_status_json(&output.stdout)
}

fn auth_status_json(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| value.get("authenticated")?.as_bool())
        .unwrap_or(false)
}

fn output_error(output: &Output) -> String {
    let raw = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    let text = String::from_utf8_lossy(raw).replace(['\r', '\n'], " ");
    let mut characters: Vec<char> = text.trim().chars().collect();
    if characters.len() > 500 {
        characters = characters.split_off(characters.len() - 500);
    }
    if characters.is_empty() {
        format!("DWS 退出码 {}", output.status)
    } else {
        characters.into_iter().collect()
    }
}

#[tauri::command]
fn environment(state: State<'_, AppState>) -> EnvironmentView {
    let runtime = find_dws(&state.data_dir);
    EnvironmentView {
        dws_available: runtime.is_some(),
        dws_path: runtime
            .as_ref()
            .map(|value| value.display_path.display().to_string()),
        authenticated: runtime.as_ref().is_some_and(dws_authenticated),
    }
}

fn login_dws_blocking(data_dir: &Path) -> Result<(), String> {
    let runtime =
        find_dws(data_dir).ok_or("未找到 DWS，请先安装 DingTalk Workspace CLI v1.0.57+")?;
    let output = dws_command(&runtime)
        .args(["auth", "login", "-f", "json"])
        .output()
        .map_err(|error| format!("启动扫码授权失败：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("扫码授权失败：{}", output_error(&output)))
    }
}

#[cfg(windows)]
fn install_dws_blocking(data_dir: &Path) -> Result<(), String> {
    if find_dws(data_dir).is_some() {
        return Ok(());
    }
    let path = managed_dws_path(data_dir);
    let install_dir = path.parent().ok_or("DWS 安装目录无效")?.to_path_buf();
    fs::create_dir_all(&install_dir).map_err(|error| format!("创建 DWS 安装目录失败：{error}"))?;
    let powershell = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| {
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let mut command = Command::new(powershell);
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            INSTALL_DWS_POWERSHELL,
        ])
        .env("DWS_CURSOR_INSTALL_DIR", &install_dir)
        .env("DWS_CURSOR_DOWNLOAD_URL", DWS_WINDOWS_AMD64_URL)
        .env(
            "DWS_CURSOR_MIRROR_URLS",
            DWS_WINDOWS_AMD64_MIRRORS.join("|"),
        )
        .env("DWS_CURSOR_NPM_TARBALL", DWS_NPM_TARBALL_URL)
        .env("DWS_CURSOR_EXPECTED_SHA", DWS_WINDOWS_AMD64_SHA256);
    hide_window(&mut command);
    let output = command
        .output()
        .map_err(|error| format!("启动 DWS 安装程序失败：{error}"))?;
    if !output.status.success() {
        return Err(format!("安装 DWS 失败：{}", output_error(&output)));
    }
    let runtime = dws_runtime(path.clone()).ok_or("DWS 安装完成但未找到 dws.exe")?;
    let output = dws_command(&runtime)
        .args(["version", "--format", "json"])
        .output()
        .map_err(|error| format!("验证 DWS 安装失败：{error}"))?;
    let installed_version = serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|value| value.get("version")?.as_str().map(str::to_owned));
    if !output.status.success() || installed_version.as_deref() != Some(DWS_VERSION) {
        let _ = fs::remove_file(path);
        return Err("DWS 安装验证失败，已移除无效文件".into());
    }
    if find_dws(data_dir).is_none() {
        let _ = fs::remove_file(path);
        return Err("DWS 安装完成但应用仍无法检测到 dws.exe".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn install_dws_blocking(_data_dir: &Path) -> Result<(), String> {
    Err("一键安装 DWS 目前仅支持 Windows".into())
}

#[tauri::command]
async fn install_dws(state: State<'_, AppState>) -> Result<(), String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || install_dws_blocking(&data_dir))
        .await
        .map_err(|error| format!("DWS 安装任务异常：{error}"))?
}

#[tauri::command]
async fn login_dws(state: State<'_, AppState>) -> Result<(), String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || login_dws_blocking(&data_dir))
        .await
        .map_err(|error| format!("授权任务异常：{error}"))?
}

fn ensure_wechat_poller(state: &AppState) -> Result<(), String> {
    let mut current = state
        .wechat_poller
        .lock()
        .map_err(|_| "微信通知运行状态锁已损坏")?;
    if current.is_none() {
        *current = wechat::start_poller(state.data_dir.clone())?;
    }
    Ok(())
}

#[tauri::command]
fn wechat_status(state: State<'_, AppState>) -> Result<wechat::StatusView, String> {
    wechat::status(&state.data_dir)
}

#[tauri::command]
async fn wechat_start_login(state: State<'_, AppState>) -> Result<wechat::LoginView, String> {
    let data_dir = state.data_dir.clone();
    let login = Arc::clone(&state.wechat_login);
    tauri::async_runtime::spawn_blocking(move || {
        let mut login = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
        wechat::start_login(&data_dir, &mut login)
    })
    .await
    .map_err(|error| format!("微信扫码任务异常：{error}"))?
}

#[tauri::command]
async fn wechat_poll_login(state: State<'_, AppState>) -> Result<wechat::LoginView, String> {
    let data_dir = state.data_dir.clone();
    let login = Arc::clone(&state.wechat_login);
    let view = tauri::async_runtime::spawn_blocking(move || {
        let mut login = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
        wechat::poll_login(&data_dir, &mut login)
    })
    .await
    .map_err(|error| format!("微信扫码轮询异常：{error}"))??;
    if view.authenticated {
        ensure_wechat_poller(&state)?;
    }
    Ok(view)
}

#[tauri::command]
fn wechat_submit_verify_code(
    code: String,
    state: State<'_, AppState>,
) -> Result<wechat::LoginView, String> {
    let mut login = state
        .wechat_login
        .lock()
        .map_err(|_| "微信登录状态锁已损坏")?;
    wechat::submit_verify_code(&mut login, &code)
}

#[tauri::command]
fn wechat_logout(state: State<'_, AppState>) -> Result<(), String> {
    *state
        .wechat_login
        .lock()
        .map_err(|_| "微信登录状态锁已损坏")? = None;
    if let Some(poller) = state
        .wechat_poller
        .lock()
        .map_err(|_| "微信通知运行状态锁已损坏")?
        .take()
    {
        poller.stop();
    }
    wechat::logout(&state.data_dir)
}

fn reap_workers(state: &AppState) -> Result<HashSet<String>, String> {
    let mut workers = state.workers.lock().map_err(|_| "运行状态锁已损坏")?;
    let mut exited = Vec::new();
    workers.retain(|id, child| match child.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            exited.push((id.clone(), format!("监听进程已退出：{status}")));
            false
        }
        Err(error) => {
            exited.push((id.clone(), format!("检查监听进程失败：{error}")));
            false
        }
    });
    let running = workers.keys().cloned().collect();
    drop(workers);
    for (id, message) in exited {
        append_log(&state.data_dir, &id, &message);
    }
    Ok(running)
}

#[tauri::command]
fn list_rules(state: State<'_, AppState>) -> Result<Vec<RuleView>, String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    let running = reap_workers(&state)?;
    Ok(load_config(&state.data_dir)?
        .rules
        .into_iter()
        .map(|rule| RuleView {
            running: running.contains(&rule.id),
            id: rule.id,
            name: rule.name,
            group_ids: rule.group_ids,
            people: rule.people,
            triggers: rule.triggers,
            reply_text: rule.reply_text,
            reply_delay_seconds: rule.reply_delay_seconds,
            reply_cooldown_minutes: rule.reply_cooldown_minutes,
            schedule_start: rule.schedule_start,
            schedule_end: rule.schedule_end,
            schedule_auto_start: rule.schedule_auto_start,
            ai_tag: rule.ai_tag,
            mention_sender: rule.mention_sender,
            windows_notify: rule.windows_notify,
            wechat_notify: rule.wechat_notify,
        })
        .collect())
}

#[tauri::command]
fn save_rule(input: SaveRuleInput, state: State<'_, AppState>) -> Result<String, String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    let mut config = load_config(&state.data_dir)?;
    let id = if let Some(id) = input.id.as_deref() {
        Uuid::parse_str(id).map_err(|_| "规则 ID 无效")?;
        if !config.rules.iter().any(|rule| rule.id == id) {
            return Err("规则不存在".into());
        }
        if reap_workers(&state)?.contains(id) {
            return Err("请先停止规则，再修改配置".into());
        }
        id.to_string()
    } else {
        Uuid::new_v4().to_string()
    };
    let previous_schedule = config.rules.iter().find(|rule| rule.id == id).map(|rule| {
        (
            rule.schedule_start.clone(),
            rule.schedule_end.clone(),
            rule.schedule_auto_start,
        )
    });
    let rule = validate_rule(input, id.clone())?;
    let schedule_changed = previous_schedule.is_none_or(|(start, end, auto_start)| {
        start != rule.schedule_start
            || end != rule.schedule_end
            || auto_start != rule.schedule_auto_start
    });
    if let Some(existing) = config.rules.iter_mut().find(|item| item.id == id) {
        *existing = rule;
    } else {
        config.rules.push(rule);
    }
    save_config(&state.data_dir, &config)?;
    if schedule_changed {
        state
            .suppressed_auto_starts
            .lock()
            .map_err(|_| "自动开启暂停状态锁已损坏")?
            .remove(&id);
    }
    append_log(&state.data_dir, &id, "规则配置已保存");
    Ok(id)
}

fn spawn_worker(state: &AppState, rule_id: &str) -> Result<(), String> {
    Uuid::parse_str(rule_id).map_err(|_| "规则 ID 无效")?;
    let config = load_config(&state.data_dir)?;
    let rule = config
        .rules
        .iter()
        .find(|rule| rule.id == rule_id)
        .ok_or("规则不存在")?;
    let dws =
        find_dws(&state.data_dir).ok_or("未找到 DWS，请先安装 DingTalk Workspace CLI v1.0.57+")?;
    if !dws_authenticated(&dws) {
        return Err("DWS 尚未授权，请先点击“扫码授权”".into());
    }
    {
        let _guard = state
            .bus_start
            .lock()
            .map_err(|_| "DWS 事件总线启动锁已损坏")?;
        ensure_personal_event_bus(&dws)?;
    }
    let mut workers = state.workers.lock().map_err(|_| "运行状态锁已损坏")?;
    if let Some(child) = workers.get_mut(rule_id) {
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Ok(());
        }
        workers.remove(rule_id);
    }
    let executable = env::current_exe().map_err(|error| format!("读取程序路径失败：{error}"))?;
    let mut command = Command::new(executable);
    command
        .arg("--worker")
        .arg(&rule.id)
        .arg(&state.data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_window(&mut command);
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Err("应用正在退出，无法启动规则".into());
    }
    if rule_has_schedule(rule) && !rule_in_schedule_at(rule, local_minutes_now()) {
        return Err(format!(
            "当前不在每日运行时段 {}-{}，无法启动规则",
            rule.schedule_start, rule.schedule_end
        ));
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动监听进程失败：{error}"))?;
    let stdout = child.stdout.take().ok_or("无法读取监听进程通知输出")?;
    let app = state.app.clone();
    let data_dir = state.data_dir.clone();
    let worker_rule_id = rule.id.clone();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let notification: DesktopNotification = match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(error) => {
                    append_log(
                        &data_dir,
                        &worker_rule_id,
                        &format!("忽略无效系统通知：{error}"),
                    );
                    continue;
                }
            };
            if notification.windows {
                match app
                    .notification()
                    .builder()
                    .title(notification.title.clone())
                    .body(notification.body.clone())
                    .show()
                {
                    Ok(()) => append_log(&data_dir, &worker_rule_id, "已请求 Windows 系统通知"),
                    Err(error) => append_log(
                        &data_dir,
                        &worker_rule_id,
                        &format!("Windows 系统通知失败：{}", preview(&error.to_string())),
                    ),
                }
            }
            if notification.wechat {
                match wechat::send_notification(&data_dir, &notification.title, &notification.body)
                {
                    Ok(()) => append_log(&data_dir, &worker_rule_id, "微信通知发送成功"),
                    Err(error) => append_log(
                        &data_dir,
                        &worker_rule_id,
                        &format!("微信通知失败：{}", preview(&error)),
                    ),
                }
            }
        }
    });
    workers.insert(rule.id.clone(), child);
    drop(workers);
    append_log(&state.data_dir, rule_id, "规则监听已启动");
    Ok(())
}

#[tauri::command]
fn start_rule(rule_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Err("应用正在退出，无法启动规则".into());
    }
    let config = load_config(&state.data_dir)?;
    let rule = config
        .rules
        .iter()
        .find(|rule| rule.id == rule_id)
        .ok_or("规则不存在")?;
    if rule_has_schedule(rule) && !rule_in_schedule_at(rule, local_minutes_now()) {
        return Err(format!(
            "当前不在每日运行时段 {}-{}，无法启动规则",
            rule.schedule_start, rule.schedule_end
        ));
    }
    spawn_worker(&state, &rule_id)?;
    state
        .suppressed_auto_starts
        .lock()
        .map_err(|_| "自动开启暂停状态锁已损坏")?
        .remove(&rule_id);
    Ok(())
}

fn force_stop_process_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill.exe");
        command.args(["/PID", &child.id().to_string(), "/T", "/F"]);
        hide_window(&mut command);
        let _ = command.output();
    }
    #[cfg(not(windows))]
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_worker(state: &AppState, rule_id: &str) -> Result<(), String> {
    Uuid::parse_str(rule_id).map_err(|_| "规则 ID 无效")?;
    let mut child = {
        let mut workers = state.workers.lock().map_err(|_| "运行状态锁已损坏")?;
        workers.remove(rule_id)
    };
    let Some(mut child) = child.take() else {
        return Ok(());
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "stop");
    }
    for _ in 0..40 {
        match child.try_wait() {
            Ok(Some(_)) => {
                append_log(&state.data_dir, rule_id, "规则监听已停止");
                return Ok(());
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    force_stop_process_tree(&mut child);
    append_log(&state.data_dir, rule_id, "规则监听已强制停止");
    Ok(())
}

fn reconcile_schedules(state: &AppState) -> Result<(), String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let config = load_config(&state.data_dir)?;
    let running = reap_workers(state)?;
    let suppressed = state
        .suppressed_auto_starts
        .lock()
        .map_err(|_| "自动开启暂停状态锁已损坏")?
        .clone();
    for rule in &config.rules {
        let is_running = running.contains(&rule.id);
        let current_window = current_schedule_window_key(rule);
        if current_window.is_none() && is_running {
            append_log(&state.data_dir, &rule.id, "已超出每日运行时段，自动停止");
            if let Err(error) = stop_worker(state, &rule.id) {
                append_log(
                    &state.data_dir,
                    &rule.id,
                    &format!("定时停止失败：{}", preview(&error)),
                );
            }
        } else if rule_should_auto_start(
            rule,
            is_running,
            suppressed.get(&rule.id).copied(),
            current_window,
        ) {
            match spawn_worker(state, &rule.id) {
                Ok(()) => append_log(&state.data_dir, &rule.id, "已进入每日运行时段，自动启动"),
                Err(error) => append_log(
                    &state.data_dir,
                    &rule.id,
                    &format!("定时启动失败：{}", preview(&error)),
                ),
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn stop_rule(rule_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    let config = load_config(&state.data_dir)?;
    let rule = config
        .rules
        .iter()
        .find(|rule| rule.id == rule_id)
        .ok_or("规则不存在")?;
    let current_window = current_schedule_window_key(rule);
    stop_worker(&state, &rule_id)?;
    if rule.schedule_auto_start
        && let Some(window) = current_window
    {
        state
            .suppressed_auto_starts
            .lock()
            .map_err(|_| "自动开启暂停状态锁已损坏")?
            .insert(rule_id, window);
    }
    Ok(())
}

#[tauri::command]
fn delete_rule(rule_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = state
        .lifecycle_ops
        .lock()
        .map_err(|_| "规则生命周期锁已损坏")?;
    stop_worker(&state, &rule_id)?;
    let mut config = load_config(&state.data_dir)?;
    let count = config.rules.len();
    config.rules.retain(|rule| rule.id != rule_id);
    if config.rules.len() == count {
        return Err("规则不存在".into());
    }
    save_config(&state.data_dir, &config)?;
    state
        .suppressed_auto_starts
        .lock()
        .map_err(|_| "自动开启暂停状态锁已损坏")?
        .remove(&rule_id);
    let _ = fs::remove_file(log_path(&state.data_dir, &rule_id));
    let _ = fs::remove_file(log_path(&state.data_dir, &rule_id).with_extension("log.1"));
    Ok(())
}

#[tauri::command]
fn get_logs(rule_id: String, state: State<'_, AppState>) -> Result<Vec<String>, String> {
    Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
    if !load_config(&state.data_dir)?
        .rules
        .iter()
        .any(|rule| rule.id == rule_id)
    {
        return Err("规则不存在".into());
    }
    let path = log_path(&state.data_dir, &rule_id);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).map_err(|error| format!("读取日志失败：{error}"))?;
    let mut lines: Vec<String> = text.lines().rev().take(100).map(str::to_string).collect();
    lines.reverse();
    Ok(lines)
}

fn parse_group(value: &str) -> Result<(&'static str, String), String> {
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

fn configured_group_id(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.starts_with("name:") {
        None
    } else {
        Some(value.strip_prefix("id:").unwrap_or(value).trim())
    }
}

fn parse_person(value: &str) -> Result<(&'static str, String), String> {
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

fn run_dws_json(runtime: &DwsRuntime, args: &[String], action: &str) -> Result<Value, String> {
    let output = dws_command(runtime)
        .args(args)
        .output()
        .map_err(|error| format!("{action}失败：{error}"))?;
    if !output.status.success() {
        return Err(format!("{action}失败：{}", output_error(&output)));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("{action}返回无效 JSON：{error}"))
}

fn choose_group_id(groups: &[GroupSearchItem], query: &str) -> Result<String, String> {
    let exact: Vec<&GroupSearchItem> = groups
        .iter()
        .filter(|group| group.title.trim().eq_ignore_ascii_case(query.trim()))
        .collect();
    let matches: Vec<&GroupSearchItem> = if exact.is_empty() {
        groups.iter().collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [group] => Ok(group.open_conversation_id.clone()),
        [] => Err(format!(
            "未找到群“{query}”；请确认群名或改用 id:<openConversationId>"
        )),
        _ => Err(format!(
            "群名“{query}”匹配到 {} 个群；请改用 id:<openConversationId>",
            matches.len()
        )),
    }
}

fn resolve_group_name(runtime: &DwsRuntime, query: &str) -> Result<String, String> {
    let mut cursor = "0".to_string();
    let mut seen_cursors = HashSet::from([cursor.clone()]);
    let mut seen_groups = HashSet::new();
    let mut groups = Vec::new();
    for _ in 0..40 {
        let args = vec![
            "chat".into(),
            "search".into(),
            "--query".into(),
            query.into(),
            "--limit".into(),
            "20".into(),
            "--cursor".into(),
            cursor.clone(),
            "--format".into(),
            "json".into(),
        ];
        let value = run_dws_json(runtime, &args, "解析群名")?;
        let page: GroupSearchResponse = serde_json::from_value(value)
            .map_err(|error| format!("解析群名返回格式错误：{error}"))?;
        for group in page.result.groups {
            if seen_groups.insert(group.open_conversation_id.clone()) {
                groups.push(group);
            }
        }
        match page.result.has_more {
            Some(false) => return choose_group_id(&groups, query),
            Some(true) => {}
            None => return Err("解析群名无法确认搜索结果是否完整".into()),
        }
        let next = page
            .result
            .next_cursor
            .filter(|value| !value.trim().is_empty())
            .ok_or("解析群名缺少下一页游标")?;
        if !seen_cursors.insert(next.clone()) {
            return Err("解析群名分页游标重复".into());
        }
        cursor = next;
    }
    Err("解析群名结果过多，请改用 id:<openConversationId>".into())
}

fn choose_person_target(
    people: &[PersonSearchItem],
    query: &str,
) -> Result<(&'static str, String), String> {
    let mut seen = HashSet::new();
    let candidates: Vec<&PersonSearchItem> = people
        .iter()
        .filter(|person| !person.user_id.is_empty() || !person.open_ding_talk_id.is_empty())
        .filter(|person| {
            let key = if person.user_id.is_empty() {
                &person.open_ding_talk_id
            } else {
                &person.user_id
            };
            seen.insert(key.clone())
        })
        .collect();
    let exact: Vec<&PersonSearchItem> = candidates
        .iter()
        .copied()
        .filter(|person| {
            [
                person.name.as_str(),
                person.nick.as_str(),
                person.flower_name.as_deref().unwrap_or_default(),
            ]
            .into_iter()
            .any(|name| !name.is_empty() && name.trim().eq_ignore_ascii_case(query.trim()))
        })
        .collect();
    let matches = if exact.is_empty() { candidates } else { exact };
    let person = match matches.as_slice() {
        [person] => *person,
        [] => return Err(format!("未找到人员“{query}”；请确认姓名/昵称或改用稳定 ID")),
        _ => {
            return Err(format!(
                "人员“{query}”匹配到 {} 人；请改用 user:<userId> 或 open:<openDingTalkId>",
                matches.len()
            ));
        }
    };
    if person.user_id.is_empty() {
        Ok(("--open-dingtalk-id", person.open_ding_talk_id.clone()))
    } else {
        Ok(("--user", person.user_id.clone()))
    }
}

fn choose_group_person_targets(
    people: &[PersonSearchItem],
    query: &str,
) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let matches: Vec<String> = people
        .iter()
        .filter(|person| {
            [
                person.name.as_str(),
                person.nick.as_str(),
                person.flower_name.as_deref().unwrap_or_default(),
            ]
            .into_iter()
            .any(|name| !name.is_empty() && name.trim().eq_ignore_ascii_case(query.trim()))
        })
        .filter_map(|person| {
            let id = person.open_ding_talk_id.trim();
            (!id.is_empty() && seen.insert(id)).then(|| id.to_owned())
        })
        .collect();
    if matches.is_empty() {
        Err(format!("未在监控群成员中找到人员“{query}”"))
    } else {
        Ok(matches)
    }
}

fn resolve_person_query(
    runtime: &DwsRuntime,
    query: &str,
) -> Result<(&'static str, String), String> {
    let args = vec![
        "contact".into(),
        "user".into(),
        "search".into(),
        "--query".into(),
        query.into(),
        "--format".into(),
        "json".into(),
    ];
    let value = run_dws_json(runtime, &args, "解析人员")?;
    let response: PersonSearchResponse =
        serde_json::from_value(value).map_err(|error| format!("解析人员返回格式错误：{error}"))?;
    if response.has_more == Some(true)
        || (response.result.len() >= 20 && response.has_more != Some(false))
    {
        return Err("人员搜索结果不完整，请改用 user:<userId> 或 open:<openDingTalkId>".into());
    }
    choose_person_target(&response.result, query)
}

fn load_group_people(
    runtime: &DwsRuntime,
    group_ids: &[String],
) -> Result<Vec<PersonSearchItem>, String> {
    let mut people = Vec::new();
    for group_id in group_ids {
        let args = vec![
            "chat".into(),
            "+chat-members-list".into(),
            "--conversation-id".into(),
            group_id.clone(),
            "--member-types".into(),
            "user".into(),
            "--page-limit".into(),
            "50".into(),
            "--format".into(),
            "json".into(),
        ];
        let value = run_dws_json(runtime, &args, "解析群成员")?;
        let response: GroupMembersResponse = serde_json::from_value(value)
            .map_err(|error| format!("解析群成员返回格式错误：{error}"))?;
        if !response.complete || response.failed_count > 0 {
            return Err(format!(
                "群 {group_id} 的成员列表不完整，无法可靠解析指定人员"
            ));
        }
        people.extend(response.users);
    }
    Ok(people)
}

fn spawn_listener(
    dws: &DwsRuntime,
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
                        .send(WorkerSignal::Event(source.clone(), line))
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = event_sender.send(WorkerSignal::Diagnostic(
                        source.label.clone(),
                        format!("读取事件失败：{error}"),
                    ));
                    break;
                }
            }
        }
        let _ = event_sender.send(WorkerSignal::Closed(source.label));
    });
    let diagnostic_sender = sender;
    let diagnostic_label = label.clone();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                let _ = diagnostic_sender
                    .send(WorkerSignal::Diagnostic(diagnostic_label.clone(), line));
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

fn normalized_key(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(character, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Object(map) => map
            .iter()
            .find(|(key, _)| matches!(normalized_key(key).as_str(), "text" | "content"))
            .and_then(|(_, value)| value_text(value)),
        _ => None,
    }
}

fn find_field(value: &Value, names: &[&str]) -> Option<String> {
    let wanted: HashSet<String> = names.iter().map(|name| normalized_key(name)).collect();
    fn search(value: &Value, wanted: &HashSet<String>) -> Option<String> {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    if wanted.contains(&normalized_key(key))
                        && let Some(text) = value_text(value)
                    {
                        return Some(text);
                    }
                }
                map.values().find_map(|value| search(value, wanted))
            }
            Value::Array(values) => values.iter().find_map(|value| search(value, wanted)),
            _ => None,
        }
    }
    search(value, &wanted)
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

fn parse_event(line: &str) -> Result<MessageEvent, String> {
    let value: Value = serde_json::from_str(line).map_err(|error| format!("无效 JSON：{error}"))?;
    let value = nested_payload(value);
    let occurred_at_ms = find_field(&value, &["event_time", "eventTime"])
        .or_else(|| find_field(&value, &["timestamp"]))
        .and_then(|value| value.parse().ok())
        .ok_or("事件缺少有效的 event_time 或 timestamp")?;
    let event = MessageEvent {
        event_type: find_field(&value, &["type", "event_type", "eventType"]).unwrap_or_default(),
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
        content: find_field(&value, &["content", "text", "messageContent"]).unwrap_or_default(),
        occurred_at_ms,
        ai_tagged: has_ai_marker(&value),
    };
    if event.message_id.is_empty()
        || event.conversation_id.is_empty()
        || event.sender_open_dingtalk_id.is_empty()
    {
        return Err("事件缺少 message_id、conversation_id 或 sender_open_dingtalk_id".into());
    }
    Ok(event)
}

fn is_new_event(event: &MessageEvent, worker_started_at_ms: u64) -> bool {
    event.occurred_at_ms >= worker_started_at_ms
}

fn rule_matches(rule: &RuleConfig, source: &EventSource, event: &MessageEvent) -> bool {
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
    if rule.triggers.is_empty() {
        return true;
    }
    let content = event.content.to_lowercase();
    rule.triggers
        .iter()
        .any(|trigger| content.contains(&trigger.to_lowercase()))
}

fn reply_command(
    dws: &DwsRuntime,
    rule: &RuleConfig,
    event: &MessageEvent,
    source: &EventSource,
) -> Command {
    let is_group = source.kind == SourceKind::Group || !rule.group_ids.is_empty();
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
        .arg(&rule.reply_text)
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

fn reply_message(
    dws: &DwsRuntime,
    rule: &RuleConfig,
    event: &MessageEvent,
    source: &EventSource,
) -> Result<(), String> {
    let output = reply_command(dws, rule, event, source)
        .output()
        .map_err(|error| format!("执行 DWS 回复失败：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(output_error(&output))
    }
}

fn preview(value: &str) -> String {
    let mut result: String = value.chars().take(120).collect();
    if value.chars().count() > 120 {
        result.push('…');
    }
    result.replace(['\r', '\n'], " ")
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
    fn fnv1a(bytes: impl Iterator<Item = u8>, seed: u64) -> u64 {
        bytes.fold(seed, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }
    let input = format!("{rule_id}:{event_id}");
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&fnv1a(input.bytes(), 0xcbf2_9ce4_8422_2325).to_be_bytes());
    bytes[8..].copy_from_slice(&fnv1a(input.bytes().rev(), 0x8422_2325_cbf2_9ce4).to_be_bytes());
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

pub fn run_worker(rule_id: &str, data_directory: &str) {
    let worker_started_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let data_dir = PathBuf::from(data_directory);
    let config = match load_config(&data_dir) {
        Ok(config) => config,
        Err(error) => {
            append_log(&data_dir, rule_id, &error);
            return;
        }
    };
    let Some(mut rule) = config.rules.into_iter().find(|rule| rule.id == rule_id) else {
        append_log(&data_dir, rule_id, "规则不存在，监听退出");
        return;
    };
    let Some(dws) = find_dws(&data_dir) else {
        append_log(&data_dir, rule_id, "未找到 DWS，监听退出");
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

    let mut resolved_people: Vec<(String, &'static str, String)> = Vec::new();
    if !rule.people.is_empty() {
        let mut resolved_groups = Vec::with_capacity(rule.group_ids.len());
        for group in &rule.group_ids {
            let (flag, target) = match parse_group(group) {
                Ok(value) => value,
                Err(error) => {
                    append_log(&data_dir, rule_id, &error);
                    return;
                }
            };
            let target = if flag == "--chat-query" {
                match resolve_group_name(&dws, &target) {
                    Ok(value) => value,
                    Err(error) => {
                        append_log(&data_dir, rule_id, &error);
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
                    append_log(&data_dir, rule_id, &error);
                    return;
                }
            }
        }
        let group_people = if !rule.group_ids.is_empty()
            && parsed_people
                .iter()
                .any(|(_, flag, _)| *flag == "--user-query")
        {
            match load_group_people(&dws, &rule.group_ids) {
                Ok(people) => people,
                Err(error) => {
                    append_log(&data_dir, rule_id, &error);
                    return;
                }
            }
        } else {
            Vec::new()
        };

        for (person, flag, target) in parsed_people {
            if flag == "--user-query" && !rule.group_ids.is_empty() {
                match choose_group_person_targets(&group_people, &target) {
                    Ok(targets) => {
                        for target in targets {
                            resolved_people.push((person.clone(), "--open-dingtalk-id", target));
                        }
                    }
                    Err(error) => {
                        append_log(&data_dir, rule_id, &error);
                        return;
                    }
                }
                continue;
            }
            let (flag, target) = if flag == "--user-query" {
                match resolve_person_query(&dws, &target) {
                    Ok(value) => value,
                    Err(error) => {
                        append_log(&data_dir, rule_id, &error);
                        return;
                    }
                }
            } else {
                (flag, target)
            };
            resolved_people.push((person, flag, target));
        }
    }

    let mut listeners = Vec::new();
    if rule.people.is_empty() {
        for group in &rule.group_ids {
            let (flag, target) = match parse_group(group) {
                Ok(value) => value,
                Err(error) => {
                    append_log(&data_dir, rule_id, &error);
                    stop_listeners(&mut listeners);
                    return;
                }
            };
            let source = EventSource {
                kind: SourceKind::Group,
                target: group.clone(),
                label: format!("群 {group}"),
            };
            let args = [
                "event".to_string(),
                "+listen-im".to_string(),
                "--kind".to_string(),
                "group".to_string(),
                flag.to_string(),
                target,
                "--events".to_string(),
                "message".to_string(),
                "--format".to_string(),
                "ndjson".to_string(),
            ];
            match spawn_listener(&dws, &args, source, sender.clone()) {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    append_log(&data_dir, rule_id, &error);
                    stop_listeners(&mut listeners);
                    return;
                }
            }
        }
    } else {
        for (person, flag, id) in resolved_people {
            let source = EventSource {
                kind: SourceKind::Person,
                target: person.clone(),
                label: format!("人员 {person}"),
            };
            let args = [
                "event".to_string(),
                "consume".to_string(),
                "user_im_message_receive_user".to_string(),
                flag.to_string(),
                id,
                "--flatten".to_string(),
                "-f".to_string(),
                "ndjson".to_string(),
            ];
            match spawn_listener(&dws, &args, source, sender.clone()) {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    append_log(&data_dir, rule_id, &error);
                    stop_listeners(&mut listeners);
                    return;
                }
            }
        }
    }
    append_log(
        &data_dir,
        rule_id,
        &format!("已启动 {} 个 DWS 事件监听器", listeners.len()),
    );

    let mut recent_order = VecDeque::new();
    let mut recent_messages = HashSet::new();
    let mut recent_replies: VecDeque<(String, String, Instant)> = VecDeque::new();
    let mut last_successful_reply_at = None;
    // ponytail: one ordered queue is enough because every message uses the rule's fixed delay.
    let mut pending_replies: VecDeque<(Instant, EventSource, MessageEvent)> = VecDeque::new();
    let mut history_notice_written = false;
    let mut should_stop = false;
    while !should_stop {
        if stop_requested.load(Ordering::Acquire) {
            break;
        }
        while pending_replies
            .front()
            .is_some_and(|(due, _, _)| *due <= Instant::now())
        {
            if stop_requested.load(Ordering::Acquire) {
                should_stop = true;
                break;
            }
            let (_, source, event) = pending_replies.pop_front().expect("已检查待发送队列");
            if !rule_in_schedule_at(&rule, local_minutes_now()) {
                append_log(&data_dir, rule_id, "发送时已超出每日运行时段，取消自动回复");
                continue;
            }
            if reply_in_cooldown(
                last_successful_reply_at,
                rule.reply_cooldown_minutes,
                Instant::now(),
            ) {
                append_log(
                    &data_dir,
                    rule_id,
                    &format!(
                        "自动回复冷却中（{} 分钟），已跳过本次回复",
                        rule.reply_cooldown_minutes
                    ),
                );
                continue;
            }
            match reply_message(&dws, &rule, &event, &source) {
                Ok(()) => {
                    let sent_at = Instant::now();
                    last_successful_reply_at = Some(sent_at);
                    recent_replies.push_back((
                        event.conversation_id,
                        rule.reply_text.clone(),
                        sent_at,
                    ));
                    append_log(&data_dir, rule_id, "自动回复成功");
                }
                Err(error) => append_log(
                    &data_dir,
                    rule_id,
                    &format!("自动回复失败：{}", preview(&error)),
                ),
            }
        }
        if should_stop {
            break;
        }
        let wait = pending_replies
            .front()
            .map(|(due, _, _)| {
                due.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(500))
            })
            .unwrap_or(Duration::from_millis(500));
        match receiver.recv_timeout(wait) {
            Ok(WorkerSignal::Stop) => should_stop = true,
            Ok(WorkerSignal::Closed(label)) => {
                append_log(&data_dir, rule_id, &format!("{label} 监听已断开，规则停止"));
                should_stop = true;
            }
            Ok(WorkerSignal::Diagnostic(label, line)) => {
                let important = line.contains("ready")
                    || line.to_lowercase().contains("error")
                    || line.contains("失败")
                    || line.contains("退出");
                if important {
                    append_log(&data_dir, rule_id, &format!("{label}: {}", preview(&line)));
                }
            }
            Ok(WorkerSignal::Event(source, line)) => {
                let event = match parse_event(&line) {
                    Ok(event) => event,
                    Err(error) => {
                        append_log(&data_dir, rule_id, &format!("忽略无法解析的事件：{error}"));
                        continue;
                    }
                };
                if !is_new_event(&event, worker_started_at_ms) {
                    if !history_notice_written {
                        append_log(&data_dir, rule_id, "已忽略规则启动前的历史消息");
                        history_notice_written = true;
                    }
                    continue;
                }
                let message_key = event.message_id.clone();
                if !recent_messages.insert(message_key.clone()) {
                    continue;
                }
                recent_order.push_back(message_key);
                if recent_order.len() > RECENT_MESSAGE_LIMIT
                    && let Some(oldest) = recent_order.pop_front()
                {
                    recent_messages.remove(&oldest);
                }
                recent_replies.retain(|(_, _, sent)| sent.elapsed() <= RECENT_REPLY_TTL);
                let is_own_recent_reply = recent_replies.iter().any(|(conversation, text, _)| {
                    conversation == &event.conversation_id && text == &event.content
                });
                if is_own_recent_reply || !rule_matches(&rule, &source, &event) {
                    continue;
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
                if rule.windows_notify || rule.wechat_notify {
                    match serde_json::to_string(&notification) {
                        Ok(line) => println!("{line}"),
                        Err(error) => {
                            append_log(&data_dir, rule_id, &format!("通知请求序列化失败：{error}"))
                        }
                    }
                }
                if rule.reply_text.is_empty() {
                    append_log(&data_dir, rule_id, "自动回复为空，已记录命中但未发送消息");
                    continue;
                }
                if reply_in_cooldown(
                    last_successful_reply_at,
                    rule.reply_cooldown_minutes,
                    Instant::now(),
                ) {
                    append_log(
                        &data_dir,
                        rule_id,
                        &format!(
                            "自动回复冷却中（{} 分钟），已跳过本次回复",
                            rule.reply_cooldown_minutes
                        ),
                    );
                    continue;
                }
                if rule.reply_delay_seconds > 0 {
                    append_log(
                        &data_dir,
                        rule_id,
                        &format!("自动回复将在 {} 秒后发送", rule.reply_delay_seconds),
                    );
                }
                pending_replies.push_back((
                    Instant::now() + Duration::from_secs(rule.reply_delay_seconds),
                    source,
                    event,
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for listener in &mut listeners {
                    if let Ok(Some(status)) = listener.child.try_wait() {
                        append_log(
                            &data_dir,
                            rule_id,
                            &format!("{} 监听进程退出：{status}", listener.label),
                        );
                        should_stop = true;
                        break;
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
    stop_listeners(&mut listeners);
    append_log(&data_dir, rule_id, "工作进程已退出");
}

fn stop_all_workers(state: &AppState) {
    let ids: Vec<String> = state
        .workers
        .lock()
        .map(|workers| workers.keys().cloned().collect())
        .unwrap_or_default();
    for id in ids {
        let _ = stop_worker(state, &id);
    }
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|error| format!("读取应用数据目录失败：{error}"))?;
            fs::create_dir_all(&data_dir)?;
            let wechat_poller = wechat::start_poller(data_dir.clone()).unwrap_or(None);
            let state = AppState {
                app: app.handle().clone(),
                data_dir,
                workers: Mutex::new(HashMap::new()),
                suppressed_auto_starts: Mutex::new(HashMap::new()),
                lifecycle_ops: Mutex::new(()),
                scheduler_stop: Arc::new(AtomicBool::new(false)),
                bus_start: Mutex::new(()),
                wechat_login: Arc::new(Mutex::new(None)),
                wechat_poller: Mutex::new(wechat_poller),
            };
            let scheduler_stop = state.scheduler_stop.clone();
            app.manage(state);
            let scheduler_app = app.handle().clone();
            thread::spawn(move || {
                loop {
                    if scheduler_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let state = scheduler_app.state::<AppState>();
                    let _ = reconcile_schedules(&state);
                    thread::sleep(Duration::from_secs(60));
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            environment,
            install_dws,
            login_dws,
            wechat_status,
            wechat_start_login,
            wechat_poll_login,
            wechat_submit_verify_code,
            wechat_logout,
            list_rules,
            save_rule,
            delete_rule,
            start_rule,
            stop_rule,
            get_logs
        ])
        .build(tauri::generate_context!())
        .expect("error while building DingTalk Auto Reply");
    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
            let state = app_handle.state::<AppState>();
            state.scheduler_stop.store(true, Ordering::Release);
            let _lifecycle = state.lifecycle_ops.lock().ok();
            stop_all_workers(&state);
            if let Ok(mut poller) = state.wechat_poller.lock()
                && let Some(poller) = poller.as_mut()
            {
                poller.stop();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> RuleConfig {
        RuleConfig {
            id: Uuid::new_v4().to_string(),
            name: "测试规则".into(),
            group_ids: vec!["cid-test".into()],
            people: vec!["open:Di-test".into()],
            triggers: vec!["报价".into(), "URGENT".into()],
            reply_text: "收到".into(),
            reply_delay_seconds: 0,
            reply_cooldown_minutes: 0,
            schedule_start: String::new(),
            schedule_end: String::new(),
            schedule_auto_start: false,
            ai_tag: true,
            mention_sender: false,
            windows_notify: false,
            wechat_notify: false,
        }
    }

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

        let mut scheduled = rule();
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
    fn reply_cooldown_ends_at_the_configured_boundary() {
        let sent = Instant::now();
        assert!(!reply_in_cooldown(None, 5, sent));
        assert!(!reply_in_cooldown(Some(sent), 0, sent));
        assert!(reply_in_cooldown(
            Some(sent),
            5,
            sent + Duration::from_secs(299)
        ));
        assert!(!reply_in_cooldown(
            Some(sent),
            5,
            sent + Duration::from_secs(300)
        ));
    }

    #[test]
    fn reply_command_uses_configured_text_and_switches() {
        let mut rule = rule();
        rule.reply_text = "自动回复".into();
        rule.ai_tag = false;
        rule.mention_sender = true;
        let event = MessageEvent {
            event_type: "user_im_message_receive_group".into(),
            message_id: "msg".into(),
            conversation_id: "cid".into(),
            sender: "张三".into(),
            sender_open_dingtalk_id: "Di-test".into(),
            content: "消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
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
            content: "新消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
        };
        let notification = notification_for(&rule(), &event);
        assert_eq!(notification.body, "Di-test\n新消息");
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
                reply_text: "".into(),
                reply_delay_seconds: 0,
                reply_cooldown_minutes: 0,
                schedule_start: String::new(),
                schedule_end: String::new(),
                schedule_auto_start: false,
                ai_tag: true,
                mention_sender: false,
                windows_notify: true,
                wechat_notify: false,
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
                reply_text: "收到".into(),
                reply_delay_seconds: MAX_REPLY_DELAY_SECONDS,
                reply_cooldown_minutes: MAX_REPLY_COOLDOWN_MINUTES,
                schedule_start: "08:00".into(),
                schedule_end: "22:00".into(),
                schedule_auto_start: true,
                ai_tag: true,
                mention_sender: false,
                windows_notify: false,
                wechat_notify: false,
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
                    reply_text: "收到".into(),
                    reply_delay_seconds: MAX_REPLY_DELAY_SECONDS + 1,
                    reply_cooldown_minutes: 0,
                    schedule_start: String::new(),
                    schedule_end: String::new(),
                    schedule_auto_start: false,
                    ai_tag: true,
                    mention_sender: false,
                    windows_notify: false,
                    wechat_notify: false,
                },
                "rule-3".into(),
            )
            .is_err()
        );
    }

    #[test]
    fn natural_targets_prefer_exact_group_and_nickname() {
        let groups: GroupSearchResponse = serde_json::from_str(
            r#"{"result":{"groups":[{"title":"项目冲刺-归档","openConversationId":"cid-old"},{"title":"项目冲刺","openConversationId":"cid-current"}],"hasMore":false}}"#,
        )
        .unwrap();
        assert_eq!(
            choose_group_id(&groups.result.groups, "项目冲刺").unwrap(),
            "cid-current"
        );

        let people: PersonSearchResponse = serde_json::from_str(
            r#"{"result":[{"flowerName":null,"name":"李董","nick":"李董","openDingTalkId":"DQL0BbQvAS0rqQnY7MiSO6R6nVbOFiPoyiPw","title":"","userId":"5063524727853717"},{"name":"张小三","nick":"小张","userId":"user-2","openDingTalkId":"Di-2"},{"name":"外部联系人","nick":"外部","flowerName":null,"userId":null,"openDingTalkId":"Di-external"}],"success":true}"#,
        )
        .unwrap();
        assert_eq!(
            choose_person_target(&people.result, "李董").unwrap(),
            ("--user", "5063524727853717".into())
        );
        assert_eq!(
            choose_person_target(&people.result, "小张").unwrap(),
            ("--user", "user-2".into())
        );
        assert_eq!(
            choose_person_target(&people.result, "外部").unwrap(),
            ("--open-dingtalk-id", "Di-external".into())
        );

        let members: GroupMembersResponse = serde_json::from_str(
            r#"{"complete":true,"failedCount":0,"users":[{"name":"李董","nick":"李董","openDingtalkId":"Di-one","role":"群主"},{"name":"李董","nick":"李董","openDingtalkId":"Di-two","role":"普通成员"},{"name":"李董","nick":"李董","openDingtalkId":"Di-one","role":"普通成员"},{"name":"句号用户","nick":".","openDingtalkId":"Di-dot","role":"普通成员"}]}"#,
        )
        .unwrap();
        assert_eq!(
            choose_group_person_targets(&members.users, "李董").unwrap(),
            vec!["Di-one", "Di-two"]
        );
        assert_eq!(
            choose_group_person_targets(&members.users, ".").unwrap(),
            vec!["Di-dot"]
        );
    }

    #[test]
    fn named_group_listener_matches_its_resolved_conversation() {
        let mut rule = rule();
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
            content: "任意消息".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
        };
        assert!(rule_matches(&rule, &source, &event));
    }

    #[test]
    fn group_person_and_trigger_must_all_match() {
        let rule = rule();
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
            content: "URGENT：请报价".into(),
            occurred_at_ms: 1,
            ai_tagged: false,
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
    fn idempotency_key_is_a_stable_uuid() {
        let first = idempotency_uuid("rule-1", "event-1");
        assert_eq!(first, idempotency_uuid("rule-1", "event-1"));
        assert_ne!(first, idempotency_uuid("rule-1", "event-2"));
        assert!(Uuid::parse_str(&first).is_ok());
    }

    #[test]
    fn detects_official_npm_shim_without_shell() {
        let root = env::temp_dir().join(format!("dws-shim-test-{}", Uuid::new_v4()));
        let package_dir = root.join("node_modules").join("dingtalk-workspace-cli");
        let script_dir = package_dir.join("bin");
        let vendor_dir = package_dir.join("vendor");
        fs::create_dir_all(&script_dir).unwrap();
        fs::create_dir_all(&vendor_dir).unwrap();
        fs::write(root.join("node.exe"), []).unwrap();
        fs::write(root.join("dws.cmd"), []).unwrap();
        fs::write(script_dir.join("dws.js"), []).unwrap();
        fs::write(vendor_dir.join("dws.exe"), []).unwrap();

        let runtime = dws_runtime(root.join("dws.cmd")).unwrap();
        assert_eq!(runtime.program, vendor_dir.join("dws.exe"));
        assert_eq!(runtime.script, None);

        fs::remove_file(vendor_dir.join("dws.exe")).unwrap();
        let runtime = dws_runtime(root.join("dws.cmd")).unwrap();
        assert_eq!(runtime.program, root.join("node.exe"));
        assert_eq!(runtime.script, Some(script_dir.join("dws.js")));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auth_status_uses_json_flag_not_exit_code() {
        assert!(!auth_status_json(br#"{"authenticated":false}"#));
        assert!(auth_status_json(br#"{"authenticated":true}"#));
        assert!(!auth_status_json(b"not json"));
    }

    #[test]
    fn event_bus_status_requires_a_connected_live_process() {
        let running = br#"{"bus":{"entry":{"holder_pid":123,"state":"running"},"live":{"source_state":{"state":"connected"}}}}"#;
        let stopped = br#"{"bus":{"entry":{"holder_pid":0,"state":"not_running"}}}"#;
        assert!(event_bus_running_json(running));
        assert!(!event_bus_running_json(stopped));
    }

    #[test]
    fn dws_installer_is_pinned_to_the_verified_release() {
        assert!(DWS_WINDOWS_AMD64_URL.contains(DWS_VERSION));
        assert_eq!(DWS_WINDOWS_AMD64_SHA256.len(), 64);
        assert!(INSTALL_DWS_POWERSHELL.contains("Get-FileHash"));
        assert!(INSTALL_DWS_POWERSHELL.contains("DWS_CURSOR_MIRROR_URLS"));
        assert!(INSTALL_DWS_POWERSHELL.contains("DWS_CURSOR_NPM_TARBALL"));
        assert!(DWS_NPM_TARBALL_URL.contains("dingtalk-workspace-cli-1.0.57.tgz"));
        assert!(!DWS_WINDOWS_AMD64_MIRRORS.is_empty());
        for url in DWS_WINDOWS_AMD64_MIRRORS {
            assert!(url.contains("1.0.57"));
            assert!(url.ends_with("dws-windows-amd64.zip"));
        }
    }

    #[test]
    fn app_managed_dws_is_discovered() {
        let data_dir = env::temp_dir().join(format!("managed-dws-test-{}", Uuid::new_v4()));
        let path = managed_dws_path(&data_dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, []).unwrap();

        let runtime = find_dws(&data_dir).unwrap();
        assert_eq!(runtime.program, path);
        assert_eq!(runtime.display_path, runtime.program);

        fs::remove_dir_all(data_dir).unwrap();
    }
}
