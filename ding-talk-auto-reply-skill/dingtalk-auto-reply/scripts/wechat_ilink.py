#!/usr/bin/env python3
"""WeChat ClawBot (Tencent iLink) QR login, binding poller, and push notification client.

Zero external dependencies (Python 3.8+ standard library only).
Ports the exact protocol and host security controls from src-tauri/src/wechat.rs.
"""

from __future__ import annotations

import base64
import json
import os
import secrets
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import webbrowser
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

from config_store import write_file_atomic
from qrcode_pure import encode_qr, render_html_page, render_terminal_halfblocks

FIXED_BASE_URL = "https://ilinkai.weixin.qq.com"
BOT_TYPE = "3"
CHANNEL_VERSION = "2.4.6"
CLIENT_VERSION = "132102"
BOT_AGENT = "DingTalkAutoReplySkill/1.0.0"
BIND_TEXT = "绑定通知"

STATE_FILE = "wechat-ilink.json"
LOGIN_SESSION_FILE = "wechat-login-session.json"
QR_HTML_FILE = "wechat-login-qr.html"

QR_TTL_SECONDS = 5 * 60
QR_POLL_TIMEOUT_SECONDS = 35.0
UPDATE_TIMEOUT_SECONDS = 40.0

_STATE_LOCK = threading.RLock()


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _build_opener() -> urllib.request.OpenerDirector:
    ctx = ssl.create_default_context()
    return urllib.request.build_opener(
        urllib.request.HTTPSHandler(context=ctx),
        _NoRedirectHandler(),
    )


_OPENER = _build_opener()


def validate_base_url(raw: str) -> str:
    parsed = urllib.parse.urlparse((raw or "").strip())
    host = (parsed.hostname or "").lower()
    trusted_host = host == "ilinkai.weixin.qq.com" or (
        host.endswith(".weixin.qq.com") and len(host) > len(".weixin.qq.com")
    )
    try:
        port = parsed.port
    except ValueError as exc:
        raise ValueError("微信服务地址不受信任") from exc

    if (
        parsed.scheme != "https"
        or not trusted_host
        or parsed.username is not None
        or parsed.password is not None
        or (port is not None and port != 443)
        or (parsed.path not in ("", "/"))
        or bool(parsed.query)
        or bool(parsed.fragment)
        or bool(parsed.params)
    ):
        raise ValueError("微信服务地址不受信任")
    return f"https://{host}"


def validate_redirect_host(host: str) -> str:
    trimmed = (host or "").strip()
    if not trimmed or any(ch in trimmed for ch in ("/", "\\", "@", "?", "#")):
        raise ValueError("微信服务重定向地址无效")
    try:
        return validate_base_url(f"https://{trimmed}")
    except ValueError as exc:
        raise ValueError("微信服务重定向地址不受信任") from exc


def endpoint_url(base_url: str, path: str) -> str:
    clean_base = validate_base_url(base_url)
    return f"{clean_base}/{path.lstrip('/')}"


def random_wechat_uin() -> str:
    number = secrets.randbits(32)
    return base64.b64encode(str(number).encode("ascii")).decode("ascii")


def base_info() -> Dict[str, str]:
    return {
        "channel_version": CHANNEL_VERSION,
        "bot_agent": BOT_AGENT,
    }


def api_code(ret: Any, errcode: Any) -> int:
    for val in (ret, errcode):
        if isinstance(val, int) and val != 0:
            return val
    return 0


def _common_headers() -> Dict[str, str]:
    return {
        "User-Agent": BOT_AGENT,
        "iLink-App-Id": "bot",
        "iLink-App-ClientVersion": CLIENT_VERSION,
    }


