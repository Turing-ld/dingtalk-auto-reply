use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    env,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::{fs, os::windows::process::CommandExt};

use crate::config::parse_group;

#[cfg(any(windows, test))]
const DWS_VERSION: &str = "v1.0.57";
#[cfg(any(windows, test))]
const DWS_WINDOWS_AMD64_URL: &str = "https://github.com/DingTalk-Real-AI/dingtalk-workspace-cli/releases/download/v1.0.57/dws-windows-amd64.zip";
#[cfg(any(windows, test))]
const DWS_WINDOWS_AMD64_MIRRORS: &[&str] = &[
    "https://cdn.jsdelivr.net/npm/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
    "https://unpkg.com/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
];
#[cfg(any(windows, test))]
const DWS_NPM_TARBALL_URL: &str =
    "https://registry.npmmirror.com/dingtalk-workspace-cli/-/dingtalk-workspace-cli-1.0.57.tgz";
#[cfg(any(windows, test))]
const DWS_WINDOWS_AMD64_SHA256: &str =
    "db574ed014217f871acafed95bc0dd9ed760bae032601259b985465907791990";
#[cfg(any(windows, test))]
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

#[derive(Clone, Debug)]
pub(crate) struct DwsRuntime {
    pub(crate) program: PathBuf,
    pub(crate) script: Option<PathBuf>,
    pub(crate) display_path: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DwsAuthInfo {
    pub(crate) authenticated: bool,
    pub(crate) account_name: Option<String>,
    pub(crate) corp_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CliAccessReport {
    pub(crate) status: String,
    pub(crate) message: String,
    pub(crate) detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupCandidate {
    pub(crate) title: String,
    pub(crate) open_conversation_id: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonCandidate {
    pub(crate) name: String,
    pub(crate) nick: String,
    pub(crate) flower_name: String,
    pub(crate) user_id: String,
    pub(crate) open_ding_talk_id: String,
    pub(crate) source: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupSearchItem {
    #[serde(default)]
    pub(crate) title: String,
    pub(crate) open_conversation_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupSearchResult {
    #[serde(default)]
    pub(crate) groups: Vec<GroupSearchItem>,
    pub(crate) has_more: Option<bool>,
    pub(crate) next_cursor: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct GroupSearchResponse {
    pub(crate) result: GroupSearchResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonSearchItem {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) nick: String,
    #[serde(default)]
    pub(crate) flower_name: Option<String>,
    #[serde(default, deserialize_with = "null_string")]
    pub(crate) user_id: String,
    #[serde(default, alias = "openDingtalkId")]
    pub(crate) open_ding_talk_id: String,
}

fn null_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonSearchResponse {
    #[serde(default)]
    pub(crate) result: Vec<PersonSearchItem>,
    pub(crate) has_more: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupMembersResponse {
    #[serde(default)]
    pub(crate) complete: bool,
    #[serde(default)]
    pub(crate) failed_count: usize,
    #[serde(default)]
    pub(crate) users: Vec<PersonSearchItem>,
}

pub(crate) fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    #[cfg(not(windows))]
    let _ = command;
}

pub(crate) fn normalized_key(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(character, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

pub(crate) fn value_text(value: &Value) -> Option<String> {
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

pub(crate) fn find_field(value: &Value, names: &[&str]) -> Option<String> {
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

pub(crate) fn find_bool_field(value: &Value, names: &[&str]) -> Option<bool> {
    let wanted: HashSet<String> = names.iter().map(|name| normalized_key(name)).collect();
    fn search(value: &Value, wanted: &HashSet<String>) -> Option<bool> {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    if wanted.contains(&normalized_key(key)) {
                        if let Some(flag) = value.as_bool() {
                            return Some(flag);
                        }
                        if let Some(text) = value.as_str() {
                            match text.trim().to_ascii_lowercase().as_str() {
                                "true" => return Some(true),
                                "false" => return Some(false),
                                _ => {}
                            }
                        }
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

pub(crate) fn dws_runtime(path: PathBuf) -> Option<DwsRuntime> {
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

pub(crate) fn managed_dws_path(data_dir: &Path) -> PathBuf {
    data_dir.join("dws").join("dws.exe")
}

pub(crate) fn find_dws(data_dir: &Path) -> Option<DwsRuntime> {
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

pub(crate) fn dws_command(runtime: &DwsRuntime) -> Command {
    let mut command = Command::new(&runtime.program);
    if let Some(script) = &runtime.script {
        command.arg(script);
    }
    command.env_remove("DWS_AGENT_PRODUCT");
    command.env_remove("DWS_EVENT_BUS_READY_FD");
    hide_window(&mut command);
    command
}

#[cfg(any(windows, test))]
pub(crate) fn event_bus_running_json(bytes: &[u8]) -> bool {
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
pub(crate) fn ensure_personal_event_bus(runtime: &DwsRuntime) -> Result<(), String> {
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
pub(crate) fn ensure_personal_event_bus(_runtime: &DwsRuntime) -> Result<(), String> {
    Ok(())
}

pub(crate) fn parse_auth_info_json(bytes: &[u8]) -> DwsAuthInfo {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return DwsAuthInfo::default();
    };
    let authenticated = value
        .get("authenticated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !authenticated {
        return DwsAuthInfo::default();
    }
    let account_name = find_field(
        &value,
        &[
            "user_name",
            "userName",
            "nick",
            "name",
            "display_name",
            "displayName",
            "user_id",
            "userId",
        ],
    )
    .map(|value| value.trim().to_owned())
    .filter(|value| !value.is_empty());
    let corp_name = find_field(
        &value,
        &[
            "corp_name",
            "corpName",
            "org_name",
            "orgName",
            "tenant_name",
            "tenantName",
            "corp_id",
            "corpId",
        ],
    )
    .map(|value| value.trim().to_owned())
    .filter(|value| !value.is_empty());
    DwsAuthInfo {
        authenticated: true,
        account_name,
        corp_name,
    }
}

pub(crate) fn dws_auth_info(runtime: &DwsRuntime) -> DwsAuthInfo {
    let Ok(output) = dws_command(runtime)
        .args(["auth", "status", "-f", "json"])
        .output()
    else {
        return DwsAuthInfo::default();
    };
    if !output.status.success() {
        return DwsAuthInfo::default();
    }
    parse_auth_info_json(&output.stdout)
}

pub(crate) fn dws_authenticated(runtime: &DwsRuntime) -> bool {
    dws_auth_info(runtime).authenticated
}

pub(crate) fn output_error(output: &Output) -> String {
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

pub(crate) fn classify_cli_error(raw: &str) -> (&'static str, String) {
    let lower = raw.to_lowercase();
    let is_unauth = [
        "not authenticated",
        "not logged in",
        "login required",
        "token expired",
        "invalid token",
        "invalid_token",
        "未登录",
        "未授权",
        "登录已过期",
        "令牌已过期",
        "请先登录",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if is_unauth {
        return (
            "unauthenticated",
            "钉钉授权状态已失效，请重新点击“扫码授权”。".into(),
        );
    }

    let is_blocked = [
        "cli_org_not_authorized",
        "cli访问",
        "cli 访问",
        "cli数据访问",
        "cli 数据访问",
        "cli管理",
        "cli 管理",
        "cli_disabled",
        "cli disabled",
        "未开启cli",
        "未开启 cli",
        "未开通",
        "尚未开启",
        "尚未开通",
        "不在可用范围",
        "不在白名单",
        "无权限",
        "没有权限",
        "权限不足",
        "access_denied",
        "access denied",
        "permission denied",
        "not authorized",
        "forbidden",
        "unauthorized",
        "insufficient_scope",
        "403",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if is_blocked {
        return (
            "blocked",
            "检测到当前企业未开通“DWS CLI 管理”或账号不在可用范围，请联系钉钉管理员开通后等待约 5 分钟重试。".into(),
        );
    }

    (
        "error",
        "检测企业 CLI 权限时出现异常，请检查网络或查看详情。".into(),
    )
}

fn compact_probe_text(raw: &str) -> String {
    let text = raw.replace(['\r', '\n'], " ");
    let mut chars: Vec<char> = text.trim().chars().collect();
    if chars.len() > 280 {
        chars = chars.split_off(chars.len() - 280);
    }
    chars.into_iter().collect()
}

pub(crate) fn evaluate_cli_probe_output(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> CliAccessReport {
    if success {
        if let Ok(value) = serde_json::from_slice::<Value>(stdout) {
            let explicitly_failed = value.get("ok").and_then(Value::as_bool) == Some(false)
                || value
                    .get("success")
                    .and_then(Value::as_bool)
                    .is_some_and(|ok| !ok)
                || value
                    .get("errcode")
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 0);
            if !explicitly_failed {
                return CliAccessReport {
                    status: "ok".into(),
                    message: "企业 DWS CLI 权限正常，可以监听和自动回复消息。".into(),
                    detail: None,
                };
            }
            let raw = find_field(&value, &["message", "errmsg", "error", "detail", "code"])
                .unwrap_or_else(|| String::from_utf8_lossy(stdout).into_owned());
            let (status, message) = classify_cli_error(&raw);
            return CliAccessReport {
                status: status.into(),
                message,
                detail: Some(compact_probe_text(&raw)),
            };
        }
        return CliAccessReport {
            status: "ok".into(),
            message: "企业 DWS CLI 权限正常，可以监听和自动回复消息。".into(),
            detail: None,
        };
    }

    let raw_bytes = if stderr.is_empty() { stdout } else { stderr };
    let raw = String::from_utf8_lossy(raw_bytes);
    let detail = compact_probe_text(&raw);
    let (status, message) = classify_cli_error(&detail);
    CliAccessReport {
        status: status.into(),
        message,
        detail: if detail.is_empty() {
            None
        } else {
            Some(detail)
        },
    }
}

pub(crate) fn probe_cli_access(data_dir: &Path) -> CliAccessReport {
    let Some(runtime) = find_dws(data_dir) else {
        return CliAccessReport {
            status: "not_installed".into(),
            message: "尚未安装 DWS，请先一键安装或按指引手动安装。".into(),
            detail: None,
        };
    };
    if !dws_authenticated(&runtime) {
        return CliAccessReport {
            status: "unauthenticated".into(),
            message: "请先完成钉钉扫码授权；授权后将自动检测企业 CLI 权限。".into(),
            detail: None,
        };
    }

    let mut command = dws_command(&runtime);
    command
        .args([
            "chat",
            "search",
            "--query",
            "a",
            "--limit",
            "1",
            "--cursor",
            "0",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return CliAccessReport {
                status: "error".into(),
                message: "无法启动 DWS 执行权限检测".into(),
                detail: Some(compact_probe_text(&error.to_string())),
            };
        }
    };

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    let Some(exit_status) = status else {
        return CliAccessReport {
            status: "error".into(),
            message: "检测企业 CLI 权限超时（10 秒），请检查网络或代理设置后重试。".into(),
            detail: None,
        };
    };

    evaluate_cli_probe_output(exit_status.success(), &stdout, &stderr)
}

pub(crate) fn login_dws_blocking(data_dir: &Path) -> Result<(), String> {
    let runtime =
        find_dws(data_dir).ok_or("未找到 DWS，请先安装 DingTalk Workspace CLI v1.0.57+")?;
    let output = dws_command(&runtime)
        .args(["auth", "login", "-f", "json"])
        .output()
        .map_err(|error| format!("启动扫码授权失败：{error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let raw = output_error(&output);
        let (kind, _) = classify_cli_error(&raw);
        if kind == "blocked" {
            Err(format!(
                "扫码授权受限：{raw}（请联系企业钉钉管理员在后台开启“DWS CLI 管理”后重试）"
            ))
        } else {
            Err(format!("扫码授权失败：{raw}"))
        }
    }
}

#[cfg(windows)]
pub(crate) fn install_dws_blocking(data_dir: &Path) -> Result<(), String> {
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
pub(crate) fn install_dws_blocking(_data_dir: &Path) -> Result<(), String> {
    Err("一键安装 DWS 目前仅支持 Windows".into())
}

pub(crate) fn run_dws_json(
    runtime: &DwsRuntime,
    args: &[String],
    action: &str,
) -> Result<Value, String> {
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

pub(crate) fn choose_group_id(groups: &[GroupSearchItem], query: &str) -> Result<String, String> {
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

pub(crate) fn resolve_group_name(runtime: &DwsRuntime, query: &str) -> Result<String, String> {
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

pub(crate) fn choose_person_target(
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

pub(crate) fn choose_group_person_targets(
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

pub(crate) fn resolve_person_query(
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

pub(crate) fn load_group_people(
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

pub(crate) fn rank_group_candidates(
    groups: Vec<GroupSearchItem>,
    query: &str,
) -> Vec<GroupCandidate> {
    let q = query.trim().to_lowercase();
    let mut seen = HashSet::new();
    let mut items: Vec<GroupCandidate> = groups
        .into_iter()
        .filter(|item| !item.open_conversation_id.trim().is_empty())
        .filter(|item| seen.insert(item.open_conversation_id.clone()))
        .map(|item| GroupCandidate {
            title: item.title.trim().to_owned(),
            open_conversation_id: item.open_conversation_id.trim().to_owned(),
        })
        .collect();
    items.sort_by_key(|item| {
        let lower = item.title.to_lowercase();
        let rank = if lower == q {
            0_u8
        } else if lower.starts_with(&q) {
            1_u8
        } else {
            2_u8
        };
        (rank, lower)
    });
    items.truncate(20);
    items
}

pub(crate) fn rank_person_candidates(
    people: Vec<PersonSearchItem>,
    query: &str,
    source: &str,
) -> Vec<PersonCandidate> {
    let q = query.trim().to_lowercase();
    let mut seen = HashSet::new();
    let mut items: Vec<PersonCandidate> = people
        .into_iter()
        .filter(|person| {
            !person.open_ding_talk_id.trim().is_empty() || !person.user_id.trim().is_empty()
        })
        .filter(|person| {
            if q.is_empty() {
                return true;
            }
            [
                person.name.as_str(),
                person.nick.as_str(),
                person.flower_name.as_deref().unwrap_or_default(),
                person.user_id.as_str(),
                person.open_ding_talk_id.as_str(),
            ]
            .into_iter()
            .any(|field| field.to_lowercase().contains(&q))
        })
        .filter(|person| {
            let key = if !person.open_ding_talk_id.trim().is_empty() {
                format!("open:{}", person.open_ding_talk_id.trim())
            } else {
                format!("user:{}", person.user_id.trim())
            };
            seen.insert(key)
        })
        .map(|person| PersonCandidate {
            name: person.name.trim().to_owned(),
            nick: person.nick.trim().to_owned(),
            flower_name: person.flower_name.unwrap_or_default().trim().to_owned(),
            user_id: person.user_id.trim().to_owned(),
            open_ding_talk_id: person.open_ding_talk_id.trim().to_owned(),
            source: source.to_owned(),
        })
        .collect();
    items.sort_by_key(|item| {
        let fields = [
            item.name.to_lowercase(),
            item.nick.to_lowercase(),
            item.flower_name.to_lowercase(),
        ];
        let rank = if q.is_empty() {
            1_u8
        } else if fields.iter().any(|field| !field.is_empty() && field == &q) {
            0_u8
        } else if fields.iter().any(|field| field.starts_with(&q)) {
            1_u8
        } else {
            2_u8
        };
        let label = if !item.name.is_empty() {
            item.name.to_lowercase()
        } else {
            item.nick.to_lowercase()
        };
        (rank, label)
    });
    items.truncate(30);
    items
}

pub(crate) fn search_groups_blocking(
    data_dir: &Path,
    query: &str,
) -> Result<Vec<GroupCandidate>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("请输入群名关键词".into());
    }
    let dws = find_dws(data_dir).ok_or("未找到 DWS，请先安装 DingTalk Workspace CLI v1.0.57+")?;
    if !dws_authenticated(&dws) {
        return Err("DWS 尚未授权，请先点击“扫码授权”".into());
    }
    let args = vec![
        "chat".into(),
        "search".into(),
        "--query".into(),
        query.into(),
        "--limit".into(),
        "20".into(),
        "--cursor".into(),
        "0".into(),
        "--format".into(),
        "json".into(),
    ];
    let value = run_dws_json(&dws, &args, "搜索钉钉群")?;
    let page: GroupSearchResponse = serde_json::from_value(value)
        .map_err(|error| format!("搜索钉钉群返回格式错误：{error}"))?;
    Ok(rank_group_candidates(page.result.groups, query))
}

pub(crate) fn search_people_blocking(
    data_dir: &Path,
    query: &str,
    group_ids: Vec<String>,
) -> Result<Vec<PersonCandidate>, String> {
    let query = query.trim().to_owned();
    let groups: Vec<String> = group_ids
        .into_iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect();
    let dws = find_dws(data_dir).ok_or("未找到 DWS，请先安装 DingTalk Workspace CLI v1.0.57+")?;
    if !dws_authenticated(&dws) {
        return Err("DWS 尚未授权，请先点击“扫码授权”".into());
    }

    if !groups.is_empty() {
        let mut resolved_ids = Vec::new();
        let mut seen_ids = HashSet::new();
        for group in &groups {
            let (flag, target) = parse_group(group)?;
            let chat_id = if flag == "--chat-query" {
                resolve_group_name(&dws, &target)?
            } else {
                target
            };
            if seen_ids.insert(chat_id.clone()) {
                resolved_ids.push(chat_id);
            }
        }
        let mut members = Vec::new();
        let mut last_err = None;
        for group_id in &resolved_ids {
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
            match run_dws_json(&dws, &args, "查询群成员").and_then(|value| {
                serde_json::from_value::<GroupMembersResponse>(value)
                    .map_err(|error| format!("解析群成员返回格式错误：{error}"))
            }) {
                Ok(response) => members.extend(response.users),
                Err(error) => last_err = Some(error),
            }
        }
        if members.is_empty()
            && let Some(error) = last_err
        {
            return Err(error);
        }
        return Ok(rank_person_candidates(members, &query, "group"));
    }

    if query.is_empty() {
        return Err("未指定群时，请输入姓名、昵称或花名关键词".into());
    }
    let args = vec![
        "contact".into(),
        "user".into(),
        "search".into(),
        "--query".into(),
        query.clone(),
        "--format".into(),
        "json".into(),
    ];
    let value = run_dws_json(&dws, &args, "搜索联系人")?;
    let response: PersonSearchResponse = serde_json::from_value(value)
        .map_err(|error| format!("搜索联系人返回格式错误：{error}"))?;
    Ok(rank_person_candidates(response.result, &query, "contact"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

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
        assert!(!parse_auth_info_json(br#"{"authenticated":false}"#).authenticated);
        assert!(parse_auth_info_json(br#"{"authenticated":true}"#).authenticated);
        assert!(!parse_auth_info_json(b"not json").authenticated);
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

    #[test]
    fn parses_dws_auth_profile_and_ranks_search_candidates() {
        let info = parse_auth_info_json(
            r#"{"authenticated":true,"user_name":"张三","corp_name":"星海科技"}"#.as_bytes(),
        );
        assert!(info.authenticated);
        assert_eq!(info.account_name.as_deref(), Some("张三"));
        assert_eq!(info.corp_name.as_deref(), Some("星海科技"));

        let groups = rank_group_candidates(
            vec![
                GroupSearchItem {
                    title: "售后项目群-旧".into(),
                    open_conversation_id: "cid-2".into(),
                },
                GroupSearchItem {
                    title: "项目群".into(),
                    open_conversation_id: "cid-1".into(),
                },
                GroupSearchItem {
                    title: "项目群".into(),
                    open_conversation_id: "cid-1".into(),
                },
            ],
            "项目群",
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].open_conversation_id, "cid-1");

        let people = rank_person_candidates(
            vec![
                PersonSearchItem {
                    name: "张小三".into(),
                    nick: "小张".into(),
                    flower_name: None,
                    user_id: "u-2".into(),
                    open_ding_talk_id: "Di-2".into(),
                },
                PersonSearchItem {
                    name: "张三".into(),
                    nick: "阿三".into(),
                    flower_name: None,
                    user_id: "u-1".into(),
                    open_ding_talk_id: "Di-1".into(),
                },
            ],
            "张三",
            "group",
        );
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].open_ding_talk_id, "Di-1");
    }

    #[test]
    fn classifies_cli_access_probe_outcomes() {
        let ok = evaluate_cli_probe_output(
            true,
            br#"{"ok":true,"result":{"groups":[]}}"#,
            b"",
        );
        assert_eq!(ok.status, "ok");

        let blocked = evaluate_cli_probe_output(
            false,
            b"",
            "CLI_ORG_NOT_AUTHORIZED: 该组织尚未开启CLI数据访问权限".as_bytes(),
        );
        assert_eq!(blocked.status, "blocked");
        assert!(blocked.detail.as_deref().unwrap_or("").contains("CLI_ORG_NOT_AUTHORIZED"));

        let blocked_json = evaluate_cli_probe_output(
            true,
            r#"{"ok":false,"errcode":403,"message":"permission denied for chat scope"}"#.as_bytes(),
            b"",
        );
        assert_eq!(blocked_json.status, "blocked");

        let unauth = evaluate_cli_probe_output(false, b"", b"token expired, please login");
        assert_eq!(unauth.status, "unauthenticated");

        let net_err = evaluate_cli_probe_output(false, b"", b"dial tcp: connection timed out");
        assert_eq!(net_err.status, "error");
    }
}
