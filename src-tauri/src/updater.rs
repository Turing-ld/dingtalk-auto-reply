use reqwest::{Url, blocking::Client};
use serde::{Deserialize, Serialize};
use std::{
    env,
    io::Read,
    process::Command,
    sync::OnceLock,
    time::Duration,
};

/// 预留的远程更新清单地址（方案二：轻量版本检测 + 浏览器下载覆盖安装）。
///
/// 后续填好你的静态 HTTPS 地址即可生效，例如：
/// `pub(crate) const UPDATE_MANIFEST_URL: &str = "https://dl.example.com/dingtalk-auto-reply/version.json";`
///
/// 清单 JSON 格式示例：
/// ```json
/// {
///   "version": "0.5.0",
///   "publishedAt": "2026-12-15",
///   "notes": "1. 优化界面排版\n2. 新增企业 CLI 权限预检",
///   "downloadUrl": "https://dl.example.com/dingtalk-auto-reply/DingTalk-Auto-Reply-0.5.0-x64-setup.exe"
/// }
/// ```
/// 留空时默认不发起联网请求；开发测试时也可通过环境变量 `AUTO_REPLY_UPDATE_URL` 临时指定。
pub(crate) const UPDATE_MANIFEST_URL: &str = "https://curvdrv.com/dingtalk-auto/version.json";

const UPDATE_ENV_VAR: &str = "AUTO_REPLY_UPDATE_URL";
const UPDATE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

static UPDATE_HTTP: OnceLock<Client> = OnceLock::new();

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateManifest {
    version: String,
    #[serde(default, alias = "published_at", alias = "pub_date")]
    published_at: Option<String>,
    #[serde(default, alias = "release_notes", alias = "changelog")]
    notes: Option<String>,
    #[serde(default, alias = "download_url", alias = "url")]
    download_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateCheckResult {
    pub(crate) status: String,
    pub(crate) current_version: String,
    pub(crate) latest_version: Option<String>,
    pub(crate) published_at: Option<String>,
    pub(crate) notes: Option<String>,
    pub(crate) download_url: Option<String>,
    pub(crate) manifest_url: Option<String>,
    pub(crate) message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let without_build = trimmed.split('+').next()?;
    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, pre)) if !pre.trim().is_empty() => (core, Some(pre.trim().to_owned())),
        _ => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

pub(crate) fn is_newer_version(current: &str, candidate: &str) -> Option<bool> {
    let cur = parse_semver(current)?;
    let next = parse_semver(candidate)?;
    let cur_tuple = (cur.major, cur.minor, cur.patch);
    let next_tuple = (next.major, next.minor, next.patch);
    if next_tuple != cur_tuple {
        return Some(next_tuple > cur_tuple);
    }
    match (&cur.prerelease, &next.prerelease) {
        (Some(_), None) => Some(true),
        (None, Some(_)) | (None, None) => Some(false),
        (Some(a), Some(b)) => Some(b > a),
    }
}

fn is_local_dev_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
}

pub(crate) fn validate_update_url(raw: &str, allow_local_http: bool) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("更新链接为空".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("更新链接包含非法控制字符".into());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "更新链接格式无效".to_owned())?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if allow_local_http && is_local_dev_host(&parsed) => Ok(parsed),
        _ => Err("仅支持安全的 HTTPS 更新链接".into()),
    }
}

fn resolved_manifest_url() -> Option<(String, bool)> {
    if let Ok(env_url) = env::var(UPDATE_ENV_VAR) {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            return Some((trimmed.to_owned(), true));
        }
    }
    let trimmed = UPDATE_MANIFEST_URL.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some((trimmed.to_owned(), false))
    }
}

