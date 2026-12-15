use chrono::{Local, NaiveDate, Timelike};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    Manager, State,
    menu::{MenuBuilder, MenuItem, MenuItemBuilder, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_notification::NotificationExt;
use uuid::Uuid;

mod config;
mod dws;
mod updater;
mod wechat;
mod worker;

pub use worker::run_worker;

use config::{
    AppSettings, AppSettingsView, ConfigFile, ImportRulesResult, RuleView, SaveRuleInput,
    SaveRuleResult, append_log, apply_windows_autostart, auto_start_retry_delay,
    current_schedule_window_key, format_schedule_summary, load_app_settings, load_config, log_path,
    parse_import_rules_json, preview, query_windows_autostart, read_tail_log_lines,
    rule_has_schedule_constraints, rule_in_schedule_now, rule_should_auto_start,
    save_app_settings_file, save_config, seconds_until_next_minute, validate_rule,
};
use dws::{
    CliAccessReport, GroupCandidate, PersonCandidate, dws_auth_info, dws_authenticated,
    ensure_personal_event_bus, find_dws, hide_window, install_dws_blocking, login_dws_blocking,
    managed_dws_path, probe_cli_access, search_groups_blocking, search_people_blocking,
};
use updater::{UpdateCheckResult, check_for_updates_blocking, open_download_url_blocking};
use worker::{WorkerStdoutMessage, parse_worker_stdout_line};

const TRAY_ID: &str = "main-tray";
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const WECHAT_NOTIFY_QUEUE_CAPACITY: usize = 64;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvironmentView {
    dws_available: bool,
    dws_path: Option<String>,
    managed_dws_dir: String,
    platform: String,
    app_version: String,
    authenticated: bool,
    account_name: Option<String>,
    corp_name: Option<String>,
}

struct AppState {
    app: tauri::AppHandle,
    data_dir: PathBuf,
    config_lock: Mutex<()>,
    settings_lock: Mutex<()>,
    rule_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    workers: Mutex<HashMap<String, Child>>,
    suppressed_auto_starts: Mutex<HashMap<String, NaiveDate>>,
    auto_start_backoff: Mutex<HashMap<String, (u32, Instant)>>,
    scheduler_stop: Arc<AtomicBool>,
    bus_start: Mutex<()>,
    wechat_login: Arc<Mutex<Option<wechat::LoginSession>>>,
    wechat_poller: Mutex<Option<wechat::Poller>>,
    tray_available: AtomicBool,
    tray_status_item: Mutex<Option<MenuItem<tauri::Wry>>>,
}

impl AppState {
    fn rule_lock(&self, rule_id: &str) -> Result<Arc<Mutex<()>>, String> {
        let mut locks = self.rule_locks.lock().map_err(|_| "规则锁表已损坏")?;
        Ok(Arc::clone(
            locks
                .entry(rule_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }
}

#[tauri::command]
async fn environment(state: State<'_, Arc<AppState>>) -> Result<EnvironmentView, String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let runtime = find_dws(&data_dir);
        let auth = runtime.as_ref().map(dws_auth_info).unwrap_or_default();
        let managed_dir = managed_dws_path(&data_dir)
            .parent()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| data_dir.display().to_string());
        EnvironmentView {
            dws_available: runtime.is_some(),
            dws_path: runtime
                .as_ref()
                .map(|value| value.display_path.display().to_string()),
            managed_dws_dir: managed_dir,
            platform: env::consts::OS.to_owned(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            authenticated: auth.authenticated,
            account_name: auth.account_name,
            corp_name: auth.corp_name,
        }
    })
    .await
    .map_err(|error| format!("检查 DWS 环境异常：{error}"))
}

#[tauri::command]
async fn check_cli_access(state: State<'_, Arc<AppState>>) -> Result<CliAccessReport, String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || probe_cli_access(&data_dir))
        .await
        .map_err(|error| format!("检测企业 CLI 权限异常：{error}"))
}

#[tauri::command]
async fn open_dws_install_dir(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let dir = managed_dws_path(&data_dir)
            .parent()
            .ok_or("无法解析 DWS 托管目录")?
            .to_path_buf();
        fs::create_dir_all(&dir).map_err(|error| format!("创建目录失败：{error}"))?;
        #[cfg(windows)]
        let mut command = {
            let mut cmd = Command::new("explorer.exe");
            cmd.arg(&dir);
            cmd
        };
        #[cfg(target_os = "macos")]
        let mut command = {
            let mut cmd = Command::new("open");
            cmd.arg(&dir);
            cmd
        };
        #[cfg(all(not(windows), not(target_os = "macos")))]
        let mut command = {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(&dir);
            cmd
        };
        command
            .spawn()
            .map_err(|error| format!("打开目录失败：{error}"))?;
        Ok(dir.display().to_string())
    })
    .await
    .map_err(|error| format!("打开 DWS 目录异常：{error}"))?
}

