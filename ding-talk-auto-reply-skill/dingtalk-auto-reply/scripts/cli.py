#!/usr/bin/env python3
"""Unified non-interactive JSON CLI entrypoint for the DingTalk Auto Reply WorkBuddy Skill.

Zero external dependencies (Python 3.8+ standard library only).
All commands print UTF-8 JSON to stdout and never block waiting for stdin input.
"""

from __future__ import annotations

import argparse
import json
import platform
import sys
import uuid
from pathlib import Path
from typing import Any, Dict, List, Optional

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from config_store import (
    RuleConfig,
    append_log,
    clear_rule_logs,
    daemon_log_path,
    default_data_dir,
    find_rule_by_ref,
    format_schedule_summary,
    load_rules,
    log_path,
    parse_import_rules_json,
    read_tail_log_lines,
    save_rules,
    validate_rule_input,
)
from daemon import (
    ensure_daemon_running,
    get_daemon_status,
    ipc_request,
    stop_daemon,
)
from dws_client import (
    DWS_VERSION,
    dws_auth_info,
    find_dws,
    install_dws_windows,
    login_dws,
    managed_dws_path,
    probe_cli_access,
    search_groups,
    search_people,
)
from wechat_ilink import (
    get_status as wechat_get_status,
    logout as wechat_logout,
    poll_login as wechat_poll_login,
    send_notification as wechat_send_notification,
    start_login as wechat_start_login,
    submit_verify_code as wechat_submit_verify_code,
)
from win_notify import (
    apply_windows_autostart,
    query_windows_autostart,
    send_windows_notification,
)


def _configure_utf8_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        reconf = getattr(stream, "reconfigure", None)
        if callable(reconf):
            try:
                reconf(encoding="utf-8", errors="replace")
            except Exception:
                pass


def _emit(payload: Dict[str, Any]) -> None:
    print(json.dumps(payload, ensure_ascii=False, indent=2))


def _load_json_arg(raw: Optional[str], file_path: Optional[str]) -> Dict[str, Any]:
    if file_path:
        text = Path(file_path).read_text(encoding="utf-8")
        data = json.loads(text)
    elif raw:
        stripped = raw.strip()
        if stripped.startswith("@"):
            text = Path(stripped[1:]).read_text(encoding="utf-8")
            data = json.loads(text)
        else:
            data = json.loads(stripped)
    else:
        return {}
    if not isinstance(data, dict):
        raise ValueError("JSON 参数必须为对象")
    return data


def _parse_bool_flag(val: Optional[str]) -> Optional[bool]:
    if val is None:
        return None
    low = val.strip().lower()
    if low in ("true", "1", "yes", "on"):
        return True
    if low in ("false", "0", "no", "off"):
        return False
    raise ValueError(f"无效的布尔值：{val}（应为 true 或 false）")


def _parse_days_arg(raw: Optional[str]) -> Optional[List[int]]:
    if raw is None:
        return None
    val = raw.strip().lower()
    if val in ("", "all", "everyday", "每天"):
        return []
    if val in ("workdays", "weekdays", "工作日"):
        return [1, 2, 3, 4, 5]
    if val in ("weekend", "weekends", "周末"):
        return [6, 7]
    parts = [p.strip() for p in val.replace("，", ",").split(",") if p.strip()]
    return [int(p) for p in parts]