fn update_http_client() -> Result<&'static Client, String> {
    if let Some(client) = UPDATE_HTTP.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .connect_timeout(UPDATE_TIMEOUT)
        .timeout(UPDATE_TIMEOUT)
        .user_agent(concat!("DingTalkAutoReply/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| "无法初始化更新检查网络客户端".to_owned())?;
    let _ = UPDATE_HTTP.set(client);
    UPDATE_HTTP
        .get()
        .ok_or_else(|| "无法初始化更新检查网络客户端".to_owned())
}

fn evaluate_manifest_json(
    current_version: &str,
    manifest_url: &str,
    allow_local_http: bool,
    body: &[u8],
) -> UpdateCheckResult {
    let manifest = match serde_json::from_slice::<UpdateManifest>(body) {
        Ok(value) => value,
        Err(error) => {
            return UpdateCheckResult {
                status: "error".into(),
                current_version: current_version.to_owned(),
                latest_version: None,
                published_at: None,
                notes: None,
                download_url: None,
                manifest_url: Some(manifest_url.to_owned()),
                message: format!("解析更新清单失败：{error}"),
            };
        }
    };

    let clean_latest = manifest.version.trim().trim_start_matches(['v', 'V']).to_owned();
    let Some(newer) = is_newer_version(current_version, &clean_latest) else {
        return UpdateCheckResult {
            status: "error".into(),
            current_version: current_version.to_owned(),
            latest_version: None,
            published_at: None,
            notes: None,
            download_url: None,
            manifest_url: Some(manifest_url.to_owned()),
            message: format!("更新清单中的版本号格式无效：{}", manifest.version.trim()),
        };
    };

    let download_url = manifest
        .download_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|raw| validate_update_url(raw, allow_local_http).map(|url| url.to_string()));

    let validated_download_url = match download_url {
        Some(Ok(url)) => Some(url),
        Some(Err(error)) if newer => {
            return UpdateCheckResult {
                status: "error".into(),
                current_version: current_version.to_owned(),
                latest_version: Some(clean_latest),
                published_at: manifest.published_at,
                notes: manifest.notes,
                download_url: None,
                manifest_url: Some(manifest_url.to_owned()),
                message: format!("新版本下载地址无效：{error}"),
            };
        }
        _ => None,
    };

    let published_at = manifest
        .published_at
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let notes = manifest
        .notes
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    if newer {
        UpdateCheckResult {
            status: "update_available".into(),
            current_version: current_version.to_owned(),
            latest_version: Some(clean_latest.clone()),
            published_at,
            notes,
            download_url: validated_download_url,
            manifest_url: Some(manifest_url.to_owned()),
            message: format!("发现新版本 v{clean_latest}"),
        }
    } else {
        UpdateCheckResult {
            status: "up_to_date".into(),
            current_version: current_version.to_owned(),
            latest_version: Some(clean_latest),
            published_at,
            notes,
            download_url: validated_download_url,
            manifest_url: Some(manifest_url.to_owned()),
            message: format!("当前已是最新版本（v{current_version}）"),
        }
    }
}

pub(crate) fn check_for_updates_blocking() -> UpdateCheckResult {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    let Some((raw_url, from_env)) = resolved_manifest_url() else {
        return UpdateCheckResult {
            status: "unconfigured".into(),
            current_version: current.clone(),
            latest_version: None,
            published_at: None,
            notes: None,
            download_url: None,
            manifest_url: None,
            message: format!(
                "当前版本 v{current}；尚未配置远程更新清单地址（可在 src-tauri/src/updater.rs 填入 UPDATE_MANIFEST_URL）"
            ),
        };
    };

    let url = match validate_update_url(&raw_url, from_env) {
        Ok(parsed) => parsed,
        Err(error) => {
            return UpdateCheckResult {
                status: "error".into(),
                current_version: current,
                latest_version: None,
                published_at: None,
                notes: None,
                download_url: None,
                manifest_url: Some(raw_url),
                message: format!("更新清单地址无效：{error}"),
            };
        }
    };

    let client = match update_http_client() {
        Ok(client) => client,
        Err(error) => {
            return UpdateCheckResult {
                status: "error".into(),
                current_version: current,
                latest_version: None,
                published_at: None,
                notes: None,
                download_url: None,
                manifest_url: Some(url.to_string()),
                message: error,
            };
        }
    };

    let response = match client
        .get(url.clone())
        .header("Cache-Control", "no-cache")
        .header("Accept", "application/json")
        .send()
    {
        Ok(resp) => resp,
        Err(error) => {
            return UpdateCheckResult {
                status: "error".into(),
                current_version: current,
                latest_version: None,
                published_at: None,
                notes: None,
                download_url: None,
                manifest_url: Some(url.to_string()),
                message: format!("检查更新失败，无法连接更新服务器：{error}"),
            };
        }
    };

    if !response.status().is_success() {
        return UpdateCheckResult {
            status: "error".into(),
            current_version: current,
            latest_version: None,
            published_at: None,
            notes: None,
            download_url: None,
            manifest_url: Some(url.to_string()),
            message: format!("更新服务器返回 HTTP {}", response.status().as_u16()),
        };
    }

    let mut body = Vec::new();
    let read_result = response
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut body);
    if let Err(error) = read_result {
        return UpdateCheckResult {
            status: "error".into(),
            current_version: current,
            latest_version: None,
            published_at: None,
            notes: None,
            download_url: None,
            manifest_url: Some(url.to_string()),
            message: format!("读取更新清单失败：{error}"),
        };
    }
    if body.len() as u64 > MAX_MANIFEST_BYTES {
        return UpdateCheckResult {
            status: "error".into(),
            current_version: current,
            latest_version: None,
            published_at: None,
            notes: None,
            download_url: None,
            manifest_url: Some(url.to_string()),
            message: "更新清单体积过大，已取消解析".into(),
        };
    }

    evaluate_manifest_json(&current, url.as_str(), from_env, &body)
}