def _post_json(
    url: str,
    token: Optional[str],
    body: Dict[str, Any],
    timeout: float,
    label: str,
) -> Dict[str, Any]:
    headers = _common_headers()
    headers["Content-Type"] = "application/json"
    headers["AuthorizationType"] = "ilink_bot_token"
    headers["X-WECHAT-UIN"] = random_wechat_uin()
    if token and token.strip():
        headers["Authorization"] = f"Bearer {token.strip()}"
    raw_body = json.dumps(body, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(url, data=raw_body, headers=headers, method="POST")
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            status = getattr(resp, "status", resp.getcode())
            if status < 200 or status >= 300:
                raise ValueError(f"{label}失败（HTTP {status}）")
            payload = resp.read()
    except urllib.error.HTTPError as exc:
        raise ValueError(f"{label}失败（HTTP {exc.code}）") from exc
    except Exception as exc:
        raise ValueError(f"{label}失败：网络或 TLS 错误") from exc
    try:
        parsed = json.loads(payload.decode("utf-8", errors="replace"))
    except json.JSONDecodeError as exc:
        raise ValueError(f"{label}返回了无效数据") from exc
    if not isinstance(parsed, dict):
        raise ValueError(f"{label}返回了无效数据")
    return parsed


def _get_json(url: str, timeout: float) -> Optional[Dict[str, Any]]:
    req = urllib.request.Request(url, headers=_common_headers(), method="GET")
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            status = getattr(resp, "status", resp.getcode())
            if status < 200 or status >= 300:
                return None
            payload = resp.read()
    except Exception:
        return None
    try:
        parsed = json.loads(payload.decode("utf-8", errors="replace"))
    except json.JSONDecodeError as exc:
        raise ValueError("微信服务返回了无效的授权数据") from exc
    if not isinstance(parsed, dict):
        raise ValueError("微信服务返回了无效的授权数据")
    return parsed


def state_path(data_dir: Path) -> Path:
    return data_dir / STATE_FILE


def login_session_path(data_dir: Path) -> Path:
    return data_dir / LOGIN_SESSION_FILE


def qr_html_path(data_dir: Path) -> Path:
    return data_dir / QR_HTML_FILE


def _default_state() -> Dict[str, Any]:
    return {
        "credentials": None,
        "context": None,
        "get_updates_buf": "",
        "last_error": None,
    }


def _load_state_unlocked(data_dir: Path) -> Dict[str, Any]:
    path = state_path(data_dir)
    if not path.exists():
        return _default_state()
    try:
        parsed = json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:
        raise ValueError("本地微信授权数据已损坏，请退出后重新授权") from exc
    if not isinstance(parsed, dict):
        raise ValueError("本地微信授权数据已损坏，请退出后重新授权")
    state = _default_state()
    state.update(parsed)
    return state


def load_state(data_dir: Path) -> Dict[str, Any]:
    with _STATE_LOCK:
        return _load_state_unlocked(data_dir)


def _save_state_unlocked(data_dir: Path, state: Dict[str, Any]) -> None:
    raw = json.dumps(state, ensure_ascii=False, indent=2).encode("utf-8")
    write_file_atomic(state_path(data_dir), raw, "微信授权数据")


def mutate_state(data_dir: Path, updater: Callable[[Dict[str, Any]], Any]) -> Any:
    with _STATE_LOCK:
        state = _load_state_unlocked(data_dir)
        res = updater(state)
        _save_state_unlocked(data_dir, state)
        return res


def state_flags(state: Dict[str, Any]) -> Tuple[bool, bool]:
    creds = state.get("credentials")
    if not isinstance(creds, dict):
        return False, False
    try:
        validate_base_url(str(creds.get("base_url") or ""))
    except ValueError:
        return False, False
    token = str(creds.get("token") or "")
    scanner = str(creds.get("scanner_user_id") or "")
    authenticated = bool(token and scanner)
    ctx = state.get("context")
    bound = (
        authenticated
        and isinstance(ctx, dict)
        and str(ctx.get("user_id") or "") == scanner
        and bool(str(ctx.get("context_token") or ""))
    )
    return authenticated, bound


def get_status(data_dir: Path) -> Dict[str, Any]:
    stored = load_state(data_dir)
    authenticated, bound = state_flags(stored)
    if not authenticated:
        if stored.get("last_error"):
            message = str(stored["last_error"])
        elif stored.get("credentials") is not None:
            message = "本地微信凭证无效，请重新扫码授权"
        else:
            message = "尚未授权微信机器人"
    elif bound:
        message = "微信通知已授权并绑定"
    else:
        message = str(
            stored.get("last_error")
            or f"已授权；请在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知"
        )
    return {
        "authenticated": authenticated,
        "bound": bound,
        "message": message,
    }


def _load_login_session(data_dir: Path) -> Optional[Dict[str, Any]]:
    path = login_session_path(data_dir)
    if not path.exists():
        return None
    try:
        parsed = json.loads(path.read_text(encoding="utf-8"))
        return parsed if isinstance(parsed, dict) else None
    except Exception:
        return None


def _save_login_session(data_dir: Path, session: Optional[Dict[str, Any]]) -> None:
    path = login_session_path(data_dir)
    if session is None:
        try:
            if path.exists():
                path.unlink()
        except OSError:
            pass
        return
    raw = json.dumps(session, ensure_ascii=False, indent=2).encode("utf-8")
    write_file_atomic(path, raw, "微信登录会话")


def _cleanup_qr_html(data_dir: Path) -> None:
    try:
        path = qr_html_path(data_dir)
        if path.exists():
            path.unlink()
    except OSError:
        pass


def start_login(data_dir: Path, *, open_browser: bool = True) -> Dict[str, Any]:
    stored = load_state(data_dir)
    creds = stored.get("credentials")
    local_tokens: List[str] = []
    if isinstance(creds, dict) and str(creds.get("token") or ""):
        local_tokens.append(str(creds["token"]))

    url = f"{endpoint_url(FIXED_BASE_URL, 'ilink/bot/get_bot_qrcode')}?bot_type={BOT_TYPE}"
    response = _post_json(
        url,
        None,
        {"local_token_list": local_tokens},
        15.0,
        "获取微信二维码",
    )
    qrcode_val = str(response.get("qrcode") or "").strip()
    qr_content = str(response.get("qrcode_img_content") or "").strip()
    if not qrcode_val or not qr_content:
        raise ValueError("微信服务未返回有效二维码")

    matrix = encode_qr(qr_content)
    html_file = qr_html_path(data_dir)
    write_file_atomic(html_file, render_html_page(matrix).encode("utf-8"), "微信二维码页面")
    ascii_qr = render_terminal_halfblocks(matrix)

    session = {
        "sessionId": str(uuid.uuid4()),
        "qrcode": qrcode_val,
        "pollBaseUrl": validate_base_url(FIXED_BASE_URL),
        "verifyCode": None,
        "startedAt": time.time(),
    }
    _save_login_session(data_dir, session)

    opened = False
    if open_browser:
        try:
            if sys.platform == "win32" and hasattr(os, "startfile"):
                os.startfile(str(html_file))  # type: ignore[attr-defined]
                opened = True
            else:
                opened = bool(webbrowser.open(html_file.as_uri()))
        except Exception:
            opened = False

    authenticated, bound = state_flags(stored)
    return {
        "authenticated": authenticated,
        "bound": bound,
        "status": "waiting",
        "message": "请使用微信扫描二维码并在手机上确认授权",
        "sessionId": session["sessionId"],
        "qrHtmlPath": str(html_file),
        "browserOpened": opened,
        "qrAscii": ascii_qr,
    }


def submit_verify_code(data_dir: Path, code: str) -> Dict[str, Any]:
    cleaned = (code or "").strip()
    if not cleaned or len(cleaned) > 12 or not cleaned.isdigit():
        raise ValueError("验证码应为手机微信显示的数字")
    session = _load_login_session(data_dir)
    if session is None:
        raise ValueError("当前没有进行中的微信授权")
    session["verifyCode"] = cleaned
    _save_login_session(data_dir, session)
    authenticated, bound = state_flags(load_state(data_dir))
    return {
        "authenticated": authenticated,
        "bound": bound,
        "status": "waiting",
        "message": "验证码已提交，正在验证",
        "sessionId": session["sessionId"],
    }


def _poll_qr_once(session: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    params = {"qrcode": str(session["qrcode"])}
    if session.get("verifyCode"):
        params["verify_code"] = str(session["verifyCode"])
    base = validate_base_url(str(session["pollBaseUrl"]))
    url = f"{base}/ilink/bot/get_qrcode_status?{urllib.parse.urlencode(params)}"
    return _get_json(url, QR_POLL_TIMEOUT_SECONDS)


def _apply_poll_response(
    data_dir: Path,
    session: Dict[str, Any],
    sent_verify_code: Optional[str],
    response: Optional[Dict[str, Any]],
) -> Dict[str, Any]:
    stored = load_state(data_dir)
    authenticated, bound = state_flags(stored)
    if time.time() - float(session.get("startedAt", 0)) >= QR_TTL_SECONDS:
        sid = session.get("sessionId")
        _save_login_session(data_dir, None)
        _cleanup_qr_html(data_dir)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "expired",
            "message": "二维码已过期，请重新生成",
            "sessionId": sid,
        }

    if response is None:
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "waiting",
            "message": "微信服务暂时不可用，正在等待重试",
            "sessionId": session.get("sessionId"),
        }

    status = str(response.get("status") or "")
    current_code = session.get("verifyCode")
    verify_updated = current_code is not None and current_code != sent_verify_code

    if status == "wait":
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "waiting",
            "message": "验证码已提交，正在验证" if verify_updated else "等待扫码确认",
            "sessionId": session.get("sessionId"),
        }
    if status == "scaned":
        if not verify_updated:
            session["verifyCode"] = None
            _save_login_session(data_dir, session)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "scanned",
            "message": "已扫码，正在等待微信确认",
            "sessionId": session.get("sessionId"),
        }
    if status == "need_verifycode":
        if verify_updated:
            return {
                "authenticated": authenticated,
                "bound": bound,
                "status": "waiting",
                "message": "验证码已提交，正在验证",
                "sessionId": session.get("sessionId"),
            }
        was_rejected = sent_verify_code is not None
        if session.get("verifyCode") == sent_verify_code:
            session["verifyCode"] = None
            _save_login_session(data_dir, session)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "verify",
            "message": "验证码不正确，请输入手机微信显示的新数字"
            if was_rejected
            else "请输入手机微信显示的数字",
            "sessionId": session.get("sessionId"),
        }
    if status == "scaned_but_redirect":
        host = str(response.get("redirect_host") or "")
        session["pollBaseUrl"] = validate_redirect_host(host)
        _save_login_session(data_dir, session)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "scanned",
            "message": "已扫码，正在切换微信服务节点",
            "sessionId": session.get("sessionId"),
        }
    if status == "confirmed":
        token = str(response.get("bot_token") or "").strip()
        bot_id = str(response.get("ilink_bot_id") or "").strip()
        scanner = str(response.get("ilink_user_id") or "").strip()
        base_url = str(response.get("baseurl") or "").strip()
        if not token:
            raise ValueError("微信服务未返回授权凭证")
        if not bot_id:
            raise ValueError("微信服务未返回机器人 ID")
        if not scanner:
            raise ValueError("微信服务未返回授权用户 ID")
        if not base_url:
            raise ValueError("微信服务未返回接口地址")
        validated_base = validate_base_url(base_url)

        def _save_creds(state: Dict[str, Any]) -> None:
            state["credentials"] = {
                "bot_id": bot_id,
                "scanner_user_id": scanner,
                "base_url": validated_base,
                "token": token,
            }
            state["context"] = None
            state["get_updates_buf"] = ""
            state["last_error"] = None

        mutate_state(data_dir, _save_creds)
        sid = session.get("sessionId")
        _save_login_session(data_dir, None)
        _cleanup_qr_html(data_dir)
        return {
            "authenticated": True,
            "bound": False,
            "status": "connected",
            "message": f"授权成功；请在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知",
            "sessionId": sid,
        }
    if status == "expired":
        sid = session.get("sessionId")
        _save_login_session(data_dir, None)
        _cleanup_qr_html(data_dir)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "expired",
            "message": "二维码已过期，请重新生成",
            "sessionId": sid,
        }
    if status == "verify_code_blocked":
        sid = session.get("sessionId")
        _save_login_session(data_dir, None)
        _cleanup_qr_html(data_dir)
        return {
            "authenticated": authenticated,
            "bound": bound,
            "status": "blocked",
            "message": "验证码错误次数过多，请稍后重新生成二维码",
            "sessionId": sid,
        }
    if status == "binded_redirect":
        sid = session.get("sessionId")
        _save_login_session(data_dir, None)
        _cleanup_qr_html(data_dir)
        if authenticated:
            return {
                "authenticated": True,
                "bound": bound,
                "status": "connected",
                "message": "此微信机器人已授权，无需重复连接",
                "sessionId": sid,
            }
        return {
            "authenticated": False,
            "bound": False,
            "status": "error",
            "message": "微信端显示已连接，但本机没有凭证；请在微信解除连接后重试",
            "sessionId": sid,
        }
    raise ValueError("微信服务返回了未知的授权状态")