#[tauri::command]
async fn check_for_updates() -> Result<UpdateCheckResult, String> {
    tauri::async_runtime::spawn_blocking(check_for_updates_blocking)
        .await
        .map_err(|error| format!("检查更新任务异常：{error}"))
}

#[tauri::command]
async fn open_download_url(url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || open_download_url_blocking(&url))
        .await
        .map_err(|error| format!("打开下载链接任务异常：{error}"))?
}

#[tauri::command]
async fn install_dws(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || install_dws_blocking(&data_dir))
        .await
        .map_err(|error| format!("DWS 安装任务异常：{error}"))?
}

#[tauri::command]
async fn login_dws(state: State<'_, Arc<AppState>>) -> Result<(), String> {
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
    if current.as_ref().is_none_or(|poller| !poller.is_alive()) {
        *current = wechat::start_poller(state.data_dir.clone())?;
    }
    Ok(())
}

#[tauri::command]
async fn wechat_status(state: State<'_, Arc<AppState>>) -> Result<wechat::StatusView, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let view = wechat::status(&state.data_dir)?;
        if view.authenticated {
            let _ = ensure_wechat_poller(&state);
        }
        Ok(view)
    })
    .await
    .map_err(|error| format!("读取微信状态异常：{error}"))?
}

#[tauri::command]
async fn wechat_start_login(state: State<'_, Arc<AppState>>) -> Result<wechat::LoginView, String> {
    let data_dir = state.data_dir.clone();
    let login = Arc::clone(&state.wechat_login);
    tauri::async_runtime::spawn_blocking(move || wechat::start_login(&data_dir, &login))
        .await
        .map_err(|error| format!("微信扫码任务异常：{error}"))?
}

#[tauri::command]
async fn wechat_poll_login(state: State<'_, Arc<AppState>>) -> Result<wechat::LoginView, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let view = wechat::poll_login(&state.data_dir, &state.wechat_login)?;
        if view.authenticated {
            ensure_wechat_poller(&state)?;
        }
        Ok(view)
    })
    .await
    .map_err(|error| format!("微信扫码轮询异常：{error}"))?
}

#[tauri::command]
async fn wechat_submit_verify_code(
    code: String,
    state: State<'_, Arc<AppState>>,
) -> Result<wechat::LoginView, String> {
    let data_dir = state.data_dir.clone();
    let login = Arc::clone(&state.wechat_login);
    tauri::async_runtime::spawn_blocking(move || {
        wechat::submit_verify_code(&data_dir, &login, &code)
    })
    .await
    .map_err(|error| format!("提交微信验证码异常：{error}"))?
}

#[tauri::command]
async fn wechat_logout(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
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
    })
    .await
    .map_err(|error| format!("退出微信授权异常：{error}"))?
}

fn load_config_locked(state: &AppState) -> Result<ConfigFile, String> {
    let _guard = state.config_lock.lock().map_err(|_| "配置锁已损坏")?;
    load_config(&state.data_dir)
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn update_tray_summary(state: &AppState) {
    if !state.tray_available.load(Ordering::Acquire) {
        return;
    }
    let count = state
        .workers
        .lock()
        .map(|workers| workers.len())
        .unwrap_or(0);
    let tooltip = if count > 0 {
        format!("钉钉自动回复 · {count} 条规则运行中")
    } else {
        "钉钉自动回复 · 待机".into()
    };
    let menu_text = if count > 0 {
        format!("运行中：{count} 条规则")
    } else {
        "当前无运行规则".into()
    };
    if let Some(tray) = state.app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(tooltip));
    }
    if let Ok(item) = state.tray_status_item.lock()
        && let Some(item) = item.as_ref()
    {
        let _ = item.set_text(menu_text);
    }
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
    if !exited.is_empty() {
        for (id, message) in exited {
            append_log(&state.data_dir, &id, &message);
        }
        update_tray_summary(state);
    }
    Ok(running)
}