def _merge_rule_cli_flags(base: Dict[str, Any], args: argparse.Namespace) -> Dict[str, Any]:
    merged = dict(base)
    if args.name is not None:
        merged["name"] = args.name
    if args.group is not None:
        merged["groupIds"] = args.group
    if args.person is not None:
        merged["people"] = args.person
    if args.trigger is not None:
        merged["triggers"] = args.trigger
    if args.trigger_mode is not None:
        merged["triggerMode"] = args.trigger_mode
    if args.exclude is not None:
        merged["excludeKeywords"] = args.exclude
    if args.only_at_me is not None:
        merged["onlyAtMe"] = _parse_bool_flag(args.only_at_me)
    if args.reply is not None:
        merged["replyText"] = args.reply
    if args.reply_file is not None:
        merged["replyText"] = Path(args.reply_file).read_text(encoding="utf-8")
    if args.delay is not None:
        merged["replyDelaySeconds"] = args.delay
    if args.cooldown is not None:
        merged["replyCooldownMinutes"] = args.cooldown
    if args.cooldown_scope is not None:
        merged["cooldownScope"] = args.cooldown_scope
    if args.schedule_start is not None:
        merged["scheduleStart"] = args.schedule_start
    if args.schedule_end is not None:
        merged["scheduleEnd"] = args.schedule_end
    if args.all_day:
        merged["scheduleStart"] = ""
        merged["scheduleEnd"] = ""
    if args.schedule_days is not None:
        merged["scheduleDays"] = _parse_days_arg(args.schedule_days)
    if args.auto_start is not None:
        merged["scheduleAutoStart"] = _parse_bool_flag(args.auto_start)
    if args.ai_tag is not None:
        merged["aiTag"] = _parse_bool_flag(args.ai_tag)
    if args.mention_sender is not None:
        merged["mentionSender"] = _parse_bool_flag(args.mention_sender)
    if args.windows_notify is not None:
        merged["windowsNotify"] = _parse_bool_flag(args.windows_notify)
    if args.wechat_notify is not None:
        merged["wechatNotify"] = _parse_bool_flag(args.wechat_notify)
    return merged


def _rule_view(rule: RuleConfig, running_ids: set) -> Dict[str, Any]:
    view = rule.to_dict()
    view["running"] = rule.id in running_ids
    view["scheduleSummary"] = format_schedule_summary(rule)
    return view


def _cmd_env(data_dir: Path, args: argparse.Namespace) -> Dict[str, Any]:
    runtime = find_dws(data_dir)
    auth = dws_auth_info(runtime) if runtime else None
    cli_access = None if args.skip_access_probe else probe_cli_access(data_dir)
    daemon_st = get_daemon_status(data_dir)
    wechat_st = wechat_get_status(data_dir)
    return {
        "ok": True,
        "platform": sys.platform,
        "pythonVersion": platform.python_version(),
        "dataDir": str(data_dir),
        "dws": {
            "available": runtime is not None,
            "path": str(runtime.display_path) if runtime else None,
            "managedPath": str(managed_dws_path(data_dir)),
            "pinnedVersion": DWS_VERSION,
            "authenticated": auth.authenticated if auth else False,
            "accountName": auth.account_name if auth else None,
            "corpName": auth.corp_name if auth else None,
            "cliAccess": cli_access,
        },
        "daemon": {
            "running": bool(daemon_st.get("running")),
            "pid": daemon_st.get("pid"),
            "runningRuleCount": len(daemon_st.get("runningRules") or []),
            "runningRules": daemon_st.get("runningRules") or [],
            "wechatPollerAlive": bool(daemon_st.get("wechatPollerAlive")),
        },
        "wechat": wechat_st,
        "autostart": {
            "supported": sys.platform == "win32",
            "enabled": query_windows_autostart(),
        },
    }


def _cmd_rule_list(data_dir: Path) -> Dict[str, Any]:
    daemon_st = get_daemon_status(data_dir)
    running_ids = set(daemon_st.get("runningRules") or [])
    rules = load_rules(data_dir)
    return {
        "ok": True,
        "daemonRunning": bool(daemon_st.get("running")),
        "count": len(rules),
        "rules": [_rule_view(r, running_ids) for r in rules],
    }


def _cmd_rule_get(data_dir: Path, ref: str) -> Dict[str, Any]:
    daemon_st = get_daemon_status(data_dir)
    running_ids = set(daemon_st.get("runningRules") or [])
    rule = find_rule_by_ref(load_rules(data_dir), ref)
    return {"ok": True, "rule": _rule_view(rule, running_ids)}


def _cmd_rule_create(data_dir: Path, args: argparse.Namespace) -> Dict[str, Any]:
    base = _load_json_arg(args.json, args.json_file)
    merged = _merge_rule_cli_flags(base, args)
    rule = validate_rule_input(merged, rule_id=str(uuid.uuid4()), is_new=True)
    rules = load_rules(data_dir)
    rules.append(rule)
    save_rules(data_dir, rules)
    append_log(data_dir, rule.id, "规则配置已保存")

    started = False
    warning: Optional[str] = None
    if args.start:
        ensure_daemon_running(data_dir)
        res = ipc_request(data_dir, "POST", "/rules/start", {"ruleId": rule.id})
        if res.get("ok"):
            started = True
        else:
            warning = f"规则已创建，但立即启动失败：{res.get('error', '未知错误')}"
    elif rule.schedule_auto_start:
        # Ensure daemon is alive so auto-start schedule actually works
        if get_daemon_status(data_dir).get("running"):
            try:
                ipc_request(
                    data_dir,
                    "POST",
                    "/rules/reload",
                    {"ruleId": rule.id, "scheduleChanged": True},
                    timeout=5.0,
                )
            except RuntimeError:
                pass
        else:
            ensure_daemon_running(data_dir)

    running_ids = set(get_daemon_status(data_dir).get("runningRules") or [])
    return {
        "ok": True,
        "id": rule.id,
        "started": started,
        "warning": warning,
        "rule": _rule_view(rule, running_ids),
    }


