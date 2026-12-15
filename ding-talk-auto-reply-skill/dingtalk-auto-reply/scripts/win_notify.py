#!/usr/bin/env python3
"""Windows desktop toast notifications and login autostart registry helper.

Zero external dependencies (Python 3.8+ standard library + built-in Windows PowerShell / reg.exe).
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path
from typing import Dict

from dws_client import CREATE_NO_WINDOW, output_error, subprocess_kwargs

AUTOSTART_REG_KEY = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
AUTOSTART_VALUE_NAME = "DingTalk Auto Reply Skill"

# Uses PowerShell's registered AppUserModelID so Windows 10/11 displays native toast notifications
# without requiring an NSIS installer shortcut. Falls back to System.Windows.Forms NotifyIcon balloon.
TOAST_POWERSHELL_SCRIPT = r"""
$ErrorActionPreference = 'Stop'
$title = $env:DINGTALK_NOTIFY_TITLE
$body = $env:DINGTALK_NOTIFY_BODY
if ([string]::IsNullOrWhiteSpace($title)) { $title = '钉钉自动回复' }
if ($null -eq $body) { $body = '' }

try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null

    $escTitle = [System.Security.SecurityElement]::Escape($title)
    $escBody = [System.Security.SecurityElement]::Escape($body)
    $xmlText = "<toast><visual><binding template='ToastGeneric'><text>$escTitle</text><text>$escBody</text></binding></visual></toast>"

    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml($xmlText)
    $toast = New-Object Windows.UI.Notifications.ToastNotification $xml
    $appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
    [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
    exit 0
} catch {
    try {
        Add-Type -AssemblyName System.Windows.Forms
        Add-Type -AssemblyName System.Drawing
        $notify = New-Object System.Windows.Forms.NotifyIcon
        $notify.Icon = [System.Drawing.SystemIcons]::Information
        $notify.BalloonTipIcon = [System.Windows.Forms.ToolTipIcon]::Info
        $notify.BalloonTipTitle = $title.Substring(0, [Math]::Min(63, $title.Length))
        $notify.BalloonTipText = $body.Substring(0, [Math]::Min(255, $body.Length))
        $notify.Visible = $true
        $notify.ShowBalloonTip(5000)
        Start-Sleep -Milliseconds 1500
        $notify.Dispose()
        exit 0
    } catch {
        Write-Error $_.Exception.Message
        exit 1
    }
}
"""


def _powershell_exe() -> str:
    sys_root = os.environ.get("SystemRoot", "").strip()
    if sys_root:
        candidate = Path(sys_root) / "System32" / "WindowsPowerShell" / "v1.0" / "powershell.exe"
        if candidate.is_file():
            return str(candidate)
    return "powershell.exe"


def send_windows_notification(title: str, body: str) -> None:
    if sys.platform != "win32":
        raise ValueError("Windows 桌面通知仅支持在 Windows 系统上运行")
    env = os.environ.copy()
    env["DINGTALK_NOTIFY_TITLE"] = (title or "钉钉自动回复").strip()
    env["DINGTALK_NOTIFY_BODY"] = (body or "").strip()
    try:
        proc = subprocess.run(
            [
                _powershell_exe(),
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                TOAST_POWERSHELL_SCRIPT,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            timeout=15.0,
            **subprocess_kwargs(hide_window=True),
        )
    except subprocess.TimeoutExpired as exc:
        raise ValueError("发送 Windows 系统通知超时") from exc
    except OSError as exc:
        raise ValueError(f"发送 Windows 系统通知失败：{exc}") from exc

    if proc.returncode != 0:
        raise ValueError(f"Windows 系统通知失败：{output_error(proc)}")


def preferred_background_python() -> str:
    exe = Path(sys.executable)
    if sys.platform == "win32":
        pythonw = exe.with_name("pythonw.exe")
        if pythonw.is_file():
            return str(pythonw)
    return str(exe)


def query_windows_autostart() -> bool:
    if sys.platform != "win32":
        return False
    try:
        proc = subprocess.run(
            ["reg.exe", "query", AUTOSTART_REG_KEY, "/v", AUTOSTART_VALUE_NAME],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10.0,
            creationflags=CREATE_NO_WINDOW,
        )
        return proc.returncode == 0
    except OSError:
        return False


def apply_windows_autostart(enabled: bool, daemon_script: Path, data_dir: Path) -> Dict[str, object]:
    if sys.platform != "win32":
        if enabled:
            raise ValueError("开机自启目前仅支持 Windows")
        return {"enabled": False, "supported": False}

    if enabled:
        py_exe = preferred_background_python()
        command_value = f'"{py_exe}" "{daemon_script.resolve()}" --data-dir "{data_dir.resolve()}"'
        try:
            proc = subprocess.run(
                [
                    "reg.exe",
                    "add",
                    AUTOSTART_REG_KEY,
                    "/v",
                    AUTOSTART_VALUE_NAME,
                    "/t",
                    "REG_SZ",
                    "/d",
                    command_value,
                    "/f",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=10.0,
                creationflags=CREATE_NO_WINDOW,
            )
        except OSError as exc:
            raise ValueError(f"设置开机自启失败：{exc}") from exc
        if proc.returncode != 0:
            raise ValueError(f"设置开机自启失败：{output_error(proc)}")
        return {"enabled": True, "supported": True, "command": command_value}

    if not query_windows_autostart():
        return {"enabled": False, "supported": True}
    try:
        proc = subprocess.run(
            ["reg.exe", "delete", AUTOSTART_REG_KEY, "/v", AUTOSTART_VALUE_NAME, "/f"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=10.0,
            creationflags=CREATE_NO_WINDOW,
        )
    except OSError as exc:
        raise ValueError(f"关闭开机自启失败：{exc}") from exc
    if proc.returncode != 0:
        raise ValueError(f"关闭开机自启失败：{output_error(proc)}")
    return {"enabled": False, "supported": True}