#[tauri::command]
async fn list_rules(state: State<'_, Arc<AppState>>) -> Result<Vec<RuleView>, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let running = reap_workers(&state)?;
        Ok(load_config_locked(&state)?
            .rules
            .into_iter()
            .map(|rule| {
                let is_running = running.contains(&rule.id);
                RuleView::from_rule(rule, is_running)
            })
            .collect())
    })
    .await
    .map_err(|error| format!("读取规则列表异常：{error}"))?
}

#[tauri::command]
async fn save_rule(
    input: SaveRuleInput,
    state: State<'_, Arc<AppState>>,
) -> Result<SaveRuleResult, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let restart_if_running = input.restart_if_running;
        let existing_lock = if let Some(id) = input.id.as_deref() {
            Uuid::parse_str(id).map_err(|_| "规则 ID 无效")?;
            Some(state.rule_lock(id)?)
        } else {
            None
        };
        let _rule_guard = match existing_lock.as_ref() {
            Some(lock) => Some(lock.lock().map_err(|_| "规则操作锁已损坏")?),
            None => None,
        };
        let existing_id = input.id.clone();
        let target_id = existing_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        // Validate BEFORE stopping any running worker so invalid edits never disrupt live rules.
        let validated = validate_rule(input, target_id.clone())?;
        let was_running = if let Some(id) = existing_id.as_deref() {
            let running = reap_workers(&state)?.contains(id);
            if running && !restart_if_running {
                return Err("请先停止规则，再修改配置".into());
            }
            running
        } else {
            false
        };

        if was_running {
            let exists = load_config_locked(&state)?
                .rules
                .iter()
                .any(|rule| rule.id == target_id);
            if !exists {
                return Err("规则不存在".into());
            }
            stop_worker(&state, &target_id)?;
        }

        let schedule_changed = {
            let _config_guard = state.config_lock.lock().map_err(|_| "配置锁已损坏")?;
            let mut config = load_config(&state.data_dir)?;
            if existing_id.is_some() && !config.rules.iter().any(|rule| rule.id == target_id) {
                return Err("规则不存在".into());
            }
            let previous_schedule =
                config
                    .rules
                    .iter()
                    .find(|rule| rule.id == target_id)
                    .map(|rule| {
                        (
                            rule.schedule_start.clone(),
                            rule.schedule_end.clone(),
                            rule.schedule_days.clone(),
                            rule.schedule_auto_start,
                        )
                    });
            let schedule_changed =
                previous_schedule.is_none_or(|(start, end, days, auto_start)| {
                    start != validated.schedule_start
                        || end != validated.schedule_end
                        || days != validated.schedule_days
                        || auto_start != validated.schedule_auto_start
                });
            if let Some(existing) = config.rules.iter_mut().find(|item| item.id == target_id) {
                *existing = validated.clone();
            } else {
                config.rules.push(validated.clone());
            }
            save_config(&state.data_dir, &config)?;
            schedule_changed
        };
        if schedule_changed {
            state
                .suppressed_auto_starts
                .lock()
                .map_err(|_| "自动开启暂停状态锁已损坏")?
                .remove(&target_id);
        }
        if let Ok(mut backoff) = state.auto_start_backoff.lock() {
            backoff.remove(&target_id);
        }
        append_log(&state.data_dir, &target_id, "规则配置已保存");

        if was_running {
            if rule_has_schedule_constraints(&validated) && !rule_in_schedule_now(&validated) {
                let warning = format!(
                    "规则已保存；新运行时段 {} 不包含当前时间，规则已保持停止",
                    format_schedule_summary(&validated)
                );
                append_log(&state.data_dir, &target_id, &warning);
                return Ok(SaveRuleResult {
                    id: target_id,
                    restarted: false,
                    warning: Some(warning),
                });
            }
            match spawn_worker(&state, &target_id) {
                Ok(()) => {
                    state
                        .suppressed_auto_starts
                        .lock()
                        .map_err(|_| "自动开启暂停状态锁已损坏")?
                        .remove(&target_id);
                    append_log(&state.data_dir, &target_id, "配置更新后已自动重启");
                    return Ok(SaveRuleResult {
                        id: target_id,
                        restarted: true,
                        warning: None,
                    });
                }
                Err(error) => {
                    let warning = format!("配置已保存，但自动重启失败：{error}");
                    append_log(&state.data_dir, &target_id, &warning);
                    return Ok(SaveRuleResult {
                        id: target_id,
                        restarted: false,
                        warning: Some(warning),
                    });
                }
            }
        }

        Ok(SaveRuleResult {
            id: target_id,
            restarted: false,
            warning: None,
        })
    })
    .await
    .map_err(|error| format!("保存规则异常：{error}"))?
}

