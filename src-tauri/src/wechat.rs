use base64::{Engine as _, engine::general_purpose::STANDARD};
use qrcode::{Color, QrCode};
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder, Response},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const FIXED_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
const BOT_TYPE: &str = "3";
const CHANNEL_VERSION: &str = "2.4.6";
const CLIENT_VERSION: &str = "132102";
const BIND_TEXT: &str = "绑定通知";
const STATE_FILE: &str = "wechat-ilink.json";
const QR_TTL: Duration = Duration::from_secs(5 * 60);
const QR_POLL_TIMEOUT: Duration = Duration::from_secs(35);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(40);

static HTTP: OnceLock<Client> = OnceLock::new();
static STATE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginView {
    pub authenticated: bool,
    pub bound: bool,
    pub status: String,
    pub message: String,
    pub qr: Option<QrView>,
    pub session_id: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QrView {
    pub size: usize,
    pub dark: Vec<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
    pub authenticated: bool,
    pub bound: bool,
    pub message: String,
}

pub struct LoginSession {
    session_id: String,
    qrcode: String,
    qr: QrView,
    poll_base_url: Url,
    verify_code: Option<String>,
    started_at: Instant,
}

pub struct Poller {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
}

impl Poller {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

struct PollerAliveGuard(Arc<AtomicBool>);

impl Drop for PollerAliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct PollSnapshot {
    session_id: String,
    qrcode: String,
    poll_base_url: Url,
    verify_code: Option<String>,
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct StoredState {
    credentials: Option<Credentials>,
    context: Option<ConversationContext>,
    get_updates_buf: String,
    last_error: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Credentials {
    bot_id: String,
    scanner_user_id: String,
    base_url: String,
    token: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct ConversationContext {
    user_id: String,
    context_token: String,
}

#[derive(Deserialize)]
struct QrStartResponse {
    qrcode: String,
    qrcode_img_content: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct QrStatusResponse {
    status: String,
    bot_token: Option<String>,
    ilink_bot_id: Option<String>,
    baseurl: Option<String>,
    ilink_user_id: Option<String>,
    redirect_host: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ApiResult {
    ret: Option<i64>,
    errcode: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UpdatesResponse {
    ret: Option<i64>,
    errcode: Option<i64>,
    msgs: Vec<InboundMessage>,
    get_updates_buf: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct InboundMessage {
    from_user_id: Option<String>,
    item_list: Vec<MessageItem>,
    context_token: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MessageItem {
    r#type: Option<i64>,
    text_item: Option<TextItem>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TextItem {
    text: Option<String>,
}

pub fn start_login(
    data_dir: &Path,
    login: &Mutex<Option<LoginSession>>,
) -> Result<LoginView, String> {
    let stored = load_state(data_dir)?;
    let local_tokens: Vec<&str> = stored
        .credentials
        .as_ref()
        .filter(|credentials| !credentials.token.is_empty())
        .map(|credentials| vec![credentials.token.as_str()])
        .unwrap_or_default();
    let mut url = endpoint_url(FIXED_BASE_URL, "ilink/bot/get_bot_qrcode")?;
    url.query_pairs_mut().append_pair("bot_type", BOT_TYPE);
    let response: QrStartResponse = post_json(
        url,
        None,
        &json!({ "local_token_list": local_tokens }),
        Duration::from_secs(15),
        "获取微信二维码",
    )?;
    if response.qrcode.trim().is_empty() || response.qrcode_img_content.trim().is_empty() {
        return Err("微信服务未返回有效二维码".into());
    }

    let code =
        QrCode::new(response.qrcode_img_content.as_bytes()).map_err(|_| "微信二维码内容无效")?;
    let qr = QrView {
        size: code.width(),
        dark: code
            .to_colors()
            .into_iter()
            .map(|color| color == Color::Dark)
            .collect(),
    };
    let session = LoginSession {
        session_id: Uuid::new_v4().to_string(),
        qrcode: response.qrcode,
        qr,
        poll_base_url: validate_base_url(FIXED_BASE_URL)?,
        verify_code: None,
        started_at: Instant::now(),
    };
    let view = session_view(
        &session,
        state_flags(&stored),
        "waiting",
        "请使用微信扫描二维码并在手机上确认授权",
    );
    let mut guard = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
    *guard = Some(session);
    Ok(view)
}

pub fn poll_login(
    data_dir: &Path,
    login: &Mutex<Option<LoginSession>>,
) -> Result<LoginView, String> {
    let snapshot = {
        let mut guard = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
        let Some(session) = guard.as_ref() else {
            drop(guard);
            let flags = state_flags(&load_state(data_dir)?);
            return Ok(bare_view(flags, "idle", "当前没有进行中的微信授权", None));
        };
        if session.started_at.elapsed() >= QR_TTL {
            let session_id = session.session_id.clone();
            *guard = None;
            drop(guard);
            let flags = state_flags(&load_state(data_dir)?);
            return Ok(bare_view(
                flags,
                "expired",
                "二维码已过期，请重新生成",
                Some(session_id),
            ));
        }
        PollSnapshot {
            session_id: session.session_id.clone(),
            qrcode: session.qrcode.clone(),
            poll_base_url: session.poll_base_url.clone(),
            verify_code: session.verify_code.clone(),
        }
    };

    let response = poll_qr_status(&snapshot)?;

    let mut guard = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
    apply_poll_outcome(data_dir, &mut guard, &snapshot, response)
}

fn apply_poll_outcome(
    data_dir: &Path,
    login: &mut Option<LoginSession>,
    snapshot: &PollSnapshot,
    response: Option<QrStatusResponse>,
) -> Result<LoginView, String> {
    let stored = load_state(data_dir)?;
    let flags = state_flags(&stored);
    let Some(session) = login.as_mut() else {
        return Ok(bare_view(flags, "idle", "当前没有进行中的微信授权", None));
    };
    if session.session_id != snapshot.session_id {
        return Ok(session_view(session, flags, "waiting", "等待扫码确认"));
    }
    if session.started_at.elapsed() >= QR_TTL {
        let session_id = session.session_id.clone();
        *login = None;
        return Ok(bare_view(
            flags,
            "expired",
            "二维码已过期，请重新生成",
            Some(session_id),
        ));
    }

    let verify_code_updated =
        session.verify_code.is_some() && session.verify_code != snapshot.verify_code;
    let Some(response) = response else {
        return Ok(session_view(
            session,
            flags,
            "waiting",
            "微信服务暂时不可用，正在等待重试",
        ));
    };

    match response.status.as_str() {
        "wait" => Ok(session_view(
            session,
            flags,
            "waiting",
            if verify_code_updated {
                "验证码已提交，正在验证"
            } else {
                "等待扫码确认"
            },
        )),
        "scaned" => {
            if !verify_code_updated {
                session.verify_code = None;
            }
            Ok(session_view(
                session,
                flags,
                "scanned",
                "已扫码，正在等待微信确认",
            ))
        }
        "need_verifycode" => {
            if verify_code_updated {
                return Ok(session_view(
                    session,
                    flags,
                    "waiting",
                    "验证码已提交，正在验证",
                ));
            }
            let was_rejected = snapshot.verify_code.is_some();
            if session.verify_code == snapshot.verify_code {
                session.verify_code = None;
            }
            Ok(session_view(
                session,
                flags,
                "verify",
                if was_rejected {
                    "验证码不正确，请输入手机微信显示的新数字"
                } else {
                    "请输入手机微信显示的数字"
                },
            ))
        }
        "scaned_but_redirect" => {
            let host = response
                .redirect_host
                .as_deref()
                .ok_or("微信服务重定向地址无效")?;
            session.poll_base_url = validate_redirect_host(host)?;
            Ok(session_view(
                session,
                flags,
                "scanned",
                "已扫码，正在切换微信服务节点",
            ))
        }
        "confirmed" => finish_login(data_dir, login, response),
        "expired" => {
            let session_id = session.session_id.clone();
            *login = None;
            Ok(bare_view(
                flags,
                "expired",
                "二维码已过期，请重新生成",
                Some(session_id),
            ))
        }
        "verify_code_blocked" => {
            let session_id = session.session_id.clone();
            *login = None;
            Ok(bare_view(
                flags,
                "blocked",
                "验证码错误次数过多，请稍后重新生成二维码",
                Some(session_id),
            ))
        }
        "binded_redirect" => {
            let session_id = session.session_id.clone();
            *login = None;
            if flags.0 {
                Ok(bare_view(
                    flags,
                    "connected",
                    "此微信机器人已授权，无需重复连接",
                    Some(session_id),
                ))
            } else {
                Ok(bare_view(
                    flags,
                    "error",
                    "微信端显示已连接，但本机没有凭证；请在微信解除连接后重试",
                    Some(session_id),
                ))
            }
        }
        _ => Err("微信服务返回了未知的授权状态".into()),
    }
}

pub fn submit_verify_code(
    data_dir: &Path,
    login: &Mutex<Option<LoginSession>>,
    code: &str,
) -> Result<LoginView, String> {
    let code = code.trim();
    if code.is_empty() || code.len() > 12 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("验证码应为手机微信显示的数字".into());
    }
    let flags = load_state(data_dir)
        .map(|stored| state_flags(&stored))
        .unwrap_or((false, false));
    let mut guard = login.lock().map_err(|_| "微信登录状态锁已损坏")?;
    let session = guard.as_mut().ok_or("当前没有进行中的微信授权")?;
    session.verify_code = Some(code.to_owned());
    Ok(session_view(
        session,
        flags,
        "waiting",
        "验证码已提交，正在验证",
    ))
}

pub fn status(data_dir: &Path) -> Result<StatusView, String> {
    let stored = load_state(data_dir)?;
    let (authenticated, bound) = state_flags(&stored);
    let message = if !authenticated {
        stored.last_error.unwrap_or_else(|| {
            if stored.credentials.is_some() {
                "本地微信凭证无效，请重新扫码授权".into()
            } else {
                "尚未授权微信机器人".into()
            }
        })
    } else if bound {
        "微信通知已授权并绑定".into()
    } else {
        stored
            .last_error
            .unwrap_or_else(|| format!("已授权；请在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知"))
    };
    Ok(StatusView {
        authenticated,
        bound,
        message,
    })
}

pub fn start_poller(data_dir: PathBuf) -> Result<Option<Poller>, String> {
    let stored = load_state(&data_dir)?;
    let Some(credentials) = stored.credentials else {
        return Ok(None);
    };
    validate_base_url(&credentials.base_url)?;

    let stop = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));
    let thread_stop = Arc::clone(&stop);
    let thread_alive = Arc::clone(&alive);
    thread::Builder::new()
        .name("wechat-ilink-poller".into())
        .spawn(move || {
            let _alive_guard = PollerAliveGuard(thread_alive);
            poll_updates(data_dir, thread_stop);
        })
        .map_err(|_| "无法启动微信消息监听线程")?;
    Ok(Some(Poller { stop, alive }))
}

pub fn logout(data_dir: &Path) -> Result<(), String> {
    let _guard = STATE_LOCK.lock().map_err(|_| "微信状态锁已损坏")?;
    save_state_unlocked(data_dir, &StoredState::default())
}

pub fn send_notification(data_dir: &Path, title: &str, body: &str) -> Result<(), String> {
    let title = title.trim();
    let body = body.trim();
    let text = match (title.is_empty(), body.is_empty()) {
        (true, true) => return Err("微信通知内容不能为空".into()),
        (true, false) => body.to_owned(),
        (false, true) => title.to_owned(),
        (false, false) => format!("{title}\n{body}"),
    };
    let stored = load_state(data_dir)?;
    let credentials = stored.credentials.ok_or("微信机器人尚未授权")?;
    let context = stored
        .context
        .ok_or_else(|| format!("请先在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知"))?;
    if context.user_id != credentials.scanner_user_id {
        return Err("微信通知绑定信息无效，请重新绑定".into());
    }
    let url = endpoint_url(&credentials.base_url, "ilink/bot/sendmessage")?;
    let client_id = format!("dingtalk-cursor-{}", Uuid::new_v4());
    let response: ApiResult = post_json(
        url,
        Some(&credentials.token),
        &json!({
            "msg": {
                "from_user_id": "",
                "to_user_id": context.user_id,
                "client_id": client_id,
                "message_type": 2,
                "message_state": 2,
                "item_list": [{ "type": 1, "text_item": { "text": text } }],
                "context_token": context.context_token
            },
            "base_info": base_info()
        }),
        Duration::from_secs(15),
        "发送微信通知",
    )?;
    let code = api_code(response.ret, response.errcode);
    if code == -2 {
        mutate_state(data_dir, |state| {
            if state.context.as_ref().is_some_and(|current| {
                current.user_id == context.user_id && current.context_token == context.context_token
            }) {
                state.context = None;
                state.last_error = Some(format!(
                    "微信会话已失效，请向 ClawBot 重新发送“{BIND_TEXT}”"
                ));
            }
        })?;
        return Err(format!(
            "微信会话已失效，请向 ClawBot 重新发送“{BIND_TEXT}”后重试"
        ));
    }
    if code == -14 {
        mutate_state(data_dir, |state| {
            if let Some(current) = state.credentials.as_mut()
                && current.token == credentials.token
            {
                current.token.clear();
                state.context = None;
                state.get_updates_buf.clear();
                state.last_error = Some("微信授权已失效，请重新扫码授权".into());
            }
        })?;
        return Err("微信授权已失效，请重新扫码授权".into());
    }
    if code != 0 {
        return Err(format!("发送微信通知失败（服务码 {code}）"));
    }
    Ok(())
}

fn finish_login(
    data_dir: &Path,
    login: &mut Option<LoginSession>,
    response: QrStatusResponse,
) -> Result<LoginView, String> {
    let token = required(response.bot_token, "微信服务未返回授权凭证")?;
    let bot_id = required(response.ilink_bot_id, "微信服务未返回机器人 ID")?;
    let scanner_user_id = required(response.ilink_user_id, "微信服务未返回授权用户 ID")?;
    let base_url = required(response.baseurl, "微信服务未返回接口地址")?;
    let base_url = validate_base_url(&base_url)?.to_string();
    let session_id = login
        .as_ref()
        .map(|session| session.session_id.clone())
        .ok_or("当前没有进行中的微信授权")?;
    mutate_state(data_dir, |state| {
        state.credentials = Some(Credentials {
            bot_id,
            scanner_user_id,
            base_url,
            token,
        });
        state.context = None;
        state.get_updates_buf.clear();
        state.last_error = None;
    })?;
    *login = None;
    Ok(LoginView {
        authenticated: true,
        bound: false,
        status: "connected".into(),
        message: format!("授权成功；请在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知"),
        qr: None,
        session_id: Some(session_id),
    })
}

fn poll_qr_status(snapshot: &PollSnapshot) -> Result<Option<QrStatusResponse>, String> {
    let mut url = snapshot
        .poll_base_url
        .join("ilink/bot/get_qrcode_status")
        .map_err(|_| "无法构造微信授权请求地址")?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("qrcode", &snapshot.qrcode);
        if let Some(code) = snapshot.verify_code.as_deref() {
            query.append_pair("verify_code", code);
        }
    }
    let request = common_headers(http_client()?.get(url)).timeout(QR_POLL_TIMEOUT);
    let response = match request.send() {
        Ok(response) if response.status().is_success() => response,
        Ok(_) | Err(_) => return Ok(None),
    };
    response
        .json()
        .map(Some)
        .map_err(|_| "微信服务返回了无效的授权数据".into())
}

fn poll_updates(data_dir: PathBuf, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let Ok(stored) = load_state(&data_dir) else {
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        let Some(credentials) = stored.credentials else {
            return;
        };
        if credentials.token.is_empty() {
            thread::sleep(Duration::from_secs(2));
            continue;
        }
        let url = match endpoint_url(&credentials.base_url, "ilink/bot/getupdates") {
            Ok(url) => url,
            Err(_) => return,
        };
        let response: Result<UpdatesResponse, String> = post_json(
            url,
            Some(&credentials.token),
            &json!({
                "get_updates_buf": stored.get_updates_buf,
                "base_info": base_info()
            }),
            UPDATE_TIMEOUT,
            "监听微信消息",
        );
        if stop.load(Ordering::Acquire) {
            return;
        }
        match response {
            Ok(response) => {
                let code = api_code(response.ret, response.errcode);
                if code != 0 {
                    let _ = mutate_state(&data_dir, |state| {
                        if code == -14 {
                            if let Some(current) = state.credentials.as_mut()
                                && current.token == credentials.token
                            {
                                current.token.clear();
                                state.context = None;
                                state.get_updates_buf.clear();
                            }
                            state.last_error = Some("微信授权已失效，请重新扫码授权".into());
                        } else {
                            state.last_error = Some(format!("微信监听失败（服务码 {code}）"));
                        }
                    });
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let mut should_send_bind_ack = false;
                let _ = mutate_state(&data_dir, |state| {
                    should_send_bind_ack = apply_updates(state, &credentials, &response);
                    state.last_error = None;
                });
                if should_send_bind_ack {
                    let _ = send_notification(
                        &data_dir,
                        "钉钉自动回复通知已绑定",
                        "后续命中规则的钉钉消息将通过此会话提醒你。",
                    );
                }
            }
            Err(message) => {
                let _ = mutate_state(&data_dir, |state| state.last_error = Some(message));
                thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

fn apply_updates(state: &mut StoredState, polled: &Credentials, response: &UpdatesResponse) -> bool {
    let Some(current) = state.credentials.as_ref() else {
        return false;
    };
    if current.bot_id != polled.bot_id || current.token != polled.token {
        return false;
    }
    if let Some(cursor) = response.get_updates_buf.as_deref() {
        state.get_updates_buf = cursor.to_owned();
    }
    let mut should_ack_bind = false;
    for message in &response.msgs {
        let Some(from) = message.from_user_id.as_deref() else {
            continue;
        };
        if from != current.scanner_user_id {
            continue;
        }
        let is_bind_command = message_text(message).trim() == BIND_TEXT;
        let already_bound = state
            .context
            .as_ref()
            .is_some_and(|context| context.user_id == from);
        if !already_bound && !is_bind_command {
            continue;
        }
        let Some(context_token) = message
            .context_token
            .as_deref()
            .filter(|token| !token.is_empty())
        else {
            continue;
        };
        state.context = Some(ConversationContext {
            user_id: from.to_owned(),
            context_token: context_token.to_owned(),
        });
        if is_bind_command {
            should_ack_bind = true;
        }
    }
    should_ack_bind
}

fn message_text(message: &InboundMessage) -> String {
    message
        .item_list
        .iter()
        .filter(|item| item.r#type == Some(1))
        .filter_map(|item| item.text_item.as_ref()?.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

fn state_flags(state: &StoredState) -> (bool, bool) {
    let Some(credentials) = state.credentials.as_ref() else {
        return (false, false);
    };
    let authenticated = validate_base_url(&credentials.base_url).is_ok()
        && !credentials.token.is_empty()
        && !credentials.scanner_user_id.is_empty();
    let bound = authenticated
        && state.context.as_ref().is_some_and(|context| {
            context.user_id == credentials.scanner_user_id && !context.context_token.is_empty()
        });
    (authenticated, bound)
}

fn session_view(
    session: &LoginSession,
    flags: (bool, bool),
    status: &str,
    message: &str,
) -> LoginView {
    LoginView {
        authenticated: flags.0,
        bound: flags.1,
        status: status.into(),
        message: message.into(),
        qr: Some(session.qr.clone()),
        session_id: Some(session.session_id.clone()),
    }
}

fn bare_view(
    flags: (bool, bool),
    status: &str,
    message: &str,
    session_id: Option<String>,
) -> LoginView {
    LoginView {
        authenticated: flags.0,
        bound: flags.1,
        status: status.into(),
        message: message.into(),
        qr: None,
        session_id,
    }
}

fn required(value: Option<String>, message: &str) -> Result<String, String> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| message.into())
}

fn api_code(ret: Option<i64>, errcode: Option<i64>) -> i64 {
    [ret, errcode]
        .into_iter()
        .flatten()
        .find(|code| *code != 0)
        .unwrap_or(0)
}

fn base_info() -> serde_json::Value {
    json!({
        "channel_version": CHANNEL_VERSION,
        "bot_agent": concat!("DingTalkAutoReply/", env!("CARGO_PKG_VERSION"))
    })
}

fn http_client() -> Result<&'static Client, String> {
    if let Some(client) = HTTP.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("DingTalkAutoReply/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| "无法初始化微信网络客户端")?;
    let _ = HTTP.set(client);
    HTTP.get().ok_or_else(|| "无法初始化微信网络客户端".into())
}

fn common_headers(request: RequestBuilder) -> RequestBuilder {
    request
        .header("iLink-App-Id", "bot")
        .header("iLink-App-ClientVersion", CLIENT_VERSION)
}

fn post_json<T: DeserializeOwned>(
    url: Url,
    token: Option<&str>,
    body: &impl Serialize,
    timeout: Duration,
    label: &str,
) -> Result<T, String> {
    let mut request = common_headers(http_client()?.post(url))
        .header("Content-Type", "application/json")
        .header("AuthorizationType", "ilink_bot_token")
        .header("X-WECHAT-UIN", random_wechat_uin())
        .timeout(timeout)
        .json(body);
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        request = request.bearer_auth(token.trim());
    }
    let response = request
        .send()
        .map_err(|_| format!("{label}失败：网络或 TLS 错误"))?;
    response_json(response, label)
}

fn response_json<T: DeserializeOwned>(response: Response, label: &str) -> Result<T, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("{label}失败（HTTP {}）", status.as_u16()));
    }
    response
        .json()
        .map_err(|_| format!("{label}返回了无效数据"))
}

fn random_wechat_uin() -> String {
    let bytes = Uuid::new_v4();
    let bytes = bytes.as_bytes();
    let number = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    STANDARD.encode(number.to_string())
}

fn endpoint_url(base_url: &str, path: &str) -> Result<Url, String> {
    validate_base_url(base_url)?
        .join(path)
        .map_err(|_| "无法构造微信服务地址".into())
}

fn validate_redirect_host(host: &str) -> Result<Url, String> {
    let host = host.trim();
    if host.is_empty()
        || host
            .chars()
            .any(|character| matches!(character, '/' | '\\' | '@' | '?' | '#'))
    {
        return Err("微信服务重定向地址无效".into());
    }
    validate_base_url(&format!("https://{host}")).map_err(|_| "微信服务重定向地址不受信任".into())
}

fn validate_base_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "微信服务地址无效")?;
    let host = url.host_str().ok_or("微信服务地址缺少主机名")?;
    let host = host.to_ascii_lowercase();
    let trusted_host = host == "ilinkai.weixin.qq.com"
        || host
            .strip_suffix(".weixin.qq.com")
            .is_some_and(|prefix| !prefix.is_empty());
    if url.scheme() != "https"
        || !trusted_host
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
        || (url.path() != "/" && !url.path().is_empty())
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("微信服务地址不受信任".into());
    }
    Ok(url)
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_FILE)
}

fn load_state(data_dir: &Path) -> Result<StoredState, String> {
    let _guard = STATE_LOCK.lock().map_err(|_| "微信状态锁已损坏")?;
    load_state_unlocked(data_dir)
}

fn load_state_unlocked(data_dir: &Path) -> Result<StoredState, String> {
    let path = state_path(data_dir);
    if !path.exists() {
        return Ok(StoredState::default());
    }
    let bytes = fs::read(path).map_err(|_| "无法读取本地微信授权数据")?;
    serde_json::from_slice(&bytes).map_err(|_| "本地微信授权数据已损坏，请退出后重新授权".into())
}

fn mutate_state(data_dir: &Path, update: impl FnOnce(&mut StoredState)) -> Result<(), String> {
    let _guard = STATE_LOCK.lock().map_err(|_| "微信状态锁已损坏")?;
    let mut state = load_state_unlocked(data_dir)?;
    update(&mut state);
    save_state_unlocked(data_dir, &state)
}

fn save_state_unlocked(data_dir: &Path, state: &StoredState) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|_| "无法创建微信授权数据目录")?;
    let path = state_path(data_dir);
    let temporary = path.with_extension("json.tmp");
    let backup = path.with_extension("json.bak");
    let bytes = serde_json::to_vec_pretty(state).map_err(|_| "无法保存微信授权数据")?;
    let mut file = File::create(&temporary).map_err(|_| "无法保存微信授权数据")?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| "无法保存微信授权数据")?;
    drop(file);

    if backup.exists() {
        fs::remove_file(&backup).map_err(|_| "无法更新微信授权数据")?;
    }
    let had_previous = path.exists();
    if had_previous {
        fs::rename(&path, &backup).map_err(|_| "无法更新微信授权数据")?;
    }
    if fs::rename(&temporary, &path).is_err() {
        if had_previous {
            let _ = fs::rename(&backup, &path);
        }
        let _ = fs::remove_file(&temporary);
        return Err("无法更新微信授权数据".into());
    }
    if had_previous {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_trusted_hosts_and_scanner_binding() {
        for allowed in [
            "https://ilinkai.weixin.qq.com",
            "https://shard.weixin.qq.com/",
            "https://a.b.weixin.qq.com:443",
        ] {
            assert!(validate_base_url(allowed).is_ok(), "{allowed}");
        }
        for rejected in [
            "http://ilinkai.weixin.qq.com",
            "https://weixin.qq.com",
            "https://evilweixin.qq.com",
            "https://a.weixin.qq.com.evil.test",
            "https://a.weixin.qq.com:8443",
            "https://a.weixin.qq.com/path",
            "https://a.weixin.qq.com@evil.test",
        ] {
            assert!(validate_base_url(rejected).is_err(), "{rejected}");
        }

        let credentials = Credentials {
            bot_id: "bot".into(),
            scanner_user_id: "scanner".into(),
            base_url: FIXED_BASE_URL.into(),
            token: "credential".into(),
        };
        let mut state = StoredState {
            credentials: Some(credentials.clone()),
            ..StoredState::default()
        };
        let bind_message = |from: &str| InboundMessage {
            from_user_id: Some(from.into()),
            item_list: vec![MessageItem {
                r#type: Some(1),
                text_item: Some(TextItem {
                    text: Some(BIND_TEXT.into()),
                }),
            }],
            context_token: Some("context".into()),
        };
        let ack = apply_updates(
            &mut state,
            &credentials,
            &UpdatesResponse {
                msgs: vec![bind_message("someone-else")],
                ..UpdatesResponse::default()
            },
        );
        assert!(!ack);
        assert!(state.context.is_none());
        let ack = apply_updates(
            &mut state,
            &credentials,
            &UpdatesResponse {
                msgs: vec![bind_message("scanner")],
                ..UpdatesResponse::default()
            },
        );
        assert!(ack);
        assert_eq!(state.context.as_ref().unwrap().user_id, "scanner");

        let non_bind = InboundMessage {
            from_user_id: Some("scanner".into()),
            item_list: vec![MessageItem {
                r#type: Some(1),
                text_item: Some(TextItem {
                    text: Some("普通消息".into()),
                }),
            }],
            context_token: Some("context-2".into()),
        };
        let ack = apply_updates(
            &mut state,
            &credentials,
            &UpdatesResponse {
                msgs: vec![non_bind],
                ..UpdatesResponse::default()
            },
        );
        assert!(!ack);
        assert_eq!(state.context.as_ref().unwrap().context_token, "context-2");
    }

    #[test]
    fn poll_outcome_preserves_verify_code_submitted_during_inflight_poll() {
        let data_dir = std::env::temp_dir().join(format!("wechat-poll-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&data_dir).unwrap();
        let base_url = validate_base_url(FIXED_BASE_URL).unwrap();
        let session = LoginSession {
            session_id: "sess-1".into(),
            qrcode: "qr-1".into(),
            qr: QrView {
                size: 1,
                dark: vec![true],
            },
            poll_base_url: base_url.clone(),
            verify_code: Some("123456".into()),
            started_at: Instant::now(),
        };
        let mut login = Some(session);
        let stale_snapshot = PollSnapshot {
            session_id: "sess-1".into(),
            qrcode: "qr-1".into(),
            poll_base_url: base_url.clone(),
            verify_code: None,
        };

        // An older poll (without verify_code) returning need_verifycode must not wipe the newly submitted code.
        let view = apply_poll_outcome(
            &data_dir,
            &mut login,
            &stale_snapshot,
            Some(QrStatusResponse {
                status: "need_verifycode".into(),
                ..QrStatusResponse::default()
            }),
        )
        .unwrap();
        assert_eq!(view.status, "waiting");
        assert_eq!(
            login.as_ref().unwrap().verify_code.as_deref(),
            Some("123456")
        );

        // A poll that actually sent verify_code=123456 and got need_verifycode clears the rejected code.
        let matching_snapshot = PollSnapshot {
            session_id: "sess-1".into(),
            qrcode: "qr-1".into(),
            poll_base_url: base_url.clone(),
            verify_code: Some("123456".into()),
        };
        let view = apply_poll_outcome(
            &data_dir,
            &mut login,
            &matching_snapshot,
            Some(QrStatusResponse {
                status: "need_verifycode".into(),
                ..QrStatusResponse::default()
            }),
        )
        .unwrap();
        assert_eq!(view.status, "verify");
        assert!(view.message.contains("不正确"));
        assert!(login.as_ref().unwrap().verify_code.is_none());

        // An expired response for an older session must not clobber a newer login session.
        let replaced_snapshot = PollSnapshot {
            session_id: "sess-old".into(),
            qrcode: "qr-old".into(),
            poll_base_url: base_url,
            verify_code: None,
        };
        let view = apply_poll_outcome(
            &data_dir,
            &mut login,
            &replaced_snapshot,
            Some(QrStatusResponse {
                status: "expired".into(),
                ..QrStatusResponse::default()
            }),
        )
        .unwrap();
        assert_eq!(view.status, "waiting");
        assert_eq!(login.as_ref().unwrap().session_id, "sess-1");

        let _ = fs::remove_dir_all(data_dir);
    }
}
