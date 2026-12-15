#!/usr/bin/env python3
"""Background supervisor daemon with localhost-only HTTP IPC, schedule reconciler,
notification dispatch queues, and WeChat ClawBot long-poller.

Zero external dependencies (Python 3.8+ standard library only).
"""

from __future__ import annotations

import argparse
import datetime as dt
import http.server
import json
import os
import queue
import secrets
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from config_store import (
    RuleConfig,
    append_daemon_log,
    append_log,
    auto_start_retry_delay_seconds,
    current_schedule_window_key,
    default_data_dir,
    format_schedule_summary,
    load_rules,
    preview,
    rule_has_schedule_constraints,
    rule_in_schedule_now,
    rule_should_auto_start,
    seconds_until_next_minute,
    write_file_atomic,
)
from dws_client import (
    CREATE_NO_WINDOW,
    dws_authenticated,
    ensure_personal_event_bus,
    find_dws,
)
from wechat_ilink import (
    WeChatPoller,
    get_status as wechat_get_status,
    send_notification as wechat_send_notification,
)
from win_notify import preferred_background_python, send_windows_notification
from worker_engine import RuleWorker

DAEMON_STATE_FILE = "daemon.json"
CREATE_NEW_PROCESS_GROUP = 0x00000200
WECHAT_NOTIFY_QUEUE_CAPACITY = 64
WINDOWS_NOTIFY_QUEUE_CAPACITY = 32


def daemon_state_path(data_dir: Path) -> Path:
    return data_dir / DAEMON_STATE_FILE


def read_daemon_state(data_dir: Path) -> Optional[Dict[str, Any]]:
    path = daemon_state_path(data_dir)
    if not path.exists():
        return None
    try:
        parsed = json.loads(path.read_text(encoding="utf-8"))
        return parsed if isinstance(parsed, dict) else None
    except Exception:
        return None


def _remove_daemon_state_if_matches(data_dir: Path, pid: int, token: str) -> None:
    current = read_daemon_state(data_dir)
    if current and current.get("pid") == pid and current.get("token") == token:
        try:
            daemon_state_path(data_dir).unlink()
        except OSError:
            pass


def ipc_request(
    data_dir: Path,
    method: str,
    path: str,
    payload: Optional[Dict[str, Any]] = None,
    *,
    timeout: float = 35.0,
) -> Dict[str, Any]:
    info = read_daemon_state(data_dir)
    if not info:
        raise RuntimeError("DAEMON_NOT_RUNNING")
    port = info.get("port")
    token = str(info.get("token") or "")
    if not isinstance(port, int) or port <= 0 or not token:
        raise RuntimeError("DAEMON_NOT_RUNNING")

    url = f"http://127.0.0.1:{port}{path}"
    data = json.dumps(payload, ensure_ascii=False).encode("utf-8") if payload is not None else None
    headers = {"X-Daemon-Token": token}
    if data is not None:
        headers["Content-Type"] = "application/json"

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=timeout) as resp:
            raw = resp.read()
            return json.loads(raw.decode("utf-8", errors="replace"))
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        try:
            parsed = json.loads(raw.decode("utf-8", errors="replace"))
            if isinstance(parsed, dict):
                return parsed
        except Exception:
            pass
        raise RuntimeError(f"守护进程返回 HTTP {exc.code}") from exc
    except Exception as exc:
        raise RuntimeError("DAEMON_NOT_RUNNING") from exc


def get_daemon_status(data_dir: Path) -> Dict[str, Any]:
    try:
        res = ipc_request(data_dir, "GET", "/status", timeout=3.0)
        if res.get("ok"):
            return res
    except RuntimeError:
        pass
    return {
        "ok": True,
        "running": False,
        "pid": None,
        "startedAt": None,
        "uptimeSeconds": 0,
        "runningRules": [],
        "wechatPollerAlive": False,
    }