fn spawn_worker(state: &AppState, rule_id: &str) -> Result<(), String> {
    Uuid::parse_str(rule_id).map_err(|_| "规则 ID 无效")?;
    {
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
    }
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Err("应用正在退出，无法启动规则".into());
    }
    let rule = load_config_locked(state)?
        .rules
        .into_iter()
        .find(|rule| rule.id == rule_id)
        .ok_or("规则不存在")?;
    if rule_has_schedule_constraints(&rule) && !rule_in_schedule_now(&rule) {
        return Err(format!(
            "当前不在运行时段（{}），无法启动规则",
            format_schedule_summary(&rule)
        ));
    }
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
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Err("应用正在退出，无法启动规则".into());
    }
    if rule_has_schedule_constraints(&rule) && !rule_in_schedule_now(&rule) {
        return Err(format!(
            "当前不在运行时段（{}），无法启动规则",
            format_schedule_summary(&rule)
        ));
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

    let mut child = command
        .spawn()
        .map_err(|error| format!("启动监听进程失败：{error}"))?;
    let stdout = child.stdout.take().ok_or("无法读取监听进程通知输出")?;
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (wechat_tx, wechat_rx) =
        mpsc::sync_channel::<(String, String)>(WECHAT_NOTIFY_QUEUE_CAPACITY);

    let wechat_data_dir = state.data_dir.clone();
    let wechat_rule_id = rule.id.clone();
    thread::spawn(move || {
        for (title, body) in wechat_rx {
            match wechat::send_notification(&wechat_data_dir, &title, &body) {
                Ok(()) => append_log(&wechat_data_dir, &wechat_rule_id, "微信通知发送成功"),
                Err(error) => append_log(
                    &wechat_data_dir,
                    &wechat_rule_id,
                    &format!("微信通知失败：{}", preview(&error)),
                ),
            }
        }
    });

    let app = state.app.clone();
    let data_dir = state.data_dir.clone();
    let worker_rule_id = rule.id.clone();
    thread::spawn(move || {
        let mut ready_tx = Some(ready_tx);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            let message = match parse_worker_stdout_line(&line) {
                Ok(value) => value,
                Err(error) => {
                    append_log(
                        &data_dir,
                        &worker_rule_id,
                        &format!("忽略无效工作进程消息：{error}"),
                    );
                    continue;
                }
            };
            match message {
                WorkerStdoutMessage::Ready { .. } => {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                WorkerStdoutMessage::StartFailed { error } => {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(error));
                    }
                }
                WorkerStdoutMessage::Notification(notification) => {
                    if notification.windows {
                        match app
                            .notification()
                            .builder()
                            .title(notification.title.clone())
                            .body(notification.body.clone())
                            .show()
                        {
                            Ok(()) => {
                                append_log(&data_dir, &worker_rule_id, "已请求 Windows 系统通知")
                            }
                            Err(error) => append_log(
                                &data_dir,
                                &worker_rule_id,
                                &format!("Windows 系统通知失败：{}", preview(&error.to_string())),
                            ),
                        }
                    }
                    if notification.wechat {
                        match wechat_tx.try_send((notification.title, notification.body)) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => append_log(
                                &data_dir,
                                &worker_rule_id,
                                "微信通知队列已满，已跳过本条通知",
                            ),
                            Err(mpsc::TrySendError::Disconnected(_)) => append_log(
                                &data_dir,
                                &worker_rule_id,
                                "微信通知发送线程已退出，无法投递通知",
                            ),
                        }
                    }
                }
            }
        }
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Err("监听进程在启动完成前意外退出，请查看日志".into()));
        }
    });

    let deadline = Instant::now() + WORKER_STARTUP_TIMEOUT;
    loop {
        if state.scheduler_stop.load(Ordering::Acquire) {
            stop_child(&state.data_dir, &rule.id, child, false);
            return Err("应用正在退出，无法启动规则".into());
        }
        match ready_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(())) => break,
            Ok(Err(error)) => {
                stop_child(&state.data_dir, &rule.id, child, false);
                return Err(error);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_child(&state.data_dir, &rule.id, child, false);
                return Err("监听进程在启动完成前意外退出，请查看日志".into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(status)) = child.try_wait() {
                    if let Ok(Err(error)) = ready_rx.recv_timeout(Duration::from_millis(100)) {
                        return Err(error);
                    }
                    return Err(format!("监听进程启动失败（退出状态 {status}），请查看日志"));
                }
                if Instant::now() >= deadline {
                    stop_child(&state.data_dir, &rule.id, child, false);
                    return Err("等待规则监听就绪超时，请检查网络或 DWS 状态".into());
                }
            }
        }
    }

    let mut workers = state.workers.lock().map_err(|_| "运行状态锁已损坏")?;
    if state.scheduler_stop.load(Ordering::Acquire) {
        drop(workers);
        stop_child(&state.data_dir, &rule.id, child, false);
        return Err("应用正在退出，无法启动规则".into());
    }
    workers.insert(rule.id.clone(), child);
    drop(workers);
    update_tray_summary(state);
    append_log(&state.data_dir, rule_id, "规则监听已启动");
    Ok(())
}