def poll_login(data_dir: Path, *, wait_seconds: float = 0.0) -> Dict[str, Any]:
    deadline = time.monotonic() + max(0.0, wait_seconds)
    last_view: Optional[Dict[str, Any]] = None
    while True:
        session = _load_login_session(data_dir)
        if session is None:
            stored = load_state(data_dir)
            authenticated, bound = state_flags(stored)
            return {
                "authenticated": authenticated,
                "bound": bound,
                "status": "idle",
                "message": "当前没有进行中的微信授权",
                "sessionId": None,
            }
        if time.time() - float(session.get("startedAt", 0)) >= QR_TTL_SECONDS:
            sid = session.get("sessionId")
            _save_login_session(data_dir, None)
            _cleanup_qr_html(data_dir)
            authenticated, bound = state_flags(load_state(data_dir))
            return {
                "authenticated": authenticated,
                "bound": bound,
                "status": "expired",
                "message": "二维码已过期，请重新生成",
                "sessionId": sid,
            }
        sent_code = session.get("verifyCode")
        response = _poll_qr_once(session)
        # Re-read latest session in case verify code was updated concurrently
        latest_session = _load_login_session(data_dir) or session
        view = _apply_poll_response(data_dir, latest_session, sent_code, response)
        last_view = view
        if view["status"] not in ("waiting", "scanned"):
            return view
        if time.monotonic() >= deadline:
            return last_view
        time.sleep(0.5)


