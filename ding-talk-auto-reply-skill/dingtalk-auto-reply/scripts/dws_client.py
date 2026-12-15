#!/usr/bin/env python3
"""DingTalk Workspace CLI (DWS) discovery, verified Windows installer, auth, search & event bus.

Zero external dependencies (Python 3.8+ standard library only).
Mirrors the verified logic of src-tauri/src/dws.rs.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

from config_store import parse_group

DWS_VERSION = "v1.0.57"
DWS_WINDOWS_AMD64_URL = (
    "https://github.com/DingTalk-Real-AI/dingtalk-workspace-cli/releases/download/"
    "v1.0.57/dws-windows-amd64.zip"
)
DWS_WINDOWS_AMD64_MIRRORS = (
    "https://cdn.jsdelivr.net/npm/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
    "https://unpkg.com/dingtalk-workspace-cli@1.0.57/assets/dws-windows-amd64.zip",
)
DWS_NPM_TARBALL_URL = (
    "https://registry.npmmirror.com/dingtalk-workspace-cli/-/dingtalk-workspace-cli-1.0.57.tgz"
)
DWS_WINDOWS_AMD64_SHA256 = (
    "db574ed014217f871acafed95bc0dd9ed760bae032601259b985465907791990"
)

CREATE_NO_WINDOW = 0x08000000

INSTALL_DWS_POWERSHELL = r"""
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
"""


@dataclass(frozen=True)
class DwsRuntime:
    program: Path
    script: Optional[Path]
    display_path: Path

    def build_argv(self, args: Sequence[str]) -> List[str]:
        argv = [str(self.program)]
        if self.script is not None:
            argv.append(str(self.script))
        argv.extend(args)
        return argv


@dataclass(frozen=True)
class DwsAuthInfo:
    authenticated: bool = False
    account_name: Optional[str] = None
    corp_name: Optional[str] = None

    def to_dict(self) -> Dict[str, Any]:
        return {
            "authenticated": self.authenticated,
            "accountName": self.account_name,
            "corpName": self.corp_name,
        }


def subprocess_kwargs(*, hide_window: bool = True) -> Dict[str, Any]:
    kwargs: Dict[str, Any] = {}
    if sys.platform == "win32" and hide_window:
        kwargs["creationflags"] = CREATE_NO_WINDOW
    return kwargs


def dws_env(extra: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    env = os.environ.copy()
    env.pop("DWS_AGENT_PRODUCT", None)
    env.pop("DWS_EVENT_BUS_READY_FD", None)
    if extra:
        env.update(extra)
    return env


def normalized_key(value: str) -> str:
    return "".join(ch.lower() for ch in value if ch not in ("_", "-"))


def value_text(value: Any) -> Optional[str]:
    if isinstance(value, str):
        return value
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return str(value)
    if isinstance(value, dict):
        for k, v in value.items():
            if normalized_key(str(k)) in ("text", "content"):
                return value_text(v)
    return None


def find_field(value: Any, names: Sequence[str]) -> Optional[str]:
    wanted = {normalized_key(name) for name in names}

    def _search(node: Any) -> Optional[str]:
        if isinstance(node, dict):
            for k, v in node.items():
                if normalized_key(str(k)) in wanted:
                    text = value_text(v)
                    if text is not None:
                        return text
            for v in node.values():
                found = _search(v)
                if found is not None:
                    return found
        elif isinstance(node, list):
            for item in node:
                found = _search(item)
                if found is not None:
                    return found
        return None

    return _search(value)


def find_bool_field(value: Any, names: Sequence[str]) -> Optional[bool]:
    wanted = {normalized_key(name) for name in names}

    def _search(node: Any) -> Optional[bool]:
        if isinstance(node, dict):
            for k, v in node.items():
                if normalized_key(str(k)) in wanted:
                    if isinstance(v, bool):
                        return v
                    if isinstance(v, str):
                        low = v.strip().lower()
                        if low == "true":
                            return True
                        if low == "false":
                            return False
            for v in node.values():
                found = _search(v)
                if found is not None:
                    return found
        elif isinstance(node, list):
            for item in node:
                found = _search(item)
                if found is not None:
                    return found
        return None

    return _search(value)


def managed_dws_path(data_dir: Path) -> Path:
    binary = "dws.exe" if sys.platform == "win32" else "dws"
    return data_dir / "dws" / binary


def _find_on_path(name: str) -> Optional[Path]:
    found = shutil.which(name)
    if found:
        path = Path(found)
        if path.is_file():
            return path
    return None


def dws_runtime(path: Path) -> Optional[DwsRuntime]:
    if not path.is_file():
        return None
    suffix = path.suffix.lower()
    if suffix == ".exe":
        return DwsRuntime(program=path, script=None, display_path=path)
    if suffix == ".cmd":
        npm_root = path.parent
        package_root = npm_root / "node_modules" / "dingtalk-workspace-cli"
        vendor = package_root / "vendor" / "dws.exe"
        if vendor.is_file():
            return DwsRuntime(program=vendor, script=None, display_path=path)
        script = package_root / "bin" / "dws.js"
        if not script.is_file():
            return None
        bundled_node = npm_root / "node.exe"
        node_prog = bundled_node if bundled_node.is_file() else _find_on_path("node.exe") or _find_on_path("node")
        if node_prog is None:
            return None
        return DwsRuntime(program=node_prog, script=script, display_path=path)
    # Non-Windows executable or Python script fallback (useful on macOS/Linux & tests)
    if sys.platform != "win32" and os.access(path, os.X_OK):
        return DwsRuntime(program=path, script=None, display_path=path)
    if suffix == ".py":
        return DwsRuntime(program=Path(sys.executable), script=path, display_path=path)
    return None


def find_dws(data_dir: Path) -> Optional[DwsRuntime]:
    # 1. Skill-managed directory
    for candidate_name in ("dws.exe", "dws"):
        rt = dws_runtime(data_dir / "dws" / candidate_name)
        if rt is not None:
            return rt

    # 2. DWS_PATH env var
    dws_env_path = os.environ.get("DWS_PATH", "").strip()
    if dws_env_path:
        rt = dws_runtime(Path(dws_env_path))
        if rt is not None:
            return rt

    # 3. %USERPROFILE%\.local\bin
    user_profile = os.environ.get("USERPROFILE", "").strip()
    if user_profile:
        local_bin = Path(user_profile) / ".local" / "bin"
        for name in ("dws.exe", "dws.cmd"):
            rt = dws_runtime(local_bin / name)
            if rt is not None:
                return rt

    # 4. %APPDATA%\npm\dws.cmd
    app_data = os.environ.get("APPDATA", "").strip()
    if app_data:
        rt = dws_runtime(Path(app_data) / "npm" / "dws.cmd")
        if rt is not None:
            return rt

    # 5. Desktop app default managed dir (convenience if user previously installed desktop app)
    local_app_data = os.environ.get("LOCALAPPDATA", "").strip()
    if local_app_data:
        for folder in ("com.dingtalk.autoreply", "dingtalk-auto-reply"):
            rt = dws_runtime(Path(local_app_data) / folder / "dws" / "dws.exe")
            if rt is not None:
                return rt

    # 6. System PATH
    names = ("dws.exe", "dws.cmd") if sys.platform == "win32" else ("dws",)
    for name in names:
        found = _find_on_path(name)
        if found is not None:
            rt = dws_runtime(found)
            if rt is not None:
                return rt
    return None


def output_error(proc: subprocess.CompletedProcess) -> str:
    raw = proc.stderr if (proc.stderr and proc.stderr.strip()) else (proc.stdout or "")
    if isinstance(raw, bytes):
        text = raw.decode("utf-8", errors="replace")
    else:
        text = str(raw)
    text = text.replace("\r", " ").replace("\n", " ").strip()
    if len(text) > 500:
        text = text[-500:]
    if not text:
        return f"DWS 退出码 {proc.returncode}"
    return text


def run_dws(
    runtime: DwsRuntime,
    args: Sequence[str],
    *,
    timeout: Optional[float] = 30.0,
) -> subprocess.CompletedProcess:
    return subprocess.run(
        runtime.build_argv(args),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=dws_env(),
        timeout=timeout,
        **subprocess_kwargs(hide_window=True),
    )


def run_dws_json(
    runtime: DwsRuntime,
    args: Sequence[str],
    action: str,
    *,
    timeout: Optional[float] = 30.0,
) -> Any:
    try:
        proc = run_dws(runtime, args, timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        raise ValueError(f"{action}超时") from exc
    except OSError as exc:
        raise ValueError(f"{action}失败：{exc}") from exc

    if proc.returncode != 0:
        raise ValueError(f"{action}失败：{output_error(proc)}")
    try:
        return json.loads(proc.stdout.decode("utf-8", errors="replace"))
    except json.JSONDecodeError as exc:
        raise ValueError(f"{action}返回无效 JSON：{exc}") from exc


def parse_auth_info_json(raw_bytes: bytes) -> DwsAuthInfo:
    try:
        value = json.loads(raw_bytes.decode("utf-8", errors="replace"))
    except json.JSONDecodeError:
        return DwsAuthInfo()
    if not isinstance(value, dict) or not bool(value.get("authenticated", False)):
        return DwsAuthInfo()
    account_name = find_field(
        value,
        (
            "user_name",
            "userName",
            "nick",
            "name",
            "display_name",
            "displayName",
            "user_id",
            "userId",
        ),
    )
    if account_name is not None:
        account_name = account_name.strip() or None
    corp_name = find_field(
        value,
        (
            "corp_name",
            "corpName",
            "org_name",
            "orgName",
            "tenant_name",
            "tenantName",
            "corp_id",
            "corpId",
        ),
    )
    if corp_name is not None:
        corp_name = corp_name.strip() or None
    return DwsAuthInfo(authenticated=True, account_name=account_name, corp_name=corp_name)


def dws_auth_info(runtime: DwsRuntime) -> DwsAuthInfo:
    try:
        proc = run_dws(runtime, ["auth", "status", "-f", "json"], timeout=15.0)
    except (OSError, subprocess.TimeoutExpired):
        return DwsAuthInfo()
    if proc.returncode != 0:
        return DwsAuthInfo()
    return parse_auth_info_json(proc.stdout)


def dws_authenticated(runtime: DwsRuntime) -> bool:
    return dws_auth_info(runtime).authenticated


def classify_cli_error(raw: str) -> Tuple[str, str]:
    lower = (raw or "").lower()
    unauth_needles = (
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
    )
    if any(needle in lower for needle in unauth_needles):
        return "unauthenticated", "钉钉授权状态已失效，请重新执行扫码授权。"

    blocked_needles = (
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
    )
    if any(needle in lower for needle in blocked_needles):
        return (
            "blocked",
            "检测到当前企业未开通“DWS CLI 管理”或账号不在可用范围，请联系钉钉管理员开通后等待约 5 分钟重试。",
        )

    return "error", "检测企业 CLI 权限时出现异常，请检查网络或查看详情。"


def _compact_probe_text(raw: str) -> str:
    text = (raw or "").replace("\r", " ").replace("\n", " ").strip()
    if len(text) > 280:
        text = text[-280:]
    return text


def evaluate_cli_probe_output(success: bool, stdout: bytes, stderr: bytes) -> Dict[str, Any]:
    if success:
        try:
            value = json.loads(stdout.decode("utf-8", errors="replace"))
        except json.JSONDecodeError:
            value = None
        if isinstance(value, dict):
            errcode = value.get("errcode")
            explicitly_failed = (
                value.get("ok") is False
                or value.get("success") is False
                or (isinstance(errcode, int) and errcode != 0)
            )
            if explicitly_failed:
                raw = find_field(value, ("message", "errmsg", "error", "detail", "code")) or stdout.decode(
                    "utf-8", errors="replace"
                )
                status, message = classify_cli_error(raw)
                return {
                    "status": status,
                    "message": message,
                    "detail": _compact_probe_text(raw),
                }
        return {
            "status": "ok",
            "message": "企业 DWS CLI 权限正常，可以监听和自动回复消息。",
            "detail": None,
        }

    raw_bytes = stderr if stderr.strip() else stdout
    detail = _compact_probe_text(raw_bytes.decode("utf-8", errors="replace"))
    status, message = classify_cli_error(detail)
    return {
        "status": status,
        "message": message,
        "detail": detail or None,
    }


def probe_cli_access(data_dir: Path) -> Dict[str, Any]:
    runtime = find_dws(data_dir)
    if runtime is None:
        return {
            "status": "not_installed",
            "message": "尚未安装 DWS，请先执行一键安装或手动安装。",
            "detail": None,
        }
    if not dws_authenticated(runtime):
        return {
            "status": "unauthenticated",
            "message": "请先完成钉钉扫码授权；授权后将自动检测企业 CLI 权限。",
            "detail": None,
        }
    try:
        proc = run_dws(
            runtime,
            [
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
            ],
            timeout=10.0,
        )
    except subprocess.TimeoutExpired:
        return {
            "status": "error",
            "message": "检测企业 CLI 权限超时（10 秒），请检查网络或代理设置后重试。",
            "detail": None,
        }
    except OSError as exc:
        return {
            "status": "error",
            "message": "无法启动 DWS 执行权限检测",
            "detail": _compact_probe_text(str(exc)),
        }
    return evaluate_cli_probe_output(proc.returncode == 0, proc.stdout, proc.stderr)


def event_bus_running_json(raw_bytes: bytes) -> bool:
    try:
        value = json.loads(raw_bytes.decode("utf-8", errors="replace"))
    except json.JSONDecodeError:
        return False
    if not isinstance(value, dict):
        return False
    bus = value.get("bus")
    if not isinstance(bus, dict):
        return False
    entry = bus.get("entry")
    live = bus.get("live")
    if not isinstance(entry, dict) or not isinstance(live, dict):
        return False
    source_state = live.get("source_state")
    if not isinstance(source_state, dict):
        return False
    holder_pid = entry.get("holder_pid")
    return (
        entry.get("state") == "running"
        and isinstance(holder_pid, int)
        and holder_pid > 0
        and source_state.get("state") == "connected"
    )


def event_bus_running(runtime: DwsRuntime) -> bool:
    try:
        proc = run_dws(runtime, ["event", "status", "--format", "json"], timeout=10.0)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return proc.returncode == 0 and event_bus_running_json(proc.stdout)


def ensure_personal_event_bus(runtime: DwsRuntime) -> None:
    if sys.platform != "win32":
        return
    if event_bus_running(runtime):
        return
    # DWS v1.0.57 cannot auto-fork its personal event bus on Windows; start it explicitly.
    try:
        bus = subprocess.Popen(
            runtime.build_argv(
                [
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
                ]
            ),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=dws_env(),
            **subprocess_kwargs(hide_window=True),
        )
    except OSError as exc:
        raise ValueError(f"启动 DWS Windows 事件总线失败：{exc}") from exc

    deadline = time.monotonic() + 5.0
    while True:
        if event_bus_running(runtime):
            return
        code = bus.poll()
        if code is not None:
            if event_bus_running(runtime):
                return
            raise ValueError(f"DWS Windows 事件总线提前退出：exit {code}")
        if time.monotonic() >= deadline:
            raise ValueError("等待 DWS Windows 事件总线就绪超时")
        time.sleep(0.1)


def _powershell_exe() -> str:
    sys_root = os.environ.get("SystemRoot", "").strip()
    if sys_root:
        candidate = Path(sys_root) / "System32" / "WindowsPowerShell" / "v1.0" / "powershell.exe"
        if candidate.is_file():
            return str(candidate)
    return "powershell.exe"


def install_dws_windows(data_dir: Path) -> Dict[str, Any]:
    existing = find_dws(data_dir)
    if existing is not None:
        return {
            "installed": True,
            "alreadyInstalled": True,
            "path": str(existing.display_path),
        }
    if sys.platform != "win32":
        raise ValueError("一键安装 DWS 目前仅支持 Windows")

    target_exe = managed_dws_path(data_dir)
    install_dir = target_exe.parent
    install_dir.mkdir(parents=True, exist_ok=True)

    env = dws_env(
        {
            "DWS_CURSOR_INSTALL_DIR": str(install_dir),
            "DWS_CURSOR_DOWNLOAD_URL": DWS_WINDOWS_AMD64_URL,
            "DWS_CURSOR_MIRROR_URLS": "|".join(DWS_WINDOWS_AMD64_MIRRORS),
            "DWS_CURSOR_NPM_TARBALL": DWS_NPM_TARBALL_URL,
            "DWS_CURSOR_EXPECTED_SHA": DWS_WINDOWS_AMD64_SHA256,
        }
    )
    try:
        proc = subprocess.run(
            [
                _powershell_exe(),
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                INSTALL_DWS_POWERSHELL,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            timeout=240.0,
            **subprocess_kwargs(hide_window=True),
        )
    except subprocess.TimeoutExpired as exc:
        raise ValueError("下载安装 DWS 超时，请检查网络或代理设置") from exc
    except OSError as exc:
        raise ValueError(f"启动 DWS 安装程序失败：{exc}") from exc

    if proc.returncode != 0:
        raise ValueError(f"安装 DWS 失败：{output_error(proc)}")

    rt = dws_runtime(target_exe)
    if rt is None:
        raise ValueError("DWS 安装完成但未找到 dws.exe")

    try:
        ver_proc = run_dws(rt, ["version", "--format", "json"], timeout=15.0)
        ver_data = json.loads(ver_proc.stdout.decode("utf-8", errors="replace"))
        installed_version = ver_data.get("version") if isinstance(ver_data, dict) else None
    except Exception:
        ver_proc = None
        installed_version = None

    if ver_proc is None or ver_proc.returncode != 0 or installed_version != DWS_VERSION:
        try:
            target_exe.unlink()
        except OSError:
            pass
        raise ValueError("DWS 安装验证失败，已移除无效文件")

    if find_dws(data_dir) is None:
        try:
            target_exe.unlink()
        except OSError:
            pass
        raise ValueError("DWS 安装完成但仍无法检测到 dws.exe")

    return {
        "installed": True,
        "alreadyInstalled": False,
        "version": DWS_VERSION,
        "path": str(target_exe),
    }


def login_dws(data_dir: Path, timeout: float = 180.0) -> Dict[str, Any]:
    runtime = find_dws(data_dir)
    if runtime is None:
        raise ValueError("未找到 DWS，请先执行 dws install 安装 DingTalk Workspace CLI v1.0.57+")
    try:
        proc = run_dws(runtime, ["auth", "login", "-f", "json"], timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        raise ValueError("等待钉钉扫码授权超时，请重新触发授权并在浏览器中尽快完成扫码") from exc
    except OSError as exc:
        raise ValueError(f"启动扫码授权失败：{exc}") from exc

    if proc.returncode != 0:
        raw = output_error(proc)
        kind, _ = classify_cli_error(raw)
        if kind == "blocked":
            raise ValueError(
                f"扫码授权受限：{raw}（请联系企业钉钉管理员在后台开启“DWS CLI 管理”后重试）"
            )
        raise ValueError(f"扫码授权失败：{raw}")

    auth = dws_auth_info(runtime)
    access = probe_cli_access(data_dir)
    return {
        "auth": auth.to_dict(),
        "cliAccess": access,
    }


def _extract_group_items(value: Any) -> Tuple[List[Dict[str, str]], Optional[bool], Optional[str]]:
    if not isinstance(value, dict) or not isinstance(value.get("result"), dict):
        raise ValueError("群搜索返回格式错误")
    result = value["result"]
    raw_groups = result.get("groups") or []
    groups: List[Dict[str, str]] = []
    for item in raw_groups:
        if not isinstance(item, dict):
            continue
        cid = str(item.get("openConversationId") or item.get("open_conversation_id") or "").strip()
        title = str(item.get("title") or "").strip()
        if cid:
            groups.append({"title": title, "openConversationId": cid})
    has_more = result.get("hasMore")
    if has_more is None:
        has_more = result.get("has_more")
    next_cursor = result.get("nextCursor")
    if next_cursor is None:
        next_cursor = result.get("next_cursor")
    return groups, has_more if isinstance(has_more, bool) else None, str(next_cursor).strip() if next_cursor else None


def _extract_person_items(raw_list: Iterable[Any]) -> List[Dict[str, str]]:
    people: List[Dict[str, str]] = []
    for item in raw_list or []:
        if not isinstance(item, dict):
            continue
        people.append(
            {
                "name": str(item.get("name") or "").strip(),
                "nick": str(item.get("nick") or "").strip(),
                "flowerName": str(item.get("flowerName") or item.get("flower_name") or "").strip(),
                "userId": str(item.get("userId") or item.get("user_id") or "").strip(),
                "openDingTalkId": str(
                    item.get("openDingTalkId")
                    or item.get("openDingtalkId")
                    or item.get("open_dingtalk_id")
                    or ""
                ).strip(),
            }
        )
    return people


def choose_group_id(groups: Sequence[Dict[str, str]], query: str) -> str:
    q = query.strip().lower()
    exact = [g for g in groups if g.get("title", "").strip().lower() == q]
    matches = exact if exact else list(groups)
    if len(matches) == 1:
        return matches[0]["openConversationId"]
    if not matches:
        raise ValueError(f"未找到群“{query}”；请确认群名或改用 id:<openConversationId>")
    raise ValueError(f"群名“{query}”匹配到 {len(matches)} 个群；请改用 id:<openConversationId>")


def resolve_group_name(runtime: DwsRuntime, query: str) -> str:
    cursor = "0"
    seen_cursors = {cursor}
    seen_groups = set()
    groups: List[Dict[str, str]] = []

    for _ in range(40):
        value = run_dws_json(
            runtime,
            [
                "chat",
                "search",
                "--query",
                query,
                "--limit",
                "20",
                "--cursor",
                cursor,
                "--format",
                "json",
            ],
            "解析群名",
        )
        page_groups, has_more, next_cursor = _extract_group_items(value)
        for group in page_groups:
            cid = group["openConversationId"]
            if cid not in seen_groups:
                seen_groups.add(cid)
                groups.append(group)
        if has_more is False:
            return choose_group_id(groups, query)
        if has_more is None:
            raise ValueError("解析群名无法确认搜索结果是否完整")
        if not next_cursor:
            raise ValueError("解析群名缺少下一页游标")
        if next_cursor in seen_cursors:
            raise ValueError("解析群名分页游标重复")
        seen_cursors.add(next_cursor)
        cursor = next_cursor

    raise ValueError("解析群名结果过多，请改用 id:<openConversationId>")


def choose_person_target(people: Sequence[Dict[str, str]], query: str) -> Tuple[str, str]:
    seen = set()
    candidates: List[Dict[str, str]] = []
    for person in people:
        uid = person.get("userId", "").strip()
        oid = person.get("openDingTalkId", "").strip()
        if not uid and not oid:
            continue
        key = uid or oid
        if key not in seen:
            seen.add(key)
            candidates.append(person)

    q = query.strip().lower()
    exact = [
        p
        for p in candidates
        if any(
            field and field.strip().lower() == q
            for field in (p.get("name", ""), p.get("nick", ""), p.get("flowerName", ""))
        )
    ]
    matches = exact if exact else candidates
    if len(matches) == 1:
        person = matches[0]
        if person.get("userId"):
            return "--user", person["userId"]
        return "--open-dingtalk-id", person["openDingTalkId"]
    if not matches:
        raise ValueError(f"未找到人员“{query}”；请确认姓名/昵称或改用稳定 ID")
    raise ValueError(
        f"人员“{query}”匹配到 {len(matches)} 人；请改用 user:<userId> 或 open:<openDingTalkId>"
    )


def choose_group_person_targets(people: Sequence[Dict[str, str]], query: str) -> List[str]:
    q = query.strip().lower()
    seen = set()
    matches: List[str] = []
    for person in people:
        if any(
            field and field.strip().lower() == q
            for field in (person.get("name", ""), person.get("nick", ""), person.get("flowerName", ""))
        ):
            oid = person.get("openDingTalkId", "").strip()
            if oid and oid not in seen:
                seen.add(oid)
                matches.append(oid)
    if not matches:
        raise ValueError(f"未在监控群成员中找到人员“{query}”")
    return matches


def resolve_person_query(runtime: DwsRuntime, query: str) -> Tuple[str, str]:
    value = run_dws_json(
        runtime,
        ["contact", "user", "search", "--query", query, "--format", "json"],
        "解析人员",
    )
    if not isinstance(value, dict):
        raise ValueError("解析人员返回格式错误")
    raw_list = value.get("result") or []
    has_more = value.get("hasMore")
    if has_more is None:
        has_more = value.get("has_more")
    if has_more is True or (len(raw_list) >= 20 and has_more is not False):
        raise ValueError("人员搜索结果不完整，请改用 user:<userId> 或 open:<openDingTalkId>")
    return choose_person_target(_extract_person_items(raw_list), query)


def load_group_people(runtime: DwsRuntime, group_ids: Sequence[str]) -> List[Dict[str, str]]:
    people: List[Dict[str, str]] = []
    for group_id in group_ids:
        value = run_dws_json(
            runtime,
            [
                "chat",
                "+chat-members-list",
                "--conversation-id",
                group_id,
                "--member-types",
                "user",
                "--page-limit",
                "50",
                "--format",
                "json",
            ],
            "解析群成员",
        )
        if not isinstance(value, dict):
            raise ValueError("解析群成员返回格式错误")
        complete = bool(value.get("complete", False))
        failed_count = int(value.get("failedCount", value.get("failed_count", 0)) or 0)
        if not complete or failed_count > 0:
            raise ValueError(f"群 {group_id} 的成员列表不完整，无法可靠解析指定人员")
        people.extend(_extract_person_items(value.get("users") or []))
    return people


def rank_group_candidates(groups: Sequence[Dict[str, str]], query: str) -> List[Dict[str, str]]:
    q = query.strip().lower()
    seen = set()
    items: List[Dict[str, str]] = []
    for item in groups:
        cid = item.get("openConversationId", "").strip()
        title = item.get("title", "").strip()
        if cid and cid not in seen:
            seen.add(cid)
            items.append({"title": title, "openConversationId": cid})

    def _sort_key(item: Dict[str, str]) -> Tuple[int, str]:
        low = item["title"].lower()
        if low == q:
            rank = 0
        elif low.startswith(q):
            rank = 1
        else:
            rank = 2
        return rank, low

    items.sort(key=_sort_key)
    return items[:20]


def rank_person_candidates(
    people: Sequence[Dict[str, str]],
    query: str,
    source: str,
) -> List[Dict[str, str]]:
    q = query.strip().lower()
    seen = set()
    items: List[Dict[str, str]] = []
    for person in people:
        oid = person.get("openDingTalkId", "").strip()
        uid = person.get("userId", "").strip()
        if not oid and not uid:
            continue
        fields = (
            person.get("name", ""),
            person.get("nick", ""),
            person.get("flowerName", ""),
            uid,
            oid,
        )
        if q and not any(q in f.lower() for f in fields):
            continue
        dedup_key = f"open:{oid}" if oid else f"user:{uid}"
        if dedup_key in seen:
            continue
        seen.add(dedup_key)
        items.append(
            {
                "name": person.get("name", "").strip(),
                "nick": person.get("nick", "").strip(),
                "flowerName": person.get("flowerName", "").strip(),
                "userId": uid,
                "openDingTalkId": oid,
                "source": source,
                "ruleValue": f"open:{oid}" if oid else f"user:{uid}",
            }
        )

    def _sort_key(item: Dict[str, str]) -> Tuple[int, str]:
        name_fields = [item["name"].lower(), item["nick"].lower(), item["flowerName"].lower()]
        if not q:
            rank = 1
        elif any(f and f == q for f in name_fields):
            rank = 0
        elif any(f.startswith(q) for f in name_fields):
            rank = 1
        else:
            rank = 2
        label = item["name"].lower() if item["name"] else item["nick"].lower()
        return rank, label

    items.sort(key=_sort_key)
    return items[:30]


def search_groups(data_dir: Path, query: str) -> List[Dict[str, str]]:
    q = (query or "").strip()
    if not q:
        raise ValueError("请输入群名关键词")
    runtime = find_dws(data_dir)
    if runtime is None:
        raise ValueError("未找到 DWS，请先执行安装 DingTalk Workspace CLI v1.0.57+")
    if not dws_authenticated(runtime):
        raise ValueError("DWS 尚未授权，请先完成钉钉扫码授权")
    value = run_dws_json(
        runtime,
        [
            "chat",
            "search",
            "--query",
            q,
            "--limit",
            "20",
            "--cursor",
            "0",
            "--format",
            "json",
        ],
        "搜索钉钉群",
    )
    groups, _, _ = _extract_group_items(value)
    ranked = rank_group_candidates(groups, q)
    for item in ranked:
        item["ruleValue"] = f"id:{item['openConversationId']}"
    return ranked


def search_people(
    data_dir: Path,
    query: str = "",
    group_ids: Optional[Sequence[str]] = None,
) -> List[Dict[str, str]]:
    q = (query or "").strip()
    groups = [g.strip() for g in (group_ids or []) if g and g.strip()]
    runtime = find_dws(data_dir)
    if runtime is None:
        raise ValueError("未找到 DWS，请先执行安装 DingTalk Workspace CLI v1.0.57+")
    if not dws_authenticated(runtime):
        raise ValueError("DWS 尚未授权，请先完成钉钉扫码授权")

    if groups:
        resolved_ids: List[str] = []
        seen_ids = set()
        for group in groups:
            flag, target = parse_group(group)
            cid = resolve_group_name(runtime, target) if flag == "--chat-query" else target
            if cid not in seen_ids:
                seen_ids.add(cid)
                resolved_ids.append(cid)

        members: List[Dict[str, str]] = []
        last_err: Optional[str] = None
        for cid in resolved_ids:
            try:
                value = run_dws_json(
                    runtime,
                    [
                        "chat",
                        "+chat-members-list",
                        "--conversation-id",
                        cid,
                        "--member-types",
                        "user",
                        "--page-limit",
                        "50",
                        "--format",
                        "json",
                    ],
                    "查询群成员",
                )
                if not isinstance(value, dict):
                    raise ValueError("解析群成员返回格式错误")
                members.extend(_extract_person_items(value.get("users") or []))
            except ValueError as exc:
                last_err = str(exc)
        if not members and last_err is not None:
            raise ValueError(last_err)
        return rank_person_candidates(members, q, "group")

    if not q:
        raise ValueError("未指定群时，请输入姓名、昵称或花名关键词")
    value = run_dws_json(
        runtime,
        ["contact", "user", "search", "--query", q, "--format", "json"],
        "搜索联系人",
    )
    if not isinstance(value, dict):
        raise ValueError("搜索联系人返回格式错误")
    return rank_person_candidates(_extract_person_items(value.get("result") or []), q, "contact")