#[tauri::command]
async fn start_rule(rule_id: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
        let rule_lock = state.rule_lock(&rule_id)?;
        let _rule_guard = rule_lock.lock().map_err(|_| "规则操作锁已损坏")?;
        spawn_worker(&state, &rule_id)?;
        state
            .suppressed_auto_starts
            .lock()
            .map_err(|_| "自动开启暂停状态锁已损坏")?
            .remove(&rule_id);
        if let Ok(mut backoff) = state.auto_start_backoff.lock() {
            backoff.remove(&rule_id);
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("启动规则异常：{error}"))?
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

fn stop_child(data_dir: &Path, rule_id: &str, mut child: Child, log_stop: bool) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "stop");
    }
    for _ in 0..40 {
        match child.try_wait() {
            Ok(Some(_)) => {
                if log_stop {
                    append_log(data_dir, rule_id, "规则监听已停止");
                }
                return;
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    force_stop_process_tree(&mut child);
    if log_stop {
        append_log(data_dir, rule_id, "规则监听已强制停止");
    }
}

fn stop_worker(state: &AppState, rule_id: &str) -> Result<(), String> {
    Uuid::parse_str(rule_id).map_err(|_| "规则 ID 无效")?;
    let child = {
        let mut workers = state.workers.lock().map_err(|_| "运行状态锁已损坏")?;
        workers.remove(rule_id)
    };
    let Some(child) = child else {
        return Ok(());
    };
    update_tray_summary(state);
    stop_child(&state.data_dir, rule_id, child, true);
    Ok(())
}

fn reconcile_schedules(state: &AppState) -> Result<(), String> {
    if state.scheduler_stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let config = load_config_locked(state)?;
    let running = reap_workers(state)?;
    let suppressed = state
        .suppressed_auto_starts
        .lock()
        .map_err(|_| "自动开启暂停状态锁已损坏")?
        .clone();
    for rule in &config.rules {
        if state.scheduler_stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let is_running = running.contains(&rule.id);
        let current_window = current_schedule_window_key(rule);
        let need_stop = current_window.is_none() && is_running;
        let need_start = !need_stop
            && rule_should_auto_start(
                rule,
                is_running,
                suppressed.get(&rule.id).copied(),
                current_window,
            );
        if !need_stop && !need_start {
            continue;
        }
        let rule_lock = state.rule_lock(&rule.id)?;
        let Ok(_rule_guard) = rule_lock.try_lock() else {
            continue;
        };
        if state.scheduler_stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let latest_running = reap_workers(state)?.contains(&rule.id);
        if need_stop && latest_running {
            append_log(&state.data_dir, &rule.id, "已超出每日运行时段，自动停止");
            if let Err(error) = stop_worker(state, &rule.id) {
                append_log(
                    &state.data_dir,
                    &rule.id,
                    &format!("定时停止失败：{}", preview(&error)),
                );
            }
        } else if need_start && !latest_running {
            let now = Instant::now();
            if state
                .auto_start_backoff
                .lock()
                .ok()
                .and_then(|map| map.get(&rule.id).copied())
                .is_some_and(|(_, retry_at)| now < retry_at)
            {
                continue;
            }
            let still_suppressed = state
                .suppressed_auto_starts
                .lock()
                .map_err(|_| "自动开启暂停状态锁已损坏")?
                .get(&rule.id)
                .copied();
            if rule_should_auto_start(
                rule,
                false,
                still_suppressed,
                current_schedule_window_key(rule),
            ) {
                match spawn_worker(state, &rule.id) {
                    Ok(()) => {
                        if let Ok(mut backoff) = state.auto_start_backoff.lock() {
                            backoff.remove(&rule.id);
                        }
                        append_log(&state.data_dir, &rule.id, "已进入运行时段，自动启动")
                    }
                    Err(error) => {
                        let (failures, delay) = state
                            .auto_start_backoff
                            .lock()
                            .map(|mut map| {
                                let count = map
                                    .get(&rule.id)
                                    .map(|(n, _)| n.saturating_add(1))
                                    .unwrap_or(1);
                                let delay = auto_start_retry_delay(count);
                                map.insert(rule.id.clone(), (count, Instant::now() + delay));
                                (count, delay)
                            })
                            .unwrap_or((1, Duration::from_secs(60)));
                        append_log(
                            &state.data_dir,
                            &rule.id,
                            &format!(
                                "定时启动失败（第 {failures} 次，将于 {} 分钟后重试）：{}",
                                delay.as_secs() / 60,
                                preview(&error)
                            ),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
async fn stop_rule(rule_id: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
        let rule_lock = state.rule_lock(&rule_id)?;
        let _rule_guard = rule_lock.lock().map_err(|_| "规则操作锁已损坏")?;
        let rule = load_config_locked(&state)?
            .rules
            .into_iter()
            .find(|rule| rule.id == rule_id)
            .ok_or("规则不存在")?;
        let current_window = current_schedule_window_key(&rule);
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
    })
    .await
    .map_err(|error| format!("停止规则异常：{error}"))?
}

#[tauri::command]
async fn delete_rule(rule_id: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
        let rule_lock = state.rule_lock(&rule_id)?;
        let _rule_guard = rule_lock.lock().map_err(|_| "规则操作锁已损坏")?;
        stop_worker(&state, &rule_id)?;
        {
            let _config_guard = state.config_lock.lock().map_err(|_| "配置锁已损坏")?;
            let mut config = load_config(&state.data_dir)?;
            let count = config.rules.len();
            config.rules.retain(|rule| rule.id != rule_id);
            if config.rules.len() == count {
                return Err("规则不存在".into());
            }
            save_config(&state.data_dir, &config)?;
        }
        state
            .suppressed_auto_starts
            .lock()
            .map_err(|_| "自动开启暂停状态锁已损坏")?
            .remove(&rule_id);
        if let Ok(mut backoff) = state.auto_start_backoff.lock() {
            backoff.remove(&rule_id);
        }
        let _ = fs::remove_file(log_path(&state.data_dir, &rule_id));
        let _ = fs::remove_file(log_path(&state.data_dir, &rule_id).with_extension("log.1"));
        Ok(())
    })
    .await
    .map_err(|error| format!("删除规则异常：{error}"))?
}

#[tauri::command]
async fn get_logs(rule_id: String, state: State<'_, Arc<AppState>>) -> Result<Vec<String>, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
        if !load_config_locked(&state)?
            .rules
            .iter()
            .any(|rule| rule.id == rule_id)
        {
            return Err("规则不存在".into());
        }
        read_tail_log_lines(&log_path(&state.data_dir, &rule_id), 100)
    })
    .await
    .map_err(|error| format!("读取日志异常：{error}"))?
}

#[tauri::command]
async fn clear_logs(rule_id: String, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Uuid::parse_str(&rule_id).map_err(|_| "规则 ID 无效")?;
        if !load_config_locked(&state)?
            .rules
            .iter()
            .any(|rule| rule.id == rule_id)
        {
            return Err("规则不存在".into());
        }
        let path = log_path(&state.data_dir, &rule_id);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("log.1"));
        Ok(())
    })
    .await
    .map_err(|error| format!("清空日志异常：{error}"))?
}