def logout(data_dir: Path) -> None:
    _save_login_session(data_dir, None)
    _cleanup_qr_html(data_dir)
    with _STATE_LOCK:
        _save_state_unlocked(data_dir, _default_state())


def _message_text(msg: Dict[str, Any]) -> str:
    parts: List[str] = []
    for item in msg.get("item_list") or []:
        if isinstance(item, dict) and item.get("type") == 1:
            ti = item.get("text_item")
            if isinstance(ti, dict) and isinstance(ti.get("text"), str):
                parts.append(ti["text"])
    return "\n".join(parts)


def apply_updates(
    state: Dict[str, Any],
    polled_creds: Dict[str, Any],
    response: Dict[str, Any],
) -> bool:
    current = state.get("credentials")
    if not isinstance(current, dict):
        return False
    if current.get("bot_id") != polled_creds.get("bot_id") or current.get("token") != polled_creds.get("token"):
        return False
    cursor = response.get("get_updates_buf")
    if isinstance(cursor, str):
        state["get_updates_buf"] = cursor

    should_ack_bind = False
    for msg in response.get("msgs") or []:
        if not isinstance(msg, dict):
            continue
        from_uid = msg.get("from_user_id")
        if not isinstance(from_uid, str) or from_uid != current.get("scanner_user_id"):
            continue
        is_bind_cmd = _message_text(msg).strip() == BIND_TEXT
        ctx = state.get("context")
        already_bound = isinstance(ctx, dict) and ctx.get("user_id") == from_uid
        if not already_bound and not is_bind_cmd:
            continue
        context_token = str(msg.get("context_token") or "").strip()
        if not context_token:
            continue
        state["context"] = {
            "user_id": from_uid,
            "context_token": context_token,
        }
        if is_bind_cmd:
            should_ack_bind = True
    return should_ack_bind