def _cmd_rule_update(data_dir: Path, args: argparse.Namespace) -> Dict[str, Any]:
    rules = load_rules(data_dir)
    existing = find_rule_by_ref(rules, args.id)
    patch = _load_json_arg(args.json, args.json_file)
    combined = existing.to_dict()
    combined.update(patch)
    combined = _merge_rule_cli_flags(combined, args)
    updated = validate_rule_input(combined, rule_id=existing.id, is_new=False)

    daemon_st = get_daemon_status(data_dir)
    was_running = existing.id in set(daemon_st.get("runningRules") or [])
    if was_running and not args.restart_if_running:
        raise ValueError("该规则正在运行中，请加 --restart-if-running 参数保存并重启，或先停止规则")

    schedule_changed = (
        existing.schedule_start != updated.schedule_start
        or existing.schedule_end != updated.schedule_end
        or existing.schedule_days != updated.schedule_days
        or existing.schedule_auto_start != updated.schedule_auto_start
    )

    if was_running:
        ipc_request(
            data_dir,
            "POST",
            "/rules/stop",
            {"ruleId": existing.id, "suppressAutoStart": False},
        )

    new_rules = [updated if r.id == existing.id else r for r in rules]
    save_rules(data_dir, new_rules)
    append_log(data_dir, updated.id, "规则配置已保存")

    restarted = False
    warning: Optional[str] = None
    if daemon_st.get("running"):
        try:
            ipc_request(
                data_dir,
                "POST",
                "/rules/reload",
                {"ruleId": updated.id, "scheduleChanged": schedule_changed},
                timeout=5.0,
            )
        except RuntimeError:
            pass
    if was_running:
        res = ipc_request(data_dir, "POST", "/rules/restart", {"ruleId": updated.id})
        if res.get("ok"):
            restarted = bool(res.get("restarted"))
            warning = res.get("warning")
        else:
            warning = f"配置已保存，但自动重启失败：{res.get('error', '未知错误')}"
    elif updated.schedule_auto_start and not daemon_st.get("running"):
        ensure_daemon_running(data_dir)

    running_ids = set(get_daemon_status(data_dir).get("runningRules") or [])
    return {
        "ok": True,
        "id": updated.id,
        "restarted": restarted,
        "warning": warning,
        "rule": _rule_view(updated, running_ids),
    }


def _cmd_rule_duplicate(data_dir: Path, args: argparse.Namespace) -> Dict[str, Any]:
    rules = load_rules(data_dir)
    src = find_rule_by_ref(rules, args.id)
    cloned_data = src.to_dict()
    cloned_data["name"] = (args.name or f"{src.name} (副本)")[:80]
    cloned = validate_rule_input(cloned_data, rule_id=str(uuid.uuid4()), is_new=False)
    rules.append(cloned)
    save_rules(data_dir, rules)
    append_log(data_dir, cloned.id, f"已从规则“{src.name}”复制创建")
    running_ids = set(get_daemon_status(data_dir).get("runningRules") or [])
    return {"ok": True, "id": cloned.id, "rule": _rule_view(cloned, running_ids)}


def _cmd_rule_delete(data_dir: Path, ref: str) -> Dict[str, Any]:
    rules = load_rules(data_dir)
    target = find_rule_by_ref(rules, ref)
    if get_daemon_status(data_dir).get("running"):
        try:
            ipc_request(
                data_dir,
                "POST",
                "/rules/stop",
                {"ruleId": target.id, "suppressAutoStart": False},
            )
        except RuntimeError:
            pass
    remaining = [r for r in rules if r.id != target.id]
    save_rules(data_dir, remaining)
    clear_rule_logs(data_dir, target.id)
    return {"ok": True, "deletedId": target.id, "deletedName": target.name}