def ensure_daemon_running(data_dir: Path, timeout: float = 12.0) -> Dict[str, Any]:
    status = get_daemon_status(data_dir)
    if status.get("running"):
        status["alreadyRunning"] = True
        return status

    # Clean stale daemon.json if any
    path = daemon_state_path(data_dir)
    if path.exists():
        try:
            path.unlink()
        except OSError:
            pass

    data_dir.mkdir(parents=True, exist_ok=True)
    daemon_script = Path(__file__).resolve()
    py_exe = preferred_background_python()

    env = os.environ.copy()
    env["PYTHONUTF8"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"

    popen_kwargs: Dict[str, Any] = {
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "close_fds": True,
        "env": env,
    }
    if sys.platform == "win32":
        popen_kwargs["creationflags"] = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
    else:
        popen_kwargs["start_new_session"] = True

    try:
        subprocess.Popen(
            [py_exe, str(daemon_script), "--data-dir", str(data_dir)],
            **popen_kwargs,
        )
    except OSError as exc:
        raise ValueError(f"启动后台守护进程失败：{exc}") from exc

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        st = get_daemon_status(data_dir)
        if st.get("running"):
            st["alreadyRunning"] = False
            return st
        time.sleep(0.15)

    raise ValueError("等待后台守护进程启动超时，请查看 daemon.log")


def stop_daemon(data_dir: Path, timeout: float = 10.0) -> Dict[str, Any]:
    st = get_daemon_status(data_dir)
    if not st.get("running"):
        if daemon_state_path(data_dir).exists():
            try:
                daemon_state_path(data_dir).unlink()
            except OSError:
                pass
        return {"stopped": True, "wasRunning": False}

    pid = st.get("pid")
    try:
        ipc_request(data_dir, "POST", "/shutdown", {}, timeout=5.0)
    except RuntimeError:
        pass

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not get_daemon_status(data_dir).get("running"):
            return {"stopped": True, "wasRunning": True, "pid": pid}
        time.sleep(0.15)

    return {"stopped": False, "wasRunning": True, "pid": pid}


class DaemonSupervisor:
    def __init__(self, data_dir: Path) -> None:
        self.data_dir = data_dir
        self.started_at = dt.datetime.now()
        self.started_mono = time.monotonic()
        self.token = secrets.token_hex(24)

        self._lock = threading.RLock()
        self._rule_locks: Dict[str, threading.Lock] = {}
        self._bus_lock = threading.Lock()
        self._workers: Dict[str, RuleWorker] = {}
        self._suppressed_auto_starts: Dict[str, dt.date] = {}
        self._auto_start_backoff: Dict[str, Tuple[int, float]] = {}

        self._stop_event = threading.Event()
        self._reconcile_wake = threading.Event()

        self._wechat_poller = WeChatPoller(data_dir)
        self._wechat_queue: queue.Queue = queue.Queue(maxsize=WECHAT_NOTIFY_QUEUE_CAPACITY)
        self._windows_queue: queue.Queue = queue.Queue(maxsize=WINDOWS_NOTIFY_QUEUE_CAPACITY)
        self._server: Optional[http.server.ThreadingHTTPServer] = None

    def _rule_lock(self, rule_id: str) -> threading.Lock:
        with self._lock:
            lock = self._rule_locks.get(rule_id)
            if lock is None:
                lock = threading.Lock()
                self._rule_locks[rule_id] = lock
            return lock

    def _reap_workers(self) -> List[str]:
        with self._lock:
            dead = [rid for rid, w in self._workers.items() if not w.is_alive()]
            for rid in dead:
                self._workers.pop(rid, None)
            return sorted(self._workers.keys())

    def _on_worker_exit(self, rule_id: str, reason: str) -> None:
        with self._lock:
            worker = self._workers.get(rule_id)
            if worker is not None and not worker.is_alive():
                self._workers.pop(rule_id, None)
        append_daemon_log(self.data_dir, f"规则 {rule_id} 监听退出：{reason}")

    def _on_notification(
        self,
        rule_id: str,
        title: str,
        body: str,
        windows: bool,
        wechat: bool,
    ) -> None:
        if windows:
            try:
                self._windows_queue.put_nowait((rule_id, title, body))
            except queue.Full:
                append_log(self.data_dir, rule_id, "Windows 通知队列已满，已跳过本条通知")
        if wechat:
            try:
                self._wechat_queue.put_nowait((rule_id, title, body))
            except queue.Full:
                append_log(self.data_dir, rule_id, "微信通知队列已满，已跳过本条通知")

    def _windows_notify_loop(self) -> None:
        while not self._stop_event.is_set():
            try:
                item = self._windows_queue.get(timeout=0.5)
            except queue.Empty:
                continue
            if item is None:
                return
            rule_id, title, body = item
            try:
                send_windows_notification(title, body)
                append_log(self.data_dir, rule_id, "已请求 Windows 系统通知")
            except Exception as exc:
                append_log(self.data_dir, rule_id, f"Windows 系统通知失败：{preview(str(exc))}")

    def _wechat_notify_loop(self) -> None:
        while not self._stop_event.is_set():
            try:
                item = self._wechat_queue.get(timeout=0.5)
            except queue.Empty:
                continue
            if item is None:
                return
            rule_id, title, body = item
            try:
                wechat_send_notification(self.data_dir, title, body)
                append_log(self.data_dir, rule_id, "微信通知发送成功")
            except Exception as exc:
                append_log(self.data_dir, rule_id, f"微信通知失败：{preview(str(exc))}")

    def refresh_wechat_poller(self) -> bool:
        try:
            st = wechat_get_status(self.data_dir)
        except Exception:
            st = {"authenticated": False}
        if st.get("authenticated"):
            return self._wechat_poller.start()
        self._wechat_poller.stop()
        return False

    def start_rule(self, rule_id: str, *, from_scheduler: bool = False) -> Dict[str, Any]:
        lock = self._rule_lock(rule_id)
        with lock:
            return self._start_rule_locked(rule_id, from_scheduler=from_scheduler)

    def _start_rule_locked(self, rule_id: str, *, from_scheduler: bool = False) -> Dict[str, Any]:
        if self._stop_event.is_set():
            raise ValueError("后台服务正在退出，无法启动规则")
        self._reap_workers()
        with self._lock:
            existing = self._workers.get(rule_id)
            if existing is not None and existing.is_alive():
                return {"ruleId": rule_id, "alreadyRunning": True}

        rules = load_rules(self.data_dir)
        rule = next((r for r in rules if r.id == rule_id), None)
        if rule is None:
            raise ValueError("规则不存在")

        if rule_has_schedule_constraints(rule) and not rule_in_schedule_now(rule):
            raise ValueError(f"当前不在运行时段（{format_schedule_summary(rule)}），无法启动规则")

        dws = find_dws(self.data_dir)
        if dws is None:
            raise ValueError("未找到 DWS，请先执行 dws install 安装 DingTalk Workspace CLI v1.0.57+")
        if not dws_authenticated(dws):
            raise ValueError("DWS 尚未授权，请先执行 dws login 完成扫码授权")

        with self._bus_lock:
            ensure_personal_event_bus(dws)

        if self._stop_event.is_set():
            raise ValueError("后台服务正在退出，无法启动规则")
        if rule_has_schedule_constraints(rule) and not rule_in_schedule_now(rule):
            raise ValueError(f"当前不在运行时段（{format_schedule_summary(rule)}），无法启动规则")

        worker = RuleWorker(
            rule=rule,
            data_dir=self.data_dir,
            dws=dws,
            bus_lock=self._bus_lock,
            on_notification=self._on_notification,
            on_exit=self._on_worker_exit,
        )
        listener_count = worker.start(timeout=30.0)
        with self._lock:
            if self._stop_event.is_set():
                worker.stop()
                raise ValueError("后台服务正在退出，无法启动规则")
            self._workers[rule_id] = worker
            if not from_scheduler:
                self._suppressed_auto_starts.pop(rule_id, None)
            self._auto_start_backoff.pop(rule_id, None)

        append_log(
            self.data_dir,
            rule_id,
            "已进入运行时段，自动启动" if from_scheduler else "规则监听已启动",
        )
        return {"ruleId": rule_id, "alreadyRunning": False, "listenerCount": listener_count}

    def stop_rule(self, rule_id: str, *, suppress_auto_start: bool = True) -> Dict[str, Any]:
        lock = self._rule_lock(rule_id)
        with lock:
            return self._stop_rule_locked(rule_id, suppress_auto_start=suppress_auto_start)

    def _stop_rule_locked(self, rule_id: str, *, suppress_auto_start: bool = True) -> Dict[str, Any]:
        with self._lock:
            worker = self._workers.pop(rule_id, None)

        if worker is not None:
            worker.stop()
            append_log(self.data_dir, rule_id, "规则监听已停止")

        if suppress_auto_start:
            try:
                rules = load_rules(self.data_dir)
                rule = next((r for r in rules if r.id == rule_id), None)
                if rule is not None and rule.schedule_auto_start:
                    win = current_schedule_window_key(rule)
                    if win is not None:
                        with self._lock:
                            self._suppressed_auto_starts[rule_id] = win
            except Exception:
                pass
        return {"ruleId": rule_id, "wasRunning": worker is not None}

    def restart_rule(self, rule_id: str) -> Dict[str, Any]:
        lock = self._rule_lock(rule_id)
        with lock:
            self._reap_workers()
            with self._lock:
                was_running = rule_id in self._workers
            if was_running:
                self._stop_rule_locked(rule_id, suppress_auto_start=False)
            rules = load_rules(self.data_dir)
            rule = next((r for r in rules if r.id == rule_id), None)
            if rule is None:
                raise ValueError("规则不存在")
            if rule_has_schedule_constraints(rule) and not rule_in_schedule_now(rule):
                warning = f"规则已保存；新运行时段 {format_schedule_summary(rule)} 不包含当前时间，规则已保持停止"
                append_log(self.data_dir, rule_id, warning)
                return {"ruleId": rule_id, "restarted": False, "warning": warning}
            try:
                self._start_rule_locked(rule_id, from_scheduler=False)
                append_log(self.data_dir, rule_id, "配置更新后已自动重启")
                return {"ruleId": rule_id, "restarted": True, "warning": None}
            except Exception as exc:
                warning = f"配置已保存，但自动重启失败：{exc}"
                append_log(self.data_dir, rule_id, warning)
                return {"ruleId": rule_id, "restarted": False, "warning": warning}

    def reload_rule_metadata(self, rule_id: str, *, schedule_changed: bool = True) -> None:
        with self._lock:
            if schedule_changed:
                self._suppressed_auto_starts.pop(rule_id, None)
            self._auto_start_backoff.pop(rule_id, None)
        self._reconcile_wake.set()

    def reconcile_schedules(self) -> None:
        if self._stop_event.is_set():
            return
        try:
            rules = load_rules(self.data_dir)
        except Exception as exc:
            append_daemon_log(self.data_dir, f"调度检查读取配置失败：{exc}")
            return

        running_set = set(self._reap_workers())
        with self._lock:
            suppressed = dict(self._suppressed_auto_starts)

        for rule in rules:
            if self._stop_event.is_set():
                return
            is_running = rule.id in running_set
            current_window = current_schedule_window_key(rule)
            need_stop = current_window is None and is_running
            need_start = (not need_stop) and rule_should_auto_start(
                rule, is_running, suppressed.get(rule.id), current_window
            )
            if not need_stop and not need_start:
                continue

            lock = self._rule_lock(rule.id)
            if not lock.acquire(blocking=False):
                continue
            try:
                if self._stop_event.is_set():
                    return
                latest_running = rule.id in set(self._reap_workers())
                if need_stop and latest_running:
                    append_log(self.data_dir, rule.id, "已超出每日运行时段，自动停止")
                    try:
                        self._stop_rule_locked(rule.id, suppress_auto_start=False)
                    except Exception as exc:
                        append_log(self.data_dir, rule.id, f"定时停止失败：{preview(str(exc))}")
                elif need_start and not latest_running:
                    now_mono = time.monotonic()
                    with self._lock:
                        bo = self._auto_start_backoff.get(rule.id)
                        still_suppressed = self._suppressed_auto_starts.get(rule.id)
                    if bo is not None and now_mono < bo[1]:
                        continue
                    if rule_should_auto_start(
                        rule, False, still_suppressed, current_schedule_window_key(rule)
                    ):
                        try:
                            self._start_rule_locked(rule.id, from_scheduler=True)
                        except Exception as exc:
                            with self._lock:
                                prev_fail = self._auto_start_backoff.get(rule.id, (0, 0.0))[0]
                                count = prev_fail + 1
                                delay = auto_start_retry_delay_seconds(count)
                                self._auto_start_backoff[rule.id] = (count, time.monotonic() + delay)
                            append_log(
                                self.data_dir,
                                rule.id,
                                f"定时启动失败（第 {count} 次，将于 {delay // 60} 分钟后重试）：{preview(str(exc))}",
                            )
            finally:
                lock.release()

    def _scheduler_loop(self) -> None:
        # Initial reconciliation right after boot
        self._stop_event.wait(0.5)
        while not self._stop_event.is_set():
            self.reconcile_schedules()
            wait_s = seconds_until_next_minute(dt.datetime.now().second)
            self._reconcile_wake.clear()
            # Wait until next minute boundary OR manual wake OR shutdown
            deadline = time.monotonic() + wait_s
            while not self._stop_event.is_set() and not self._reconcile_wake.is_set():
                remain = deadline - time.monotonic()
                if remain <= 0:
                    break
                self._reconcile_wake.wait(timeout=min(0.5, remain))

    def status_view(self) -> Dict[str, Any]:
        running_rules = self._reap_workers()
        return {
            "ok": True,
            "running": True,
            "pid": os.getpid(),
            "startedAt": self.started_at.strftime("%Y-%m-%d %H:%M:%S"),
            "uptimeSeconds": int(time.monotonic() - self.started_mono),
            "runningRules": running_rules,
            "wechatPollerAlive": self._wechat_poller.is_alive(),
            "dataDir": str(self.data_dir),
        }

    def shutdown(self) -> None:
        if self._stop_event.is_set():
            return
        self._stop_event.set()
        self._reconcile_wake.set()
        self._wechat_poller.stop()

        with self._lock:
            workers = list(self._workers.items())
            self._workers.clear()
        for rule_id, worker in workers:
            try:
                worker.stop()
                append_log(self.data_dir, rule_id, "后台服务关闭，规则监听已停止")
            except Exception:
                pass

        for q in (self._windows_queue, self._wechat_queue):
            try:
                q.put_nowait(None)
            except queue.Full:
                pass

        _remove_daemon_state_if_matches(self.data_dir, os.getpid(), self.token)
        append_daemon_log(self.data_dir, "后台守护进程已停止")
        if self._server is not None:
            threading.Thread(target=self._server.shutdown, daemon=True).start()

    def serve_forever(self) -> None:
        # Guard against duplicate daemons for same data_dir
        if get_daemon_status(self.data_dir).get("running"):
            return

        supervisor = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def _send_json(self, code: int, body: Dict[str, Any]) -> None:
                raw = json.dumps(body, ensure_ascii=False).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _check_auth(self) -> bool:
                tok = self.headers.get("X-Daemon-Token", "")
                if tok != supervisor.token:
                    self._send_json(403, {"ok": False, "error": "无效的访问令牌"})
                    return False
                return True

            def _read_json(self) -> Dict[str, Any]:
                length = int(self.headers.get("Content-Length", "0") or "0")
                if length <= 0:
                    return {}
                raw = self.rfile.read(min(length, 1024 * 1024))
                parsed = json.loads(raw.decode("utf-8", errors="replace"))
                if not isinstance(parsed, dict):
                    raise ValueError("请求体必须为 JSON 对象")
                return parsed

            def do_GET(self) -> None:
                if not self._check_auth():
                    return
                if self.path in ("/health", "/status"):
                    self._send_json(200, supervisor.status_view())
                else:
                    self._send_json(404, {"ok": False, "error": "未知接口"})

            def do_POST(self) -> None:
                if not self._check_auth():
                    return
                try:
                    body = self._read_json()
                    if self.path == "/rules/start":
                        res = supervisor.start_rule(str(body.get("ruleId") or ""))
                        self._send_json(200, {"ok": True, **res})
                    elif self.path == "/rules/stop":
                        res = supervisor.stop_rule(
                            str(body.get("ruleId") or ""),
                            suppress_auto_start=bool(body.get("suppressAutoStart", True)),
                        )
                        self._send_json(200, {"ok": True, **res})
                    elif self.path == "/rules/restart":
                        res = supervisor.restart_rule(str(body.get("ruleId") or ""))
                        self._send_json(200, {"ok": True, **res})
                    elif self.path == "/rules/reload":
                        supervisor.reload_rule_metadata(
                            str(body.get("ruleId") or ""),
                            schedule_changed=bool(body.get("scheduleChanged", True)),
                        )
                        self._send_json(200, {"ok": True})
                    elif self.path == "/wechat/refresh":
                        alive = supervisor.refresh_wechat_poller()
                        self._send_json(200, {"ok": True, "wechatPollerAlive": alive})
                    elif self.path == "/shutdown":
                        self._send_json(200, {"ok": True})
                        threading.Thread(target=supervisor.shutdown, daemon=True).start()
                    else:
                        self._send_json(404, {"ok": False, "error": "未知接口"})
                except Exception as exc:
                    self._send_json(400, {"ok": False, "error": str(exc)})

        class LocalThreadingServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = LocalThreadingServer(("127.0.0.1", 0), Handler)
        port = self._server.server_address[1]

        state_payload = {
            "pid": os.getpid(),
            "port": port,
            "token": self.token,
            "startedAt": self.started_at.strftime("%Y-%m-%d %H:%M:%S"),
            "dataDir": str(self.data_dir),
        }
        write_file_atomic(
            daemon_state_path(self.data_dir),
            json.dumps(state_payload, ensure_ascii=False, indent=2).encode("utf-8"),
            "守护进程状态",
        )
        append_daemon_log(self.data_dir, f"后台守护进程已启动 pid={os.getpid()} port={port}")

        threading.Thread(target=self._windows_notify_loop, name="win-notify", daemon=True).start()
        threading.Thread(target=self._wechat_notify_loop, name="wechat-notify", daemon=True).start()
        threading.Thread(target=self._scheduler_loop, name="schedule-reconciler", daemon=True).start()
        self.refresh_wechat_poller()

        def _handle_sig(_signum: int, _frame: Any) -> None:
            threading.Thread(target=self.shutdown, daemon=True).start()

        for sig_name in ("SIGINT", "SIGTERM"):
            sig = getattr(signal, sig_name, None)
            if sig is not None:
                try:
                    signal.signal(sig, _handle_sig)
                except Exception:
                    pass

        try:
            self._server.serve_forever(poll_interval=0.5)
        finally:
            self.shutdown()
            try:
                self._server.server_close()
            except Exception:
                pass


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="DingTalk Auto Reply background supervisor daemon")
    parser.add_argument("--data-dir", type=str, default="", help="Data directory path")
    args = parser.parse_args(argv)
    data_dir = Path(args.data_dir).expanduser() if args.data_dir else default_data_dir()
    data_dir.mkdir(parents=True, exist_ok=True)
    supervisor = DaemonSupervisor(data_dir)
    supervisor.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