#[tauri::command]
async fn search_groups(
    query: String,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<GroupCandidate>, String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || search_groups_blocking(&data_dir, &query))
        .await
        .map_err(|error| format!("搜索钉钉群异常：{error}"))?
}

#[tauri::command]
async fn search_people(
    query: String,
    group_ids: Vec<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<PersonCandidate>, String> {
    let data_dir = state.data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        search_people_blocking(&data_dir, &query, group_ids)
    })
    .await
    .map_err(|error| format!("搜索人员异常：{error}"))?
}

#[tauri::command]
async fn test_notification(
    channel: String,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || match channel.as_str() {
        "windows" => state
            .app
            .notification()
            .builder()
            .title("钉钉自动回复 · 测试通知")
            .body("这是一条桌面测试通知，当前系统通知配置正常。")
            .show()
            .map_err(|error| format!("发送桌面测试通知失败：{error}")),
        "wechat" => wechat::send_notification(
            &state.data_dir,
            "钉钉自动回复 · 测试通知",
            "这是一条微信测试通知，当前 ClawBot 绑定正常。",
        ),
        _ => Err("不支持的通知渠道".into()),
    })
    .await
    .map_err(|error| format!("发送测试通知异常：{error}"))?
}

#[tauri::command]
async fn get_app_settings(state: State<'_, Arc<AppState>>) -> Result<AppSettingsView, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = state.settings_lock.lock().map_err(|_| "应用设置锁已损坏")?;
        let mut settings = load_app_settings(&state.data_dir)?;
        if cfg!(windows) {
            settings.autostart = query_windows_autostart();
        }
        Ok(AppSettingsView {
            minimize_to_tray: settings.minimize_to_tray,
            autostart: settings.autostart,
            tray_available: state.tray_available.load(Ordering::Acquire),
            autostart_supported: cfg!(windows),
        })
    })
    .await
    .map_err(|error| format!("读取应用设置异常：{error}"))?
}