def _cmd_rule_start(data_dir: Path, ref: str) -> Dict[str, Any]:
    rule = find_rule_by_ref(load_rules(data_dir), ref)
    ensure_daemon_running(data_dir)
    res = ipc_request(data_dir, "POST", "/rules/start", {"ruleId": rule.id})
    if not res.get("ok"):
        raise ValueError(str(res.get("error") or "启动规则失败"))
    return {
        "ok": True,
        "id": rule.id,
        "name": rule.name,
        "alreadyRunning": bool(res.get("alreadyRunning")),
        "listenerCount": res.get("listenerCount"),
    }


def _cmd_rule_stop(data_dir: Path, ref: str) -> Dict[str, Any]:
    rule = find_rule_by_ref(load_rules(data_dir), ref)
    if not get_daemon_status(data_dir).get("running"):
        return {"ok": True, "id": rule.id, "name": rule.name, "wasRunning": False}
    res = ipc_request(
        data_dir,
        "POST",
        "/rules/stop",
        {"ruleId": rule.id, "suppressAutoStart": True},
    )
    if not res.get("ok"):
        raise ValueError(str(res.get("error") or "停止规则失败"))
    return {
        "ok": True,
        "id": rule.id,
        "name": rule.name,
        "wasRunning": bool(res.get("wasRunning")),
    }


def _cmd_rule_export(data_dir: Path, out_path: Optional[str]) -> Dict[str, Any]:
    rules = load_rules(data_dir)
    payload = {"rules": [r.to_dict() for r in rules]}
    if out_path:
        dest = Path(out_path).expanduser()
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
        return {"ok": True, "count": len(rules), "file": str(dest)}
    return {"ok": True, "count": len(rules), **payload}


def _cmd_rule_import(data_dir: Path, file_path: str) -> Dict[str, Any]:
    raw = Path(file_path).expanduser().read_text(encoding="utf-8")
    imported = parse_import_rules_json(raw)
    existing = load_rules(data_dir)
    merged = existing + imported
    save_rules(data_dir, merged)
    for rule in imported:
        append_log(data_dir, rule.id, "通过导入配置创建规则")
    if get_daemon_status(data_dir).get("running"):
        for rule in imported:
            try:
                ipc_request(
                    data_dir,
                    "POST",
                    "/rules/reload",
                    {"ruleId": rule.id, "scheduleChanged": True},
                    timeout=5.0,
                )
            except RuntimeError:
                pass
    return {
        "ok": True,
        "imported": len(imported),
        "total": len(merged),
        "importedIds": [r.id for r in imported],
    }