def send_notification(data_dir: Path, title: str, body: str) -> None:
    t = (title or "").strip()
    b = (body or "").strip()
    if not t and not b:
        raise ValueError("微信通知内容不能为空")
    text = f"{t}\n{b}" if (t and b) else (t or b)

    stored = load_state(data_dir)
    creds = stored.get("credentials")
    if not isinstance(creds, dict) or not str(creds.get("token") or ""):
        raise ValueError("微信机器人尚未授权")
    ctx = stored.get("context")
    if not isinstance(ctx, dict) or not str(ctx.get("context_token") or ""):
        raise ValueError(f"请先在微信中向 ClawBot 发送“{BIND_TEXT}”以绑定通知")
    if ctx.get("user_id") != creds.get("scanner_user_id"):
        raise ValueError("微信通知绑定信息无效，请重新绑定")

    url = endpoint_url(str(creds["base_url"]), "ilink/bot/sendmessage")
    client_id = f"dingtalk-skill-{uuid.uuid4()}"
    response = _post_json(
        url,
        str(creds["token"]),
        {
            "msg": {
                "from_user_id": "",
                "to_user_id": str(ctx["user_id"]),
                "client_id": client_id,
                "message_type": 2,
                "message_state": 2,
                "item_list": [{"type": 1, "text_item": {"text": text}}],
                "context_token": str(ctx["context_token"]),
            },
            "base_info": base_info(),
        },
        15.0,
        "发送微信通知",
    )
    code = api_code(response.get("ret"), response.get("errcode"))
    if code == -2:
        def _clear_ctx(state: Dict[str, Any]) -> None:
            cur = state.get("context")
            if (
                isinstance(cur, dict)
                and cur.get("user_id") == ctx.get("user_id")
                and cur.get("context_token") == ctx.get("context_token")
            ):
                state["context"] = None
                state["last_error"] = f"微信会话已失效，请向 ClawBot 重新发送“{BIND_TEXT}”"

        mutate_state(data_dir, _clear_ctx)
        raise ValueError(f"微信会话已失效，请向 ClawBot 重新发送“{BIND_TEXT}”后重试")

    if code == -14:
        def _clear_auth(state: Dict[str, Any]) -> None:
            cur = state.get("credentials")
            if isinstance(cur, dict) and cur.get("token") == creds.get("token"):
                cur["token"] = ""
                state["context"] = None
                state["get_updates_buf"] = ""
                state["last_error"] = "微信授权已失效，请重新扫码授权"

        mutate_state(data_dir, _clear_auth)
        raise ValueError("微信授权已失效，请重新扫码授权")

    if code != 0:
        raise ValueError(f"发送微信通知失败（服务码 {code}）")