#[tauri::command]
async fn save_app_settings(
    minimize_to_tray: bool,
    autostart: bool,
    state: State<'_, Arc<AppState>>,
) -> Result<AppSettingsView, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = state.settings_lock.lock().map_err(|_| "应用设置锁已损坏")?;
        let current = load_app_settings(&state.data_dir)?;
        if autostart != current.autostart || cfg!(windows) {
            apply_windows_autostart(autostart)?;
        }
        let updated = AppSettings {
            minimize_to_tray,
            autostart: if cfg!(windows) {
                query_windows_autostart()
            } else {
                false
            },
        };
        save_app_settings_file(&state.data_dir, &updated)?;
        Ok(AppSettingsView {
            minimize_to_tray: updated.minimize_to_tray,
            autostart: updated.autostart,
            tray_available: state.tray_available.load(Ordering::Acquire),
            autostart_supported: cfg!(windows),
        })
    })
    .await
    .map_err(|error| format!("保存应用设置异常：{error}"))?
}

#[tauri::command]
async fn hide_to_tray(state: State<'_, Arc<AppState>>) -> Result<bool, String> {
    if !state.tray_available.load(Ordering::Acquire) {
        return Ok(false);
    }
    if let Some(window) = state.app.get_webview_window("main") {
        window
            .hide()
            .map_err(|error| format!("隐藏窗口到托盘失败：{error}"))?;
        return Ok(true);
    }
    Ok(false)
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
async fn export_rules(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let config = load_config_locked(&state)?;
        serde_json::to_string_pretty(&config).map_err(|error| format!("导出规则失败：{error}"))
    })
    .await
    .map_err(|error| format!("导出规则异常：{error}"))?
}

#[tauri::command]
async fn import_rules(
    json: String,
    mode: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<ImportRulesResult, String> {
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let replace = matches!(mode.as_deref(), Some("replace"));
        let incoming = parse_import_rules_json(&json)?;
        let imported = incoming.len();
        let total = {
            let _config_guard = state.config_lock.lock().map_err(|_| "配置锁已损坏")?;
            if replace && !reap_workers(&state)?.is_empty() {
                return Err("替换导入前请先停止全部运行中的规则".into());
            }
            let mut config = load_config(&state.data_dir)?;
            if replace {
                config.rules = incoming;
            } else {
                config.rules.extend(incoming);
            }
            save_config(&state.data_dir, &config)?;
            config.rules.len()
        };
        Ok(ImportRulesResult { imported, total })
    })
    .await
    .map_err(|error| format!("导入规则异常：{error}"))?
}