def _add_rule_option_flags(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--json", type=str, default=None, help="Rule JSON string or @path/to/file.json")
    parser.add_argument("--json-file", type=str, default=None, help="Path to rule JSON file")
    parser.add_argument("--name", type=str, default=None, help="Rule name")
    parser.add_argument("--group", action="append", default=None, help="Target group (repeatable: id:cid... or name:...)")
    parser.add_argument("--person", action="append", default=None, help="Target person (repeatable: open:..., user:..., name:...)")
    parser.add_argument("--trigger", action="append", default=None, help="Trigger keyword or regex (repeatable)")
    parser.add_argument("--trigger-mode", choices=("any", "all", "regex"), default=None)
    parser.add_argument("--exclude", action="append", default=None, help="Exclude keyword (repeatable)")
    parser.add_argument("--only-at-me", type=str, default=None, help="true/false")
    parser.add_argument("--reply", type=str, default=None, help="Auto-reply template (empty = watch-only)")
    parser.add_argument("--reply-file", type=str, default=None, help="Read multi-line auto-reply template from UTF-8 file")
    parser.add_argument("--delay", type=int, default=None, help="Reply delay in seconds (0-86400)")
    parser.add_argument("--cooldown", type=int, default=None, help="Reply cooldown in minutes (0-1440)")
    parser.add_argument("--cooldown-scope", choices=("rule", "conversation", "sender"), default=None)
    parser.add_argument("--schedule-start", type=str, default=None, help="HH:MM (empty for all-day)")
    parser.add_argument("--schedule-end", type=str, default=None, help="HH:MM (empty for all-day)")
    parser.add_argument("--all-day", action="store_true", help="Clear daily schedule window to run all day")
    parser.add_argument("--schedule-days", type=str, default=None, help="all | workdays | weekend | 1,2,3,4,5")
    parser.add_argument("--auto-start", type=str, default=None, help="true/false")
    parser.add_argument("--ai-tag", type=str, default=None, help="true/false")
    parser.add_argument("--mention-sender", type=str, default=None, help="true/false")
    parser.add_argument("--windows-notify", type=str, default=None, help="true/false")
    parser.add_argument("--wechat-notify", type=str, default=None, help="true/false")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="cli.py",
        description="DingTalk Auto Reply standalone WorkBuddy Skill CLI",
    )
    parser.add_argument("--data-dir", type=str, default="", help="Override persistent data directory")
    sub = parser.add_subparsers(dest="command", required=True)

    # env
    p_env = sub.add_parser("env", help="Check environment, DWS auth, CLI permission, daemon & WeChat status")
    p_env.add_argument("--skip-access-probe", action="store_true", help="Skip live enterprise CLI access probe")

    # dws
    p_dws = sub.add_parser("dws", help="Manage DingTalk Workspace CLI (DWS)")
    dws_sub = p_dws.add_subparsers(dest="dws_cmd", required=True)
    dws_sub.add_parser("install", help="Install verified official DWS v1.0.57 on Windows")
    p_login = dws_sub.add_parser("login", help="Start DingTalk OAuth QR login via DWS")
    p_login.add_argument("--timeout", type=float, default=180.0, help="Wait timeout in seconds")
    dws_sub.add_parser("check-access", help="Probe enterprise DWS CLI permission")

    # search
    p_search = sub.add_parser("search", help="Search DingTalk groups and contacts/group members")
    search_sub = p_search.add_subparsers(dest="search_cmd", required=True)
    p_sg = search_sub.add_parser("groups", help="Search DingTalk groups by keyword")
    p_sg.add_argument("--query", required=True, type=str)
    p_sp = search_sub.add_parser("people", help="Search group members or org contacts")
    p_sp.add_argument("--query", type=str, default="")
    p_sp.add_argument("--group", action="append", default=[], help="Group ID or name:xxx (repeatable)")

    # rule
    p_rule = sub.add_parser("rule", help="Manage auto-reply rules")
    rule_sub = p_rule.add_subparsers(dest="rule_cmd", required=True)
    rule_sub.add_parser("list", help="List all rules and live running state")

    p_rg = rule_sub.add_parser("get", help="Get one rule by UUID or exact name")
    p_rg.add_argument("--id", required=True, type=str)

    p_rc = rule_sub.add_parser("create", help="Create a new rule")
    _add_rule_option_flags(p_rc)
    p_rc.add_argument("--start", action="store_true", help="Start listening immediately after creation")

    p_ru = rule_sub.add_parser("update", help="Update an existing rule")
    p_ru.add_argument("--id", required=True, type=str)
    _add_rule_option_flags(p_ru)
    p_ru.add_argument(
        "--restart-if-running",
        action="store_true",
        help="Automatically restart the rule if it is currently running",
    )

    p_rdup = rule_sub.add_parser("duplicate", help="Duplicate an existing rule")
    p_rdup.add_argument("--id", required=True, type=str)
    p_rdup.add_argument("--name", type=str, default=None)

    p_rdel = rule_sub.add_parser("delete", help="Delete a rule and its logs")
    p_rdel.add_argument("--id", required=True, type=str)

    p_rstart = rule_sub.add_parser("start", help="Start listening for a rule (auto-starts daemon)")
    p_rstart.add_argument("--id", required=True, type=str)

    p_rstop = rule_sub.add_parser("stop", help="Stop listening for a rule")
    p_rstop.add_argument("--id", required=True, type=str)

    p_rexp = rule_sub.add_parser("export", help="Export all rules as JSON")
    p_rexp.add_argument("--out", type=str, default=None)

    p_rimp = rule_sub.add_parser("import", help="Merge-import rules from JSON file")
    p_rimp.add_argument("--file", required=True, type=str)

    # logs
    p_logs = sub.add_parser("logs", help="View or clear rule and daemon logs")
    logs_sub = p_logs.add_subparsers(dest="logs_cmd", required=True)
    p_lg = logs_sub.add_parser("get", help="Read recent log lines for a rule")
    p_lg.add_argument("--id", required=True, type=str)
    p_lg.add_argument("--limit", type=int, default=100)
    p_lg.add_argument("--filter", type=str, default="")
    p_lc = logs_sub.add_parser("clear", help="Clear log files for a rule")
    p_lc.add_argument("--id", required=True, type=str)
    p_ld = logs_sub.add_parser("daemon", help="Read recent daemon supervisor logs")
    p_ld.add_argument("--limit", type=int, default=100)

    # daemon
    p_daemon = sub.add_parser("daemon", help="Control background listener supervisor daemon")
    daemon_sub = p_daemon.add_subparsers(dest="daemon_cmd", required=True)
    daemon_sub.add_parser("start", help="Start background daemon")
    daemon_sub.add_parser("stop", help="Stop background daemon and all running rules")
    daemon_sub.add_parser("status", help="Show daemon status")

    # autostart
    p_auto = sub.add_parser("autostart", help="Manage Windows login autostart for the daemon")
    auto_sub = p_auto.add_subparsers(dest="autostart_cmd", required=True)
    auto_sub.add_parser("status")
    auto_sub.add_parser("enable")
    auto_sub.add_parser("disable")

    # wechat
    p_wx = sub.add_parser("wechat", help="Manage WeChat ClawBot (iLink) notification binding")
    wx_sub = p_wx.add_subparsers(dest="wechat_cmd", required=True)
    wx_sub.add_parser("status")
    p_wls = wx_sub.add_parser("login-start", help="Generate WeChat ClawBot QR code and open in browser")
    p_wls.add_argument("--no-open", action="store_true", help="Do not auto-open QR HTML page in browser")
    p_wlp = wx_sub.add_parser("login-poll", help="Poll QR scan status")
    p_wlp.add_argument("--wait", type=float, default=30.0, help="Seconds to wait for scan confirmation")
    p_wlv = wx_sub.add_parser("login-verify", help="Submit numeric verification code shown in WeChat")
    p_wlv.add_argument("--code", required=True, type=str)
    wx_sub.add_parser("logout", help="Disconnect WeChat ClawBot credentials")

    # notify
    p_notify = sub.add_parser("notify", help="Test desktop or WeChat notifications")
    notify_sub = p_notify.add_subparsers(dest="notify_cmd", required=True)
    p_nt = notify_sub.add_parser("test", help="Send a test notification")
    p_nt.add_argument("--channel", required=True, choices=("windows", "wechat"))

    return parser