class WeChatPoller:
    """Background long-poller receiving ClawBot `绑定通知` messages to refresh context_token."""

    def __init__(self, data_dir: Path) -> None:
        self.data_dir = data_dir
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None

    def is_alive(self) -> bool:
        return self._thread is not None and self._thread.is_alive()

    def start(self) -> bool:
        if self.is_alive():
            return True
        stored = load_state(self.data_dir)
        authenticated, _ = state_flags(stored)
        if not authenticated:
            return False
        self._stop.clear()
        self._thread = threading.Thread(
            target=self._loop,
            name="wechat-ilink-poller",
            daemon=True,
        )
        self._thread.start()
        return True

    def stop(self) -> None:
        self._stop.set()

    def _loop(self) -> None:
        while not self._stop.is_set():
            try:
                stored = load_state(self.data_dir)
            except Exception:
                self._stop.wait(2.0)
                continue
            creds = stored.get("credentials")
            if not isinstance(creds, dict):
                return
            token = str(creds.get("token") or "")
            if not token:
                self._stop.wait(2.0)
                continue
            try:
                url = endpoint_url(str(creds.get("base_url") or ""), "ilink/bot/getupdates")
            except ValueError:
                return
            try:
                response = _post_json(
                    url,
                    token,
                    {
                        "get_updates_buf": str(stored.get("get_updates_buf") or ""),
                        "base_info": base_info(),
                    },
                    UPDATE_TIMEOUT_SECONDS,
                    "监听微信消息",
                )
            except Exception as exc:
                try:
                    mutate_state(self.data_dir, lambda s: s.__setitem__("last_error", str(exc)))
                except Exception:
                    pass
                self._stop.wait(2.0)
                continue

            if self._stop.is_set():
                return

            code = api_code(response.get("ret"), response.get("errcode"))
            if code != 0:
                def _handle_err(state: Dict[str, Any]) -> None:
                    if code == -14:
                        cur = state.get("credentials")
                        if isinstance(cur, dict) and cur.get("token") == token:
                            cur["token"] = ""
                            state["context"] = None
                            state["get_updates_buf"] = ""
                        state["last_error"] = "微信授权已失效，请重新扫码授权"
                    else:
                        state["last_error"] = f"微信监听失败（服务码 {code}）"

                try:
                    mutate_state(self.data_dir, _handle_err)
                except Exception:
                    pass
                self._stop.wait(2.0)
                continue

            def _apply(state: Dict[str, Any]) -> bool:
                ack = apply_updates(state, creds, response)
                state["last_error"] = None
                return ack

            try:
                should_ack = bool(mutate_state(self.data_dir, _apply))
            except Exception:
                should_ack = False

            if should_ack:
                try:
                    send_notification(
                        self.data_dir,
                        "钉钉自动回复通知已绑定",
                        "后续命中规则的钉钉消息将通过此会话提醒你。",
                    )
                except Exception:
                    pass