fn stop_all_workers(state: &AppState) {
    let drained: Vec<(String, Child)> = state
        .workers
        .lock()
        .map(|mut workers| workers.drain().collect())
        .unwrap_or_default();
    if drained.is_empty() {
        return;
    }
    update_tray_summary(state);
    thread::scope(|scope| {
        for (id, child) in drained {
            let data_dir = &state.data_dir;
            scope.spawn(move || stop_child(data_dir, &id, child, true));
        }
    });
}

fn setup_tray(app: &tauri::App, state: &Arc<AppState>) {
    let Ok(status_item) = MenuItemBuilder::with_id("tray_status", "当前无运行规则")
        .enabled(false)
        .build(app)
    else {
        return;
    };
    let Ok(show_item) = MenuItemBuilder::with_id("tray_show", "显示主窗口").build(app) else {
        return;
    };
    let Ok(stop_all_item) = MenuItemBuilder::with_id("tray_stop_all", "停止全部规则").build(app)
    else {
        return;
    };
    let Ok(quit_item) = MenuItemBuilder::with_id("tray_quit", "退出应用").build(app) else {
        return;
    };
    let Ok(sep_top) = PredefinedMenuItem::separator(app) else {
        return;
    };
    let Ok(sep_bottom) = PredefinedMenuItem::separator(app) else {
        return;
    };
    let Ok(menu) = MenuBuilder::new(app)
        .item(&status_item)
        .item(&sep_top)
        .item(&show_item)
        .item(&stop_all_item)
        .item(&sep_bottom)
        .item(&quit_item)
        .build()
    else {
        return;
    };

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("钉钉自动回复 · 待机")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_show" => show_main_window(app),
            "tray_stop_all" => {
                let state = Arc::clone(app.state::<Arc<AppState>>().inner());
                thread::spawn(move || stop_all_workers(&state));
            }
            "tray_quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    if builder.build(app).is_ok() {
        if let Ok(mut slot) = state.tray_status_item.lock() {
            *slot = Some(status_item);
        }
        state.tray_available.store(true, Ordering::Release);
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
            let state = Arc::new(AppState {
                app: app.handle().clone(),
                data_dir,
                config_lock: Mutex::new(()),
                settings_lock: Mutex::new(()),
                rule_locks: Mutex::new(HashMap::new()),
                workers: Mutex::new(HashMap::new()),
                suppressed_auto_starts: Mutex::new(HashMap::new()),
                auto_start_backoff: Mutex::new(HashMap::new()),
                scheduler_stop: Arc::new(AtomicBool::new(false)),
                bus_start: Mutex::new(()),
                wechat_login: Arc::new(Mutex::new(None)),
                wechat_poller: Mutex::new(wechat_poller),
                tray_available: AtomicBool::new(false),
                tray_status_item: Mutex::new(None),
            });
            setup_tray(app, &state);
            let scheduler_stop = Arc::clone(&state.scheduler_stop);
            let scheduler_state = Arc::clone(&state);
            app.manage(state);
            thread::spawn(move || {
                loop {
                    if scheduler_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = reconcile_schedules(&scheduler_state);
                    let wait_secs = seconds_until_next_minute(Local::now().second());
                    for _ in 0..wait_secs {
                        if scheduler_stop.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            environment,
            check_cli_access,
            open_dws_install_dir,
            check_for_updates,
            open_download_url,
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
            get_logs,
            clear_logs,
            search_groups,
            search_people,
            test_notification,
            get_app_settings,
            save_app_settings,
            hide_to_tray,
            quit_app,
            export_rules,
            import_rules
        ])
        .build(tauri::generate_context!())
        .expect("error while building DingTalk Auto Reply");
    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
            let state = app_handle.state::<Arc<AppState>>();
            state.scheduler_stop.store(true, Ordering::Release);
            stop_all_workers(&state);
            if let Ok(mut poller) = state.wechat_poller.lock()
                && let Some(poller) = poller.as_mut()
            {
                poller.stop();
            }
        }
    });
}