def main(argv: Optional[List[str]] = None) -> int:
    _configure_utf8_stdio()
    parser = build_parser()
    args = parser.parse_args(argv)
    data_dir = Path(args.data_dir).expanduser() if args.data_dir else default_data_dir()

    try:
        cmd = args.command
        if cmd == "env":
            result = _cmd_env(data_dir, args)
        elif cmd == "dws":
            if args.dws_cmd == "install":
                result = {"ok": True, **install_dws_windows(data_dir)}
            elif args.dws_cmd == "login":
                result = {"ok": True, **login_dws(data_dir, timeout=args.timeout)}
            elif args.dws_cmd == "check-access":
                result = {"ok": True, **probe_cli_access(data_dir)}
            else:
                raise ValueError("未知的 dws 子命令")
        elif cmd == "search":
            if args.search_cmd == "groups":
                items = search_groups(data_dir, args.query)
                result = {"ok": True, "count": len(items), "groups": items}
            elif args.search_cmd == "people":
                items = search_people(data_dir, args.query, args.group)
                result = {"ok": True, "count": len(items), "people": items}
            else:
                raise ValueError("未知的 search 子命令")
        elif cmd == "rule":
            rc = args.rule_cmd
            if rc == "list":
                result = _cmd_rule_list(data_dir)
            elif rc == "get":
                result = _cmd_rule_get(data_dir, args.id)
            elif rc == "create":
                result = _cmd_rule_create(data_dir, args)
            elif rc == "update":
                result = _cmd_rule_update(data_dir, args)
            elif rc == "duplicate":
                result = _cmd_rule_duplicate(data_dir, args)
            elif rc == "delete":
                result = _cmd_rule_delete(data_dir, args.id)
            elif rc == "start":
                result = _cmd_rule_start(data_dir, args.id)
            elif rc == "stop":
                result = _cmd_rule_stop(data_dir, args.id)
            elif rc == "export":
                result = _cmd_rule_export(data_dir, args.out)
            elif rc == "import":
                result = _cmd_rule_import(data_dir, args.file)
            else:
                raise ValueError("未知的 rule 子命令")
        elif cmd == "logs":
            if args.logs_cmd == "get":
                rule = find_rule_by_ref(load_rules(data_dir), args.id)
                lines = read_tail_log_lines(
                    log_path(data_dir, rule.id),
                    max_lines=max(1, args.limit),
                    keyword=args.filter,
                )
                result = {"ok": True, "id": rule.id, "name": rule.name, "count": len(lines), "lines": lines}
            elif args.logs_cmd == "clear":
                rule = find_rule_by_ref(load_rules(data_dir), args.id)
                clear_rule_logs(data_dir, rule.id)
                result = {"ok": True, "id": rule.id, "name": rule.name, "cleared": True}
            elif args.logs_cmd == "daemon":
                lines = read_tail_log_lines(daemon_log_path(data_dir), max_lines=max(1, args.limit))
                result = {"ok": True, "count": len(lines), "lines": lines}
            else:
                raise ValueError("未知的 logs 子命令")
        elif cmd == "daemon":
            if args.daemon_cmd == "start":
                result = ensure_daemon_running(data_dir)
            elif args.daemon_cmd == "stop":
                result = {"ok": True, **stop_daemon(data_dir)}
            elif args.daemon_cmd == "status":
                result = get_daemon_status(data_dir)
            else:
                raise ValueError("未知的 daemon 子命令")
        elif cmd == "autostart":
            daemon_script = SCRIPT_DIR / "daemon.py"
            if args.autostart_cmd == "status":
                result = {
                    "ok": True,
                    "supported": sys.platform == "win32",
                    "enabled": query_windows_autostart(),
                }
            elif args.autostart_cmd == "enable":
                result = {"ok": True, **apply_windows_autostart(True, daemon_script, data_dir)}
            elif args.autostart_cmd == "disable":
                result = {"ok": True, **apply_windows_autostart(False, daemon_script, data_dir)}
            else:
                raise ValueError("未知的 autostart 子命令")
        elif cmd == "wechat":
            wc = args.wechat_cmd
            if wc == "status":
                st = wechat_get_status(data_dir)
                if st.get("authenticated") and get_daemon_status(data_dir).get("running"):
                    try:
                        ipc_request(data_dir, "POST", "/wechat/refresh", {}, timeout=5.0)
                    except RuntimeError:
                        pass
                result = {"ok": True, **st}
            elif wc == "login-start":
                view = wechat_start_login(data_dir, open_browser=not args.no_open)
                result = {"ok": True, **view}
            elif wc == "login-poll":
                view = wechat_poll_login(data_dir, wait_seconds=args.wait)
                if view.get("authenticated"):
                    ensure_daemon_running(data_dir)
                    try:
                        ipc_request(data_dir, "POST", "/wechat/refresh", {}, timeout=5.0)
                    except RuntimeError:
                        pass
                result = {"ok": True, **view}
            elif wc == "login-verify":
                view = wechat_submit_verify_code(data_dir, args.code)
                result = {"ok": True, **view}
            elif wc == "logout":
                wechat_logout(data_dir)
                if get_daemon_status(data_dir).get("running"):
                    try:
                        ipc_request(data_dir, "POST", "/wechat/refresh", {}, timeout=5.0)
                    except RuntimeError:
                        pass
                result = {"ok": True, "loggedOut": True}
            else:
                raise ValueError("未知的 wechat 子命令")
        elif cmd == "notify":
            if args.notify_cmd == "test":
                if args.channel == "windows":
                    send_windows_notification(
                        "钉钉自动回复 · 测试通知",
                        "这是一条桌面测试通知，当前系统通知配置正常。",
                    )
                    result = {"ok": True, "channel": "windows", "sent": True}
                elif args.channel == "wechat":
                    wechat_send_notification(
                        data_dir,
                        "钉钉自动回复 · 测试通知",
                        "这是一条微信测试通知，当前 ClawBot 绑定正常。",
                    )
                    result = {"ok": True, "channel": "wechat", "sent": True}
                else:
                    raise ValueError("不支持的通知渠道")
            else:
                raise ValueError("未知的 notify 子命令")
        else:
            raise ValueError(f"未知命令：{cmd}")

        _emit(result)
        return 0
    except Exception as exc:
        _emit({"ok": False, "error": str(exc)})
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