pub(crate) fn open_download_url_blocking(raw_url: &str) -> Result<(), String> {
    let allow_local_http = env::var(UPDATE_ENV_VAR)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let parsed = validate_update_url(raw_url, allow_local_http)?;
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(parsed.as_str());
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = Command::new("open");
        cmd.arg(parsed.as_str());
        cmd
    };
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let mut command = {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(parsed.as_str());
        cmd
    };
    command
        .spawn()
        .map_err(|error| format!("打开系统浏览器失败：{error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semantic_versions_correctly() {
        assert_eq!(is_newer_version("0.4.0", "0.5.0"), Some(true));
        assert_eq!(is_newer_version("0.4.0", "v0.10.0"), Some(true));
        assert_eq!(is_newer_version("0.4.0", "0.4.1"), Some(true));
        assert_eq!(is_newer_version("0.4.0-beta.1", "0.4.0"), Some(true));
        assert_eq!(is_newer_version("0.4.0", "0.4.0"), Some(false));
        assert_eq!(is_newer_version("0.4.0", "0.3.19"), Some(false));
        assert_eq!(is_newer_version("0.4.0", "0.4.0-rc.1"), Some(false));
        assert_eq!(is_newer_version("0.4.0", "not-a-version"), None);
    }

    #[test]
    fn validates_https_update_urls_and_rejects_unsafe_schemes() {
        assert!(validate_update_url("https://dl.example.com/version.json", false).is_ok());
        assert!(validate_update_url("http://dl.example.com/version.json", false).is_err());
        assert!(validate_update_url("http://127.0.0.1:8080/version.json", true).is_ok());
        assert!(validate_update_url("http://127.0.0.1:8080/version.json", false).is_err());
        assert!(validate_update_url("javascript:alert(1)", true).is_err());
        assert!(validate_update_url("file:///C:/Windows/calc.exe", true).is_err());
    }

    #[test]
    fn evaluates_update_manifest_for_newer_and_current_versions() {
        let newer = evaluate_manifest_json(
            "0.4.0",
            "https://dl.example.com/version.json",
            false,
            r#"{"version":"v0.5.0","publishedAt":"2026-12-15","notes":"修复问题","downloadUrl":"https://dl.example.com/setup.exe"}"#
                .as_bytes(),
        );
        assert_eq!(newer.status, "update_available");
        assert_eq!(newer.latest_version.as_deref(), Some("0.5.0"));
        assert_eq!(
            newer.download_url.as_deref(),
            Some("https://dl.example.com/setup.exe")
        );

        let same = evaluate_manifest_json(
            "0.4.0",
            "https://dl.example.com/version.json",
            false,
            br#"{"version":"0.4.0","downloadUrl":"https://dl.example.com/setup.exe"}"#,
        );
        assert_eq!(same.status, "up_to_date");

        let bad_url = evaluate_manifest_json(
            "0.4.0",
            "https://dl.example.com/version.json",
            false,
            br#"{"version":"0.5.0","downloadUrl":"http://evil.example.com/setup.exe"}"#,
        );
        assert_eq!(bad_url.status, "error");
    }
}
