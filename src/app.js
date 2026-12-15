const { invoke } = window.__TAURI__.core;
const appWindow = window.__TAURI__.window.getCurrentWindow();

const $ = (selector) => document.querySelector(selector);
const form = $("#ruleForm");
const ruleList = $("#ruleList");
let rules = [];
let selectedRuleId = null;
let formDirty = false;
let ruleActionPending = null;
let polling = false;
let dwsAvailable = false;
let envState = {
  dwsAvailable: false,
  dwsPath: null,
  managedDwsDir: "",
  platform: "",
  appVersion: "",
  authenticated: false,
  accountName: null,
  corpName: null,
};
let cliAccessState = { status: "idle", message: "", detail: null };
let cliProbeBusy = false;
let lastDwsInstallError = "";
let updateState = {
  status: "idle",
  currentVersion: "",
  latestVersion: null,
  publishedAt: null,
  notes: null,
  downloadUrl: null,
  message: "",
};
let updateBannerDismissed = false;
let updateCheckBusy = false;
let toastTimer;
let toastHideTimer;
let latestLogLines = [];
let logFilter = "all";
let appSettings = {
  minimizeToTray: true,
  autostart: false,
  trayAvailable: false,
  autostartSupported: false,
};
let wechatState = { authenticated: false, bound: false, status: "", message: "" };
let wechatSessionId = "";
let wechatLoginTimer;
let wechatLoginBusy = false;
let wechatLoginGeneration = 0;
let allowWindowClose = false;
let replyTextSelectionReady = false;

function errorMessage(error) {
  if (typeof error === "string") return error;
  if (error && typeof error.message === "string") return error.message;
  return String(error);
}

function supportsPopover(node) {
  return Boolean(node && typeof node.showPopover === "function" && typeof node.hidePopover === "function");
}

function mountToastFallback(node) {
  const dialogs = [...document.querySelectorAll("dialog[open]")];
  const target = dialogs.length ? dialogs[dialogs.length - 1] : document.body;
  if (node.parentElement !== target) {
    target.append(node);
  }
}

function promoteToastLayer(node = $("#toast")) {
  if (!node) return;
  if (supportsPopover(node)) {
    try {
      if (node.matches(":popover-open")) {
        node.hidePopover();
      }
      node.showPopover();
      return;
    } catch (error) {
      console.warn("提升提示层失败", error);
    }
  }
  mountToastFallback(node);
}

function hideToastLayer(node = $("#toast")) {
  if (!node) return;
  if (supportsPopover(node)) {
    try {
      if (node.matches(":popover-open")) {
        node.hidePopover();
      }
    } catch (error) {
      console.warn("隐藏提示层失败", error);
    }
  }
}

function showModalDialog(dialog) {
  if (!dialog || dialog.open) return;
  dialog.showModal();
  const toastNode = $("#toast");
  if (toastNode?.classList.contains("show")) {
    promoteToastLayer(toastNode);
  }
}

function bindDialogBackdropClose(dialog, onClose) {
  dialog.addEventListener("click", (event) => {
    if (event.target !== dialog) return;
    const bounds = dialog.getBoundingClientRect();
    const outside = event.clientX < bounds.left || event.clientX > bounds.right
      || event.clientY < bounds.top || event.clientY > bounds.bottom;
    if (outside) onClose();
  });
}

function toast(message, error = false) {
  const node = $("#toast");
  const wasShown = node.classList.contains("show");
  clearTimeout(toastTimer);
  clearTimeout(toastHideTimer);
  promoteToastLayer(node);
  node.textContent = String(message);
  node.classList.toggle("error", Boolean(error));
  if (!wasShown) {
    void node.offsetWidth;
  }
  node.classList.add("show");
  toastTimer = setTimeout(() => {
    node.classList.remove("show");
    toastHideTimer = setTimeout(() => {
      if (!node.classList.contains("show")) {
        node.classList.remove("error");
        hideToastLayer(node);
      }
    }, 180);
  }, 3200);
}

function updateWechatStatus(result) {
  wechatState = { ...wechatState, ...result };
  if (Object.hasOwn(result || {}, "authenticated")) {
    wechatState.authenticated = Boolean(result.authenticated);
  }
  if (Object.hasOwn(result || {}, "bound")) {
    wechatState.bound = Boolean(result.bound);
  }

  const badge = $("#wechatEnvironment");
  const hint = $("#wechatEnvironmentHint");
  const button = $("#wechatAuth");
  badge.className = "env-badge";
  button.disabled = false;

  if (wechatState.bound) {
    badge.textContent = "微信通知 Beta · 已就绪";
    badge.classList.add("ok");
    hint.textContent = wechatState.message || "ClawBot 已授权并绑定";
    button.textContent = "退出微信";
  } else if (wechatState.authenticated) {
    badge.textContent = "微信通知 Beta · 待绑定";
    badge.classList.add("warning");
    hint.textContent = wechatState.message || "请在微信中给 ClawBot 发送“绑定通知”";
    button.textContent = "完成绑定";
  } else {
    badge.textContent = "微信通知 Beta · 未授权";
    badge.classList.add("warning");
    hint.textContent = wechatState.message || "扫码授权微信机器人后可接收通知";
    button.textContent = "扫码授权";
  }
  hint.title = hint.textContent;
  updateWechatBindWarning();
}

function updateWechatBindWarning() {
  const warning = $("#wechatBindWarning");
  if (!warning) return;
  warning.hidden = !($("#wechatNotify").checked && !wechatState.bound);
}

async function refreshWechatStatus() {
  const result = await invoke("wechat_status");
  updateWechatStatus(result);
  if ($("#wechatModal").open && result.authenticated) renderWechatLogin(result);
}

function drawWechatQr(qr) {
  const size = Number(qr?.size);
  const dark = qr?.dark;
  const nested = Array.isArray(dark?.[0]);
  if (!Number.isInteger(size) || size <= 0 || !Array.isArray(dark)
      || (nested ? dark.length < size : dark.length < size * size)) {
    $("#wechatQrFrame").hidden = true;
    return;
  }

  const quiet = 4;
  const scale = Math.max(3, Math.floor(264 / (size + quiet * 2)));
  const edge = (size + quiet * 2) * scale;
  const canvas = $("#wechatQr");
  const context = canvas.getContext("2d");
  canvas.width = edge;
  canvas.height = edge;
  context.fillStyle = "#fff";
  context.fillRect(0, 0, edge, edge);
  context.fillStyle = "#000";
  for (let y = 0; y < size; y += 1) {
    for (let x = 0; x < size; x += 1) {
      if (nested ? dark[y]?.[x] : dark[y * size + x]) {
        context.fillRect((x + quiet) * scale, (y + quiet) * scale, scale, scale);
      }
    }
  }
  $("#wechatQrFrame").hidden = false;
}

function needsWechatVerifyCode(result) {
  const status = String(result?.status || "").toLowerCase();
  const message = String(result?.message || "");
  return status.includes("verify") || status.includes("code") || message.includes("验证码");
}

function renderWechatLogin(result) {
  updateWechatStatus(result || {});
  if (result?.sessionId) wechatSessionId = result.sessionId;
  if (result?.qr) drawWechatQr(result.qr);
  if (wechatState.authenticated) $("#wechatQrFrame").hidden = true;

  if (wechatState.bound) {
    $("#wechatLoginMessage").textContent = "微信通知已就绪。";
  } else if (wechatState.authenticated) {
    $("#wechatLoginMessage").textContent = "已授权。请在微信中给 ClawBot 发送“绑定通知”。";
  } else {
    $("#wechatLoginMessage").textContent = result?.message || "请使用微信扫描二维码，并在手机上确认授权。";
  }
  $("#wechatSessionHint").textContent = wechatSessionId ? `授权会话：${wechatSessionId}` : "";
  $("#wechatVerifyForm").hidden = wechatState.authenticated || !needsWechatVerifyCode(result);
  $("#wechatLogout").hidden = !wechatState.authenticated;
}

function stopWechatLoginPolling() {
  clearInterval(wechatLoginTimer);
  wechatLoginTimer = null;
}

async function pollWechatLogin() {
  if (!$("#wechatModal").open || wechatLoginBusy) return;
  const generation = wechatLoginGeneration;
  wechatLoginBusy = true;
  try {
    const result = await invoke("wechat_poll_login");
    if (generation !== wechatLoginGeneration || !$("#wechatModal").open) return;
    renderWechatLogin(result);
    if (result.authenticated) stopWechatLoginPolling();
  } catch (error) {
    if (generation !== wechatLoginGeneration || !$("#wechatModal").open) return;
    $("#wechatLoginMessage").textContent = `检查微信授权失败：${errorMessage(error)}`;
    stopWechatLoginPolling();
  } finally {
    wechatLoginBusy = false;
  }
}

function startWechatLoginPolling() {
  stopWechatLoginPolling();
  wechatLoginTimer = window.setInterval(pollWechatLogin, 1500);
}

async function openWechatModal() {
  const dialog = $("#wechatModal");
  const generation = ++wechatLoginGeneration;
  showModalDialog(dialog);
  $("#closeWechatModal").focus();
  if (wechatState.authenticated) {
    renderWechatLogin(wechatState);
    return;
  }

  $("#wechatQrFrame").hidden = true;
  $("#wechatLoginMessage").textContent = "正在准备微信授权…";
  $("#wechatSessionHint").textContent = "";
  $("#wechatVerifyForm").hidden = true;
  $("#wechatLogout").hidden = true;
  try {
    const result = await invoke("wechat_start_login");
    if (generation !== wechatLoginGeneration || !dialog.open) return;
    renderWechatLogin(result);
    startWechatLoginPolling();
  } catch (error) {
    if (generation !== wechatLoginGeneration || !dialog.open) return;
    $("#wechatLoginMessage").textContent = `启动微信授权失败：${errorMessage(error)}`;
  }
}

function closeWechatModal() {
  const dialog = $("#wechatModal");
  if (dialog.open) dialog.close();
}

function openReplySettings() {
  const dialog = $("#replySettingsDialog");
  showModalDialog(dialog);
  $("#replyDelaySeconds").focus();
}

function closeReplySettings() {
  const dialog = $("#replySettingsDialog");
  if (dialog.open) dialog.close();
}

async function refreshAppSettings() {
  try {
    const result = await invoke("get_app_settings");
    appSettings = { ...appSettings, ...result };
    $("#settingMinimizeToTray").checked = Boolean(appSettings.minimizeToTray);
    $("#settingMinimizeToTray").disabled = !appSettings.trayAvailable;
    $("#settingAutostart").checked = Boolean(appSettings.autostart);
    $("#settingAutostart").disabled = !appSettings.autostartSupported;
    $("#autostartHint").textContent = appSettings.autostartSupported
      ? "开机后自动启动本工具，搭配“按时自动开启”实现无人值守"
      : "开机自启目前仅支持 Windows 系统";
  } catch (error) {
    console.warn("读取应用设置失败", error);
  }
}

function renderUpdateUi() {
  const version = updateState.currentVersion || envState.appVersion;
  if (version) {
    $("#appVersionBadge").textContent = `v${version}`;
  }
  const hasUpdate = updateState.status === "update_available" && Boolean(updateState.latestVersion);
  $("#updateDot").hidden = !hasUpdate;
  $("#settingsDownloadUpdateBtn").hidden = !hasUpdate;

  const statusText = $("#updateStatusText");
  if (updateCheckBusy) {
    statusText.textContent = "正在检查更新…";
  } else if (hasUpdate) {
    statusText.textContent = `发现新版本 v${updateState.latestVersion}（当前 v${version || ""}），建议下载覆盖安装。`;
  } else if (updateState.message) {
    statusText.textContent = updateState.message;
  } else {
    statusText.textContent = "点击下方按钮检查是否有新版本可用。";
  }

  const banner = $("#updateNoticeBanner");
  if (hasUpdate && !updateBannerDismissed) {
    banner.hidden = false;
    $("#updateNoticeTitle").textContent = `发现新版本 v${updateState.latestVersion}`;
    $("#updateNoticeSummary").textContent = `当前版本 v${version || ""} · 下载新版安装包覆盖安装即可，不会丢失规则和登录状态。`;
    $("#bannerDownloadUpdateBtn").hidden = !updateState.downloadUrl;
  } else {
    banner.hidden = true;
  }

  const checkBtn = $("#checkUpdateBtn");
  checkBtn.disabled = updateCheckBusy;
  checkBtn.textContent = updateCheckBusy ? "正在检查…" : "检查更新";
}

function openUpdateModal() {
  const version = updateState.currentVersion || envState.appVersion || "当前版本";
  const latest = updateState.latestVersion || "";
  $("#updateVersionCompare").textContent = latest ? `v${version} → v${latest}` : `v${version}`;
  $("#updatePublishedAt").textContent = updateState.publishedAt ? `发布日期：${updateState.publishedAt}` : "";
  $("#updateNotesBox").textContent = updateState.notes || "暂无更新说明。";
  $("#downloadUpdateBtn").hidden = !updateState.downloadUrl;
  $("#copyUpdateUrlBtn").hidden = !updateState.downloadUrl;
  const dialog = $("#updateModal");
  showModalDialog(dialog);
  $("#closeUpdateModal").focus();
}

function closeUpdateModal() {
  const dialog = $("#updateModal");
  if (dialog.open) dialog.close();
}

async function openUpdateDownload() {
  if (!updateState.downloadUrl) {
    toast("更新清单未提供下载地址", true);
    return;
  }
  try {
    await invoke("open_download_url", { url: updateState.downloadUrl });
    toast("已在系统浏览器打开下载链接");
  } catch (error) {
    toast(errorMessage(error), true);
  }
}

async function checkForUpdates({ silent = false } = {}) {
  if (updateCheckBusy) return updateState;
  updateCheckBusy = true;
  renderUpdateUi();
  try {
    const result = await invoke("check_for_updates");
    updateState = {
      status: result?.status || "error",
      currentVersion: result?.currentVersion || envState.appVersion || "",
      latestVersion: result?.latestVersion || null,
      publishedAt: result?.publishedAt || null,
      notes: result?.notes || null,
      downloadUrl: result?.downloadUrl || null,
      message: result?.message || "",
    };
    if (updateState.status === "update_available") {
      updateBannerDismissed = false;
      if (!silent) {
        openUpdateModal();
      }
    } else if (!silent) {
      toast(updateState.message || "检查更新完成", updateState.status === "error");
    }
    return updateState;
  } catch (error) {
    updateState = {
      ...updateState,
      status: "error",
      message: `检查更新失败：${errorMessage(error)}`,
    };
    if (!silent) toast(updateState.message, true);
    return updateState;
  } finally {
    updateCheckBusy = false;
    renderUpdateUi();
  }
}

function openAppSettings() {
  const dialog = $("#appSettingsDialog");
  refreshAppSettings();
  renderUpdateUi();
  showModalDialog(dialog);
  $("#closeAppSettings").focus();
}

function closeAppSettings() {
  const dialog = $("#appSettingsDialog");
  if (dialog.open) dialog.close();
}

function confirmQuitApp() {
  const runningCount = rules.filter((rule) => rule.running).length;
  if (formDirty && runningCount > 0) {
    return window.confirm(`当前有未保存修改，且有 ${runningCount} 条规则正在运行。退出应用将停止所有自动回复，确定退出吗？`);
  }
  if (runningCount > 0) {
    return window.confirm(`当前有 ${runningCount} 条规则正在运行。退出应用将停止所有自动回复，确定退出吗？`);
  }
  if (formDirty) {
    return window.confirm("当前修改尚未保存，确定退出应用吗？");
  }
  return true;
}

function clearSearchPickers() {
  $("#groupSearchInput").value = "";
  $("#groupSearchResults").hidden = true;
  $("#groupSearchResults").replaceChildren();
  $("#personSearchInput").value = "";
  $("#personSearchResults").hidden = true;
  $("#personSearchResults").replaceChildren();
}

function appendUniqueTargetLine(textarea, entry) {
  const existing = splitLines(textarea.value);
  if (existing.includes(entry)) return false;
  existing.push(entry);
  textarea.value = existing.join("\n");
  markFormDirty();
  updateRuleSummary();
  return true;
}

async function runGroupSearch() {
  const input = $("#groupSearchInput");
  const button = $("#groupSearchBtn");
  const container = $("#groupSearchResults");
  const query = input.value.trim();
  if (!query) {
    toast("请先输入群名关键词", true);
    input.focus();
    return;
  }
  button.disabled = true;
  button.textContent = "搜索中…";
  try {
    const items = await invoke("search_groups", { query });
    container.replaceChildren();
    if (!items.length) {
      appendText(container, "p", "picker-empty", `未找到包含“${query}”的钉钉群`);
    } else {
      for (const item of items) {
        const row = document.createElement("button");
        row.type = "button";
        row.className = "picker-item";
        const main = document.createElement("span");
        main.className = "picker-item-main";
        appendText(main, "strong", "", item.title || "(未命名群)");
        appendText(main, "small", "", item.openConversationId);
        row.append(main);
        appendText(row, "span", "picker-item-tag", "添加");
        row.addEventListener("click", () => {
          const added = appendUniqueTargetLine($("#groupIds"), `id:${item.openConversationId}`);
          toast(added ? `已添加群：${item.title || item.openConversationId}` : "该群已在监听列表中");
          container.hidden = true;
        });
        container.append(row);
      }
    }
    container.hidden = false;
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    button.disabled = false;
    button.textContent = "搜索群";
  }
}

async function runPersonSearch() {
  const input = $("#personSearchInput");
  const button = $("#personSearchBtn");
  const container = $("#personSearchResults");
  const query = input.value.trim();
  const groupIds = splitLines($("#groupIds").value);
  if (!query && !groupIds.length) {
    toast("未指定群时，请先输入姓名或昵称关键词", true);
    input.focus();
    return;
  }
  button.disabled = true;
  button.textContent = "搜索中…";
  try {
    const items = await invoke("search_people", { query, groupIds });
    container.replaceChildren();
    if (!items.length) {
      appendText(
        container,
        "p",
        "picker-empty",
        groupIds.length ? "指定群内未找到匹配成员" : `通讯录未找到“${query}”`,
      );
    } else {
      for (const item of items) {
        const row = document.createElement("button");
        row.type = "button";
        row.className = "picker-item";
        const main = document.createElement("span");
        main.className = "picker-item-main";
        const names = [item.name, item.nick, item.flowerName]
          .filter((value, idx, arr) => value && arr.indexOf(value) === idx)
          .join(" / ");
        const entry = item.openDingTalkId
          ? `open:${item.openDingTalkId}`
          : `user:${item.userId}`;
        appendText(main, "strong", "", names || entry);
        appendText(main, "small", "", entry);
        row.append(main);
        appendText(row, "span", "picker-item-tag", item.source === "group" ? "群成员" : "通讯录");
        row.addEventListener("click", () => {
          const added = appendUniqueTargetLine($("#people"), entry);
          toast(added ? `已添加人员：${names || entry}` : "该人员已在监听列表中");
          container.hidden = true;
        });
        container.append(row);
      }
    }
    container.hidden = false;
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    button.disabled = false;
    button.textContent = "搜索人员";
  }
}

async function logoutWechat() {
  if (!window.confirm("确定退出微信机器人授权吗？")) return;
  try {
    await invoke("wechat_logout");
    wechatSessionId = "";
    wechatState = { authenticated: false, bound: false, status: "", message: "" };
    closeWechatModal();
    await refreshWechatStatus();
    toast("已退出微信授权");
  } catch (error) {
    toast(errorMessage(error), true);
  }
}

function splitLines(value) {
  return value.split(/\r?\n/).map((item) => item.trim()).filter(Boolean);
}

function parseScheduleRange(value) {
  const range = value.trim();
  if (!range) return { scheduleStart: "", scheduleEnd: "" };

  const match = range.match(/^(\d{1,2}):([0-5]\d)\s*-\s*(\d{1,2}):([0-5]\d)$/);
  if (!match) return null;

  const startHour = Number(match[1]);
  const endHour = Number(match[3]);
  if (startHour > 23 || endHour > 23) return null;

  const normalize = (hour, minute) => `${String(hour).padStart(2, "0")}:${minute}`;
  return {
    scheduleStart: normalize(startHour, match[2]),
    scheduleEnd: normalize(endHour, match[4]),
  };
}

function selectedRule() {
  return rules.find((rule) => rule.id === selectedRuleId);
}

function setScheduleDays(days) {
  const active = Array.isArray(days) && days.length > 0 && days.length < 7
    ? new Set(days.map(Number))
    : new Set([1, 2, 3, 4, 5, 6, 7]);
  for (const chip of $("#scheduleDaysPicker").querySelectorAll("button[data-day]")) {
    chip.setAttribute("aria-pressed", String(active.has(Number(chip.dataset.day))));
  }
}

function getScheduleDays() {
  const selected = [];
  for (const chip of $("#scheduleDaysPicker").querySelectorAll("button[data-day]")) {
    if (chip.getAttribute("aria-pressed") === "true") {
      selected.push(Number(chip.dataset.day));
    }
  }
  return selected.length === 0 || selected.length === 7 ? [] : selected;
}

function formatScheduleDaysLabel(days) {
  if (!days.length || days.length === 7) return "";
  const sorted = [...days].sort((a, b) => a - b);
  if (sorted.join(",") === "1,2,3,4,5") return "工作日";
  if (sorted.join(",") === "6,7") return "周末";
  const names = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
  return sorted.map((day) => names[day - 1]).filter(Boolean).join("、");
}

function updateTriggerModeHint() {
  const mode = $("#triggerMode").value;
  const hint = $("#triggerModeHint");
  if (mode === "all") {
    hint.textContent = "消息必须同时包含上方全部触发词才会命中（不区分大小写）。";
  } else if (mode === "regex") {
    hint.textContent = "每行一条正则表达式（不区分大小写），例如 订单\\s*#\\d+，保存时自动校验语法。";
  } else {
    hint.textContent = "消息包含任意一个触发词即可命中（不区分大小写）。";
  }
}

function cooldownScopeLabel(scope) {
  if (scope === "conversation") return "按会话";
  if (scope === "sender") return "按发送人";
  return "全局";
}

function isReplyDividerLine(line) {
  let weight = 0;
  let hasEmDash = false;
  for (const ch of line) {
    if (/\s/.test(ch) || ch === "\u200B" || ch === "\u200C" || ch === "\u200D" || ch === "\uFEFF") {
      continue;
    }
    if (ch === "-" || ch === "\uFF0D" || ch === "\u2010" || ch === "\u2011" || ch === "\u2012" || ch === "\u2013") {
      weight += 1;
    } else if (ch === "\u2014" || ch === "\u2015" || ch === "\u2500") {
      weight += 2;
      hasEmDash = true;
    } else {
      return false;
    }
  }
  return weight >= 3 || hasEmDash;
}

function splitInlineReplyLine(line) {
  const urlRe = /https?:\/\/[^\s\x00-\x1f\u0080-\uFFFF]+/g;
  const urls = [];
  for (const m of line.matchAll(urlRe)) {
    urls.push([m.index, m.index + m[0].length]);
  }
  const sepRe = /(?:[-\uFF0D]{3,}|(?:\u2014[-\uFF0D]|[-\uFF0D]\u2014)[-\uFF0D\u2014]*)/g;
  const parts = [];
  let last = 0;
  let found = false;
  for (const m of line.matchAll(sepRe)) {
    const start = m.index;
    const end = start + m[0].length;
    if (urls.some(([s, e]) => start >= s && end <= e)) continue;
    parts.push(line.slice(last, start));
    last = end;
    found = true;
  }
  if (!found) return null;
  parts.push(line.slice(last));
  return parts;
}

function splitReplyVariants(template) {
  const normalized = String(template || "").replace(/\r\n?/g, "\n");
  const variants = [];
  let current = [];
  const flush = () => {
    const candidate = current.join("\n").trim();
    if (candidate) variants.push(candidate);
    current = [];
  };
  for (const line of normalized.split("\n")) {
    if (isReplyDividerLine(line)) {
      flush();
    } else {
      const parts = splitInlineReplyLine(line);
      if (parts) {
        const lastIdx = parts.length - 1;
        for (let idx = 0; idx < parts.length; idx += 1) {
          const piece = parts[idx].trim();
          if (idx < lastIdx) {
            if (piece) current.push(piece);
            flush();
          } else if (piece) {
            current.push(piece);
          }
        }
      } else {
        current.push(line);
      }
    }
  }
  flush();
  return variants;
}

function updateReplyVariantsHint() {
  const hint = $("#replyVariantsHint");
  const raw = $("#replyText").value;
  const variants = splitReplyVariants(raw);
  hint.className = "";
  if (raw.trim() && variants.length === 0) {
    hint.textContent = "当前仅包含分隔符，请补充至少一条有效话术";
    hint.className = "hint-warn";
  } else if (variants.length >= 2) {
    hint.textContent = `已分隔为 ${variants.length} 条随机轮换话术`;
    hint.className = "hint-accent";
  } else {
    const code = document.createElement("code");
    code.textContent = "---";
    hint.replaceChildren("用单独一行 ", code, " 分隔多条话术可随机轮换");
  }
}

function updateRuleSummary() {
  const targetCount = splitLines($("#groupIds").value).length + splitLines($("#people").value).length;
  const triggerCount = splitLines($("#triggers").value).length;
  const schedule = $("#scheduleRange").value.trim();
  const daysLabel = formatScheduleDaysLabel(getScheduleDays());
  const delay = Number($("#replyDelaySeconds").value || 0);
  const cooldown = Number($("#replyCooldownMinutes").value || 0);
  const scope = $("#cooldownScope").value || "rule";
  const onlyAtMe = $("#onlyAtMe").checked;

  $("#formTitle").textContent = $("#name").value.trim() || (selectedRuleId ? "未命名规则" : "新增规则");
  $("#summaryTargets").textContent = targetCount ? String(targetCount) : "不限";
  const triggerBase = triggerCount ? String(triggerCount) : "全部";
  $("#summaryTriggers").textContent = onlyAtMe ? `${triggerBase} · @我` : triggerBase;
  const timeText = schedule ? schedule.replace(/\s*-\s*/, "–") : "全天";
  $("#summarySchedule").textContent = daysLabel ? `${daysLabel} ${timeText}` : timeText;
  $("#replySettingsSummary").textContent = `${delay ? `延迟 ${delay} 秒` : "立即回复"} · ${cooldown ? `冷却 ${cooldown} 分钟（${cooldownScopeLabel(scope)}）` : "不冷却"}`;
  updateReplyVariantsHint();
}

function setWorkspaceView(view) {
  const showActivity = view === "activity";
  $("#configPane").hidden = showActivity;
  $("#activityPane").hidden = !showActivity;
  $("#configTab").setAttribute("aria-selected", String(!showActivity));
  $("#activityTab").setAttribute("aria-selected", String(showActivity));
  $("#configTab").tabIndex = showActivity ? -1 : 0;
  $("#activityTab").tabIndex = showActivity ? 0 : -1;
  if (showActivity) {
    const logNode = $("#logs");
    logNode.scrollTop = logNode.scrollHeight;
    refreshLogs();
  }
}

function markFormDirty() {
  formDirty = true;
  setStatus(selectedRule());
}

function confirmDiscardChanges() {
  return !formDirty || window.confirm("当前修改尚未保存，确定放弃吗？");
}

function setStatus(rule) {
  const status = $("#formStatus");
  const startStop = $("#startStop");
  const submitButton = form.querySelector('button[type="submit"]');
  const runningBanner = $("#runningEditBanner");
  if (!rule) {
    status.textContent = formDirty ? "有未保存修改" : "未保存";
    status.className = formDirty ? "status-pill unsaved" : "status-pill neutral";
    startStop.textContent = "启动规则";
    startStop.disabled = true;
    startStop.toggleAttribute("aria-busy", false);
    $("#deleteRule").hidden = true;
    $("#ruleFooterActions").hidden = true;
    runningBanner.hidden = true;
    if (submitButton && !form.hasAttribute("aria-busy")) submitButton.textContent = "保存更改";
    return;
  }
  status.textContent = formDirty ? "有未保存修改" : rule.running ? "运行中" : "已停止";
  status.className = formDirty ? "status-pill unsaved" : rule.running ? "status-pill running" : "status-pill neutral";
  const pendingThisRule = ruleActionPending?.id === rule.id;
  startStop.textContent = pendingThisRule
    ? ruleActionPending.starting ? "正在启动…" : "正在停止…"
    : rule.running ? "停止规则" : "启动规则";
  startStop.disabled = Boolean(ruleActionPending);
  startStop.toggleAttribute("aria-busy", pendingThisRule);
  $("#deleteRule").hidden = false;
  $("#ruleFooterActions").hidden = false;
  runningBanner.hidden = !rule.running;
  if (submitButton && !form.hasAttribute("aria-busy")) {
    submitButton.textContent = rule.running && formDirty ? "保存并重启" : "保存更改";
  }
}

function resetForm() {
  selectedRuleId = null;
  replyTextSelectionReady = false;
  form.reset();
  clearSearchPickers();
  $("#triggerMode").value = "any";
  $("#excludeKeywords").value = "";
  $("#onlyAtMe").checked = false;
  $("#cooldownScope").value = "rule";
  $("#windowsNotify").checked = true;
  $("#wechatNotify").checked = false;
  $("#aiTag").checked = true;
  $("#mentionSender").checked = false;
  $("#scheduleAutoStart").checked = false;
  $("#replyDelaySeconds").value = "10";
  $("#replyCooldownMinutes").value = "3";
  $("#scheduleRange").value = "8:00-22:00";
  setScheduleDays([]);
  $("#ruleId").value = "";
  $("#formTitle").textContent = "新增规则";
  formDirty = false;
  setStatus(null);
  updateTriggerModeHint();
  updateRuleSummary();
  updateWechatBindWarning();
  setWorkspaceView("config");
  renderRules();
  latestLogLines = [];
  $("#logs").textContent = "选择规则后查看日志。";
  $("#logHint").textContent = "选择规则后查看";
  $("#activityCount").textContent = "0";
}

function loadRule(rule) {
  selectedRuleId = rule.id;
  replyTextSelectionReady = false;
  clearSearchPickers();
  $("#ruleId").value = rule.id;
  $("#name").value = rule.name;
  $("#groupIds").value = (rule.groupIds || []).join("\n");
  $("#people").value = (rule.people || []).join("\n");
  $("#triggers").value = (rule.triggers || []).join("\n");
  $("#triggerMode").value = rule.triggerMode || "any";
  $("#excludeKeywords").value = (rule.excludeKeywords || []).join("\n");
  $("#onlyAtMe").checked = Boolean(rule.onlyAtMe);
  $("#replyText").value = rule.replyText || "";
  $("#replyDelaySeconds").value = rule.replyDelaySeconds ?? 0;
  $("#replyCooldownMinutes").value = rule.replyCooldownMinutes ?? 0;
  $("#cooldownScope").value = rule.cooldownScope || "rule";
  const scheduleStart = rule.scheduleStart ?? "";
  const scheduleEnd = rule.scheduleEnd ?? "";
  $("#scheduleRange").value = scheduleStart || scheduleEnd ? `${scheduleStart}-${scheduleEnd}` : "";
  setScheduleDays(rule.scheduleDays || []);
  $("#scheduleAutoStart").checked = Boolean(rule.scheduleAutoStart);
  $("#windowsNotify").checked = Boolean(rule.windowsNotify);
  $("#wechatNotify").checked = Boolean(rule.wechatNotify);
  $("#aiTag").checked = Boolean(rule.aiTag);
  $("#mentionSender").checked = Boolean(rule.mentionSender);
  $("#formTitle").textContent = rule.name;
  formDirty = false;
  setStatus(rule);
  updateTriggerModeHint();
  updateRuleSummary();
  updateWechatBindWarning();
  latestLogLines = [];
  $("#activityCount").textContent = "0";
  renderRules();
  refreshLogs();
}

function appendText(parent, tag, className, text) {
  const node = document.createElement(tag);
  node.className = className;
  node.textContent = text;
  parent.append(node);
  return node;
}

function renderRules() {
  $("#ruleCount").textContent = String(rules.length);
  ruleList.replaceChildren();
  if (!rules.length) {
    appendText(ruleList, "p", "empty", "还没有规则。点击上方按钮创建第一条自动回复规则。");
    return;
  }

  for (const rule of rules) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = `rule-card${rule.id === selectedRuleId ? " active" : ""}`;

    const cardHeader = document.createElement("span");
    cardHeader.className = "rule-card-header";
    appendText(cardHeader, "span", "rule-name", rule.name);
    const dot = appendText(cardHeader, "span", "rule-dot", "");
    dot.classList.toggle("running", Boolean(rule.running));
    button.append(cardHeader);

    const targetCount = (rule.groupIds || []).length + (rule.people || []).length;
    const triggerSummary = (rule.triggers || []).length
      ? `${rule.triggers.length} 个触发词`
      : "全部消息";
    appendText(button, "span", "rule-summary", `${targetCount ? `${targetCount} 个监听目标` : "不限监听目标"} · ${triggerSummary}`);
    button.addEventListener("click", () => {
      if (rule.id !== selectedRuleId && confirmDiscardChanges()) loadRule(rule);
    });
    ruleList.append(button);
  }
}

async function refreshRules({ reloadForm = false } = {}) {
  const currentId = selectedRuleId;
  rules = await invoke("list_rules");
  renderRules();

  if (!currentId) return;
  const latest = rules.find((rule) => rule.id === currentId);
  if (!latest) {
    resetForm();
    return;
  }

  setStatus(latest);
  if (reloadForm && !formDirty) loadRule(latest);
}

function classifyLogLine(line) {
  if (/失败|错误|异常|已断开|强制停止|无效|已失效|跳过|取消/.test(line)) return "err";
  if (line.includes("命中消息")) return "hit";
  if (/自动回复成功|发送成功|自动重连|已启动|已自动重启/.test(line)) return "ok";
  return "meta";
}

function filteredLogLines() {
  if (logFilter === "all") return latestLogLines;
  if (logFilter === "hit") {
    return latestLogLines.filter((line) => /命中消息|自动回复|通知/.test(line));
  }
  return latestLogLines.filter((line) => classifyLogLine(line) === "err");
}

function renderLogs() {
  const logNode = $("#logs");
  if (!selectedRuleId) {
    logNode.textContent = "选择规则后查看日志。";
    return;
  }
  const stayAtBottom = logNode.scrollHeight - logNode.scrollTop - logNode.clientHeight < 32;
  const visible = filteredLogLines();
  logNode.replaceChildren();
  if (!visible.length) {
    logNode.textContent = latestLogLines.length ? "当前筛选条件下没有日志。" : "暂无日志。";
  } else {
    const fragment = document.createDocumentFragment();
    for (const line of visible) {
      const span = document.createElement("span");
      span.className = `log-line ${classifyLogLine(line)}`;
      span.textContent = line;
      fragment.append(span);
    }
    logNode.append(fragment);
  }
  $("#logHint").textContent = logFilter === "all"
    ? `最近 ${latestLogLines.length} 条（最多 100 条）`
    : `筛选 ${visible.length} / ${latestLogLines.length} 条`;
  $("#activityCount").textContent = String(latestLogLines.length);
  if (stayAtBottom) logNode.scrollTop = logNode.scrollHeight;
}

async function refreshLogs() {
  if (!selectedRuleId) return;
  const ruleId = selectedRuleId;
  try {
    const lines = await invoke("get_logs", { ruleId });
    if (ruleId !== selectedRuleId) return;
    latestLogLines = Array.isArray(lines) ? lines : [];
    renderLogs();
  } catch (error) {
    if (ruleId !== selectedRuleId) return;
    $("#logs").textContent = `读取日志失败：${errorMessage(error)}`;
  }
}

async function copyText(text, successMessage) {
  try {
    await navigator.clipboard.writeText(text);
    toast(successMessage);
    return true;
  } catch (_) {
    toast("复制失败，请手动选中文本复制", true);
    return false;
  }
}

function setHelpGuideTab(tabName) {
  const active = ["quickstart", "cli-access", "manual-install"].includes(tabName)
    ? tabName
    : "quickstart";
  const mapping = [
    ["quickstart", "#guideTabQuickstart", "#guidePanelQuickstart"],
    ["cli-access", "#guideTabCli", "#guidePanelCli"],
    ["manual-install", "#guideTabInstall", "#guidePanelInstall"],
  ];
  for (const [key, tabSel, panelSel] of mapping) {
    const selected = key === active;
    const tab = $(tabSel);
    const panel = $(panelSel);
    tab.setAttribute("aria-selected", String(selected));
    tab.tabIndex = selected ? 0 : -1;
    panel.hidden = !selected;
  }
}

function openHelpGuide(tabName = "quickstart", { installError = null } = {}) {
  if (installError !== null) {
    lastDwsInstallError = String(installError || "");
  }
  renderHelpGuideState();
  setHelpGuideTab(tabName);
  const dialog = $("#helpGuideDialog");
  showModalDialog(dialog);
  $("#closeHelpGuide").focus();
}

function closeHelpGuide() {
  const dialog = $("#helpGuideDialog");
  if (dialog.open) dialog.close();
}

function looksLikeCliAccessError(message) {
  const lower = String(message || "").toLowerCase();
  return [
    "cli_org_not_authorized",
    "cli访问",
    "cli 访问",
    "cli管理",
    "cli 管理",
    "未开启cli",
    "未开通",
    "尚未开启",
    "无权限",
    "没有权限",
    "not authorized",
    "permission denied",
    "forbidden",
    "access_denied",
    "403",
  ].some((needle) => lower.includes(needle));
}

function renderSetupBanner() {
  const banner = $("#setupGuideBanner");
  const title = $("#setupGuideTitle");
  const text = $("#setupGuideText");
  const detail = $("#setupGuideDetail");
  const primaryBtn = $("#setupPrimaryAction");
  const secondaryBtn = $("#setupSecondaryAction");

  banner.className = "setup-banner";
  detail.hidden = true;
  detail.textContent = "";
  primaryBtn.hidden = false;
  primaryBtn.disabled = false;
  secondaryBtn.hidden = false;
  secondaryBtn.disabled = false;

  if (!envState.dwsAvailable) {
    banner.hidden = false;
    banner.classList.add("warning");
    title.textContent = "使用前准备（1/2）：尚未检测到钉钉命令行工具 DWS";
    text.textContent = "本工具依赖钉钉官方 DWS 监听个人消息。Windows 可点左下角“一键安装 DWS”；若因网络/代理或非 Windows 环境无法自动安装，请查看手动安装教程。";
    primaryBtn.textContent = "手动安装教程";
    primaryBtn.dataset.action = "manual-install";
    secondaryBtn.textContent = "重新检测";
    secondaryBtn.dataset.action = "recheck-env";
    return;
  }

  if (cliAccessState.status === "blocked") {
    banner.hidden = false;
    banner.classList.add("error");
    title.textContent = "企业尚未开通 DWS CLI 权限，当前无法监听或自动回复";
    text.textContent = cliAccessState.message || "请联系钉钉管理员开启“DWS CLI 管理”并等待约 5 分钟后重试。";
    if (cliAccessState.detail) {
      detail.textContent = cliAccessState.detail;
      detail.hidden = false;
    }
    primaryBtn.textContent = "查看管理员开通步骤";
    primaryBtn.dataset.action = "cli-guide";
    secondaryBtn.textContent = "重新检测权限";
    secondaryBtn.dataset.action = "recheck-cli";
    return;
  }

  if (!envState.authenticated) {
    banner.hidden = false;
    title.textContent = "使用前准备（2/2）：请先完成钉钉扫码授权（需企业开通 CLI 权限）";
    text.textContent = "请点击左下角“扫码授权”登录钉钉。注意：必须由企业管理员在钉钉后台开启“DWS CLI 管理”才能正常使用；如未开通可在扫码页点击“立即申请”。";
    primaryBtn.textContent = "查看管理员开通步骤";
    primaryBtn.dataset.action = "cli-guide";
    secondaryBtn.textContent = "重新检测";
    secondaryBtn.dataset.action = "recheck-env";
    return;
  }

  if (cliAccessState.status === "checking") {
    banner.hidden = false;
    title.textContent = "正在提前检测企业 DWS CLI 权限…";
    text.textContent = "正在验证当前授权企业是否已放开群聊与消息 CLI 访问权限。";
    primaryBtn.textContent = "查看权限说明";
    primaryBtn.dataset.action = "cli-guide";
    secondaryBtn.hidden = true;
    return;
  }

  if (cliAccessState.status === "error") {
    banner.hidden = false;
    banner.classList.add("warning");
    title.textContent = "企业 DWS CLI 权限预检未通过";
    text.textContent = cliAccessState.message || "请检查网络或代理设置后重新检测。";
    if (cliAccessState.detail) {
      detail.textContent = cliAccessState.detail;
      detail.hidden = false;
    }
    primaryBtn.textContent = "重新检测权限";
    primaryBtn.dataset.action = "recheck-cli";
    secondaryBtn.textContent = "查看排查指南";
    secondaryBtn.dataset.action = "cli-guide";
    return;
  }

  banner.hidden = true;
}

function renderHelpGuideState() {
  const cliBadge = $("#cliProbeBadge");
  const cliMsg = $("#cliProbeMessage");
  const cliDetail = $("#cliProbeDetail");
  const probeBtn = $("#runCliProbeBtn");

  cliBadge.className = "status-pill neutral";
  cliDetail.hidden = true;
  cliDetail.textContent = "";
  probeBtn.disabled = cliProbeBusy;
  probeBtn.textContent = cliProbeBusy ? "正在检测…" : "立即检测权限";

  if (!envState.dwsAvailable) {
    cliBadge.textContent = "未安装 DWS";
    cliBadge.className = "status-pill error";
    cliMsg.textContent = "请先安装 DWS，再完成扫码授权与权限检测。";
  } else if (cliAccessState.status === "blocked") {
    cliBadge.textContent = "未开通 / 受限";
    cliBadge.className = "status-pill error";
    cliMsg.textContent = cliAccessState.message;
    if (cliAccessState.detail) {
      cliDetail.textContent = cliAccessState.detail;
      cliDetail.hidden = false;
    }
  } else if (!envState.authenticated) {
    cliBadge.textContent = "待扫码授权";
    cliBadge.className = "status-pill unsaved";
    cliMsg.textContent = "请先点击左下角“扫码授权”登录钉钉，授权后将自动检测企业 CLI 权限。";
  } else if (cliAccessState.status === "checking") {
    cliBadge.textContent = "检测中…";
    cliMsg.textContent = "正在调用 DWS 接口验证当前企业的 CLI 权限…";
  } else if (cliAccessState.status === "ok") {
    cliBadge.textContent = "权限正常";
    cliBadge.className = "status-pill running";
    cliMsg.textContent = cliAccessState.message || "企业 DWS CLI 权限已开通，可以正常搜群、监听与自动回复。";
  } else if (cliAccessState.status === "error") {
    cliBadge.textContent = "检测异常";
    cliBadge.className = "status-pill unsaved";
    cliMsg.textContent = cliAccessState.message;
    if (cliAccessState.detail) {
      cliDetail.textContent = cliAccessState.detail;
      cliDetail.hidden = false;
    }
  } else {
    cliBadge.textContent = "待检测";
    cliMsg.textContent = "点击右侧按钮可立即验证当前企业的 CLI 访问权限。";
  }

  const errBox = $("#manualInstallErrorBox");
  const errText = $("#manualInstallErrorText");
  if (lastDwsInstallError && !envState.dwsAvailable) {
    errBox.hidden = false;
    errText.textContent = lastDwsInstallError;
  } else {
    errBox.hidden = true;
    errText.textContent = "";
  }

  const installBadge = $("#manualInstallBadge");
  const installStatus = $("#manualInstallStatusText");
  if (envState.dwsAvailable) {
    installBadge.textContent = "已检测到 DWS";
    installBadge.className = "status-pill running";
    installStatus.textContent = envState.dwsPath
      ? `当前路径：${envState.dwsPath}`
      : "DWS 已就绪，可关闭窗口继续扫码授权。";
  } else {
    installBadge.textContent = "未检测到";
    installBadge.className = "status-pill error";
    installStatus.textContent = envState.platform && envState.platform !== "windows"
      ? "当前为非 Windows 系统，请使用下方 macOS / Linux 脚本或 npm 命令手动安装后点击“重新检测 DWS”。"
      : "若一键安装失败，请任选下方一种方式手动安装完成后，点击“重新检测 DWS”。";
  }

  $("#managedDwsDirValue").textContent = envState.managedDwsDir || "未获取";
  $("#managedDwsDirValue").title = envState.managedDwsDir || "";
}

async function runCliAccessProbe({ showToast = false } = {}) {
  if (cliProbeBusy) return cliAccessState;
  cliProbeBusy = true;
  cliAccessState = {
    status: "checking",
    message: "正在检测企业 DWS CLI 权限…",
    detail: null,
  };
  renderSetupBanner();
  renderHelpGuideState();
  try {
    const report = await invoke("check_cli_access");
    cliAccessState = {
      status: report?.status || "error",
      message: report?.message || "",
      detail: report?.detail || null,
    };
    if (cliAccessState.status === "blocked") {
      const badge = $("#environment");
      const hint = $("#environmentHint");
      badge.className = "env-badge error";
      badge.textContent = "企业未开通 CLI 权限";
      hint.textContent = "需管理员开启“DWS CLI 管理”";
      hint.title = cliAccessState.detail || cliAccessState.message;
    } else if (cliAccessState.status === "ok" && envState.authenticated) {
      const badge = $("#environment");
      badge.className = "env-badge ok";
      badge.textContent = "DWS 已就绪";
    } else if (cliAccessState.status === "unauthenticated") {
      envState.authenticated = false;
      const badge = $("#environment");
      badge.className = "env-badge warning";
      badge.textContent = "DWS 授权已失效";
    }
    if (showToast) {
      toast(cliAccessState.message, cliAccessState.status !== "ok");
    }
    return cliAccessState;
  } catch (error) {
    cliAccessState = {
      status: "error",
      message: "检测企业 CLI 权限失败",
      detail: errorMessage(error),
    };
    if (showToast) toast(errorMessage(error), true);
    return cliAccessState;
  } finally {
    cliProbeBusy = false;
    renderSetupBanner();
    renderHelpGuideState();
  }
}

async function refreshEnvironment({ probeCli = true, preserveBlocked = false } = {}) {
  const env = await invoke("environment");
  envState = { ...envState, ...env };
  renderUpdateUi();
  const badge = $("#environment");
  const hint = $("#environmentHint");
  const button = $("#loginDws");
  dwsAvailable = env.dwsAvailable;
  badge.className = "env-badge";
  button.disabled = false;
  button.textContent = env.dwsAvailable ? "扫码授权" : "一键安装 DWS";

  if (!env.dwsAvailable) {
    badge.textContent = "未检测到 DWS";
    badge.classList.add("error");
    hint.textContent = env.platform && env.platform !== "windows"
      ? "点击“安装 / 权限帮助”手动安装"
      : "点击右侧安装，失败可手动安装";
    hint.title = hint.textContent;
    cliAccessState = {
      status: "not_installed",
      message: "尚未安装 DWS，请先完成安装。",
      detail: null,
    };
    renderSetupBanner();
    renderHelpGuideState();
  } else if (!env.authenticated) {
    lastDwsInstallError = "";
    if (preserveBlocked && cliAccessState.status === "blocked") {
      badge.textContent = "企业未开通 CLI 权限";
      badge.classList.add("error");
      hint.textContent = "需管理员开启“DWS CLI 管理”";
      hint.title = cliAccessState.detail || cliAccessState.message;
    } else {
      badge.textContent = "DWS 未授权";
      badge.classList.add("warning");
      hint.textContent = "请扫码授权（需企业开通 CLI）";
      hint.title = env.dwsPath || hint.textContent;
      cliAccessState = {
        status: "unauthenticated",
        message: "请先完成钉钉扫码授权；授权后将自动检测企业 CLI 权限。",
        detail: null,
      };
    }
    renderSetupBanner();
    renderHelpGuideState();
  } else {
    lastDwsInstallError = "";
    badge.textContent = cliAccessState.status === "blocked" ? "企业未开通 CLI 权限" : "DWS 已授权";
    badge.classList.add(cliAccessState.status === "blocked" ? "error" : "ok");
    const profile = [env.accountName, env.corpName].filter(Boolean).join(" · ");
    hint.textContent = profile || env.dwsPath || "授权状态正常";
    hint.title = profile && env.dwsPath ? `${profile}\n${env.dwsPath}` : hint.textContent;
    renderSetupBanner();
    renderHelpGuideState();
    if (probeCli) {
      runCliAccessProbe();
    }
  }
  return env;
}

form.addEventListener("input", (event) => {
  if (event.target?.closest?.(".picker-bar")) return;
  markFormDirty();
  updateRuleSummary();
  updateWechatBindWarning();
});

form.addEventListener("invalid", () => setWorkspaceView("config"), true);

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  const invalidReplySetting = [$("#replyDelaySeconds"), $("#replyCooldownMinutes")]
    .find((input) => !input.checkValidity());
  if (invalidReplySetting) {
    openReplySettings();
    invalidReplySetting.reportValidity();
    return;
  }
  const schedule = parseScheduleRange($("#scheduleRange").value);
  if (!schedule) {
    toast("每日开启结束时间格式应为 8:00-22:00，小时范围为 0-23", true);
    return;
  }
  const replyText = $("#replyText").value.trim();
  if (replyText && splitReplyVariants(replyText).length === 0) {
    toast("自动回复内容不能只包含分隔符，留空表示仅提醒不回复", true);
    $("#replyText").focus();
    return;
  }

  const runningNow = Boolean(selectedRule()?.running);
  const input = {
    id: $("#ruleId").value || null,
    name: $("#name").value.trim(),
    groupIds: splitLines($("#groupIds").value),
    people: splitLines($("#people").value),
    triggers: splitLines($("#triggers").value),
    triggerMode: $("#triggerMode").value || "any",
    excludeKeywords: splitLines($("#excludeKeywords").value),
    onlyAtMe: $("#onlyAtMe").checked,
    replyText,
    replyDelaySeconds: Number($("#replyDelaySeconds").value || 0),
    replyCooldownMinutes: Number($("#replyCooldownMinutes").value || 0),
    cooldownScope: $("#cooldownScope").value || "rule",
    scheduleStart: schedule.scheduleStart,
    scheduleEnd: schedule.scheduleEnd,
    scheduleDays: getScheduleDays(),
    scheduleAutoStart: $("#scheduleAutoStart").checked,
    windowsNotify: $("#windowsNotify").checked,
    wechatNotify: $("#wechatNotify").checked,
    aiTag: $("#aiTag").checked,
    mentionSender: $("#mentionSender").checked,
    restartIfRunning: runningNow,
  };

  const submitButton = event.submitter || form.querySelector('button[type="submit"]');
  const previousFocus = document.activeElement;
  form.inert = true;
  ruleList.inert = true;
  $("#newRule").disabled = true;
  form.setAttribute("aria-busy", "true");
  submitButton.disabled = true;
  submitButton.textContent = runningNow ? "正在保存并重启…" : "正在保存…";
  try {
    const saved = await invoke("save_rule", { input });
    selectedRuleId = typeof saved === "string" ? saved : saved.id;
    formDirty = false;
    await refreshRules({ reloadForm: true });
    if (saved?.warning) {
      toast(saved.warning, true);
    } else if (saved?.restarted) {
      toast("规则已保存并自动重启");
    } else {
      toast("规则已保存");
    }
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    form.inert = false;
    ruleList.inert = false;
    $("#newRule").disabled = false;
    form.removeAttribute("aria-busy");
    submitButton.disabled = false;
    setStatus(selectedRule());
    previousFocus?.focus();
  }
});

$("#startStop").addEventListener("click", async () => {
  if (ruleActionPending) return;
  const rule = selectedRule();
  if (!rule) return;
  if (!rule.running && formDirty) {
    toast("配置有未保存的修改，请先保存", true);
    return;
  }
  const starting = !rule.running;
  ruleActionPending = { id: rule.id, starting };
  setStatus(rule);
  try {
    await invoke(starting ? "start_rule" : "stop_rule", { ruleId: rule.id });
    await refreshRules();
    await refreshLogs();
    toast(starting ? "规则已启动" : "规则已停止");
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    ruleActionPending = null;
    setStatus(selectedRule());
  }
});

$("#duplicateRule").addEventListener("click", () => {
  const baseName = $("#name").value.trim() || selectedRule()?.name || "规则";
  const suffix = "（副本）";
  const maxBase = 80 - suffix.length;
  const copyName = `${baseName.slice(0, maxBase)}${suffix}`;
  selectedRuleId = null;
  $("#ruleId").value = "";
  $("#name").value = copyName;
  formDirty = true;
  setStatus(null);
  updateRuleSummary();
  renderRules();
  setWorkspaceView("config");
  $("#name").focus();
  $("#name").select();
  toast("已复制为新规则草稿，调整后点击保存即可");
});

$("#deleteRule").addEventListener("click", async () => {
  const rule = selectedRule();
  if (!rule || !window.confirm(`确定删除“${rule.name}”及其日志吗？`)) return;
  try {
    await invoke("delete_rule", { ruleId: rule.id });
    rules = rules.filter((item) => item.id !== rule.id);
    resetForm();
    toast("规则已删除");
  } catch (error) {
    toast(errorMessage(error), true);
  }
});

$("#newRule").addEventListener("click", () => {
  if (!confirmDiscardChanges()) return;
  resetForm();
  $("#name").focus();
});

$("#configTab").addEventListener("click", () => setWorkspaceView("config"));
$("#activityTab").addEventListener("click", () => setWorkspaceView("activity"));
$("#workspaceTabs").addEventListener("keydown", (event) => {
  if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
  event.preventDefault();
  const next = event.target === $("#configTab") ? $("#activityTab") : $("#configTab");
  next.click();
  next.focus();
});

$("#openReplySettings").addEventListener("click", openReplySettings);
$("#closeReplySettings").addEventListener("click", closeReplySettings);
$("#dismissReplySettings").addEventListener("click", closeReplySettings);
$("#replySettingsDialog").addEventListener("input", () => {
  markFormDirty();
  updateRuleSummary();
});
$("#replySettingsDialog").addEventListener("change", () => {
  markFormDirty();
  updateRuleSummary();
});
$("#triggerMode").addEventListener("change", () => {
  updateTriggerModeHint();
  markFormDirty();
  updateRuleSummary();
});
$("#scheduleDaysPicker").addEventListener("click", (event) => {
  const dayChip = event.target.closest("button[data-day]");
  if (dayChip) {
    const pressed = dayChip.getAttribute("aria-pressed") === "true";
    dayChip.setAttribute("aria-pressed", String(!pressed));
    markFormDirty();
    updateRuleSummary();
    return;
  }
  const preset = event.target.closest("button[data-days-preset]");
  if (preset) {
    const kind = preset.dataset.daysPreset;
    if (kind === "workdays") setScheduleDays([1, 2, 3, 4, 5]);
    else if (kind === "weekend") setScheduleDays([6, 7]);
    else setScheduleDays([]);
    markFormDirty();
    updateRuleSummary();
  }
});
for (const evt of ["focus", "pointerdown", "keyup", "select", "input"]) {
  $("#replyText").addEventListener(evt, () => {
    replyTextSelectionReady = true;
  });
}

$("#replyTemplateChips").addEventListener("click", (event) => {
  const chip = event.target.closest("button[data-insert], button[data-insert-separator]");
  if (!chip) return;
  const textarea = $("#replyText");
  const value = textarea.value;
  const start = replyTextSelectionReady ? (textarea.selectionStart ?? value.length) : value.length;
  const end = replyTextSelectionReady ? (textarea.selectionEnd ?? value.length) : value.length;
  const before = value.slice(0, start);
  const after = value.slice(end);
  let nextValue;
  let caret;

  if (chip.dataset.insertSeparator) {
    if (!before.trim() && !after.trim()) {
      nextValue = "\n---\n";
      caret = 0;
    } else {
      const prefix = before.length === 0 || before.endsWith("\n") ? "" : "\n";
      const suffix = after.startsWith("\n") ? "" : "\n";
      const insertion = `${prefix}---${suffix}`;
      nextValue = `${before}${insertion}${after}`;
      caret = start + prefix.length + 3 + 1;
    }
  } else {
    const token = chip.dataset.insert || "";
    nextValue = `${before}${token}${after}`;
    caret = start + token.length;
  }

  textarea.value = nextValue;
  textarea.focus();
  textarea.setSelectionRange(caret, caret);
  replyTextSelectionReady = true;
  markFormDirty();
  updateRuleSummary();
});
$("#replySettingsDialog").addEventListener("close", () => {
  $("#openReplySettings").focus();
});
bindDialogBackdropClose($("#replySettingsDialog"), closeReplySettings);

$("#groupSearchBtn").addEventListener("click", runGroupSearch);
$("#groupSearchInput").addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    runGroupSearch();
  }
});
$("#personSearchBtn").addEventListener("click", runPersonSearch);
$("#personSearchInput").addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    runPersonSearch();
  }
});

async function sendTestNotification(channel, button) {
  const label = button.textContent;
  button.disabled = true;
  button.textContent = "发送中…";
  try {
    await invoke("test_notification", { channel });
    toast(channel === "windows" ? "已发送桌面测试通知" : "已发送微信测试通知");
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    button.disabled = false;
    button.textContent = label;
  }
}

$("#testWindowsNotify").addEventListener("click", (event) => {
  event.preventDefault();
  event.stopPropagation();
  sendTestNotification("windows", event.currentTarget);
});
$("#testWechatNotify").addEventListener("click", (event) => {
  event.preventDefault();
  event.stopPropagation();
  sendTestNotification("wechat", event.currentTarget);
});
$("#openWechatFromRule").addEventListener("click", () => openWechatModal());

$("#logFilters").addEventListener("click", (event) => {
  const button = event.target.closest("button[data-log-filter]");
  if (!button) return;
  logFilter = button.dataset.logFilter || "all";
  for (const node of $("#logFilters").querySelectorAll("button[data-log-filter]")) {
    node.classList.toggle("active", node === button);
  }
  renderLogs();
});

$("#copyLogs").addEventListener("click", async () => {
  const visible = filteredLogLines();
  if (!visible.length) {
    toast("当前没有可复制的日志", true);
    return;
  }
  const text = visible.join("\n");
  try {
    await navigator.clipboard.writeText(text);
    toast(`已复制 ${visible.length} 条日志`);
  } catch (_) {
    toast("复制失败，请手动选中日志内容复制", true);
  }
});

$("#clearLogs").addEventListener("click", async () => {
  if (!selectedRuleId) return;
  if (!window.confirm("确定清空当前规则的全部日志吗？")) return;
  try {
    await invoke("clear_logs", { ruleId: selectedRuleId });
    latestLogLines = [];
    renderLogs();
    toast("日志已清空");
  } catch (error) {
    toast(errorMessage(error), true);
  }
});

$("#openAppSettings").addEventListener("click", openAppSettings);
$("#closeAppSettings").addEventListener("click", closeAppSettings);
$("#dismissAppSettings").addEventListener("click", closeAppSettings);
bindDialogBackdropClose($("#appSettingsDialog"), closeAppSettings);
$("#appSettingsDialog").addEventListener("close", () => {
  $("#openAppSettings").focus();
});

async function persistAppSettings() {
  try {
    const result = await invoke("save_app_settings", {
      minimizeToTray: $("#settingMinimizeToTray").checked,
      autostart: $("#settingAutostart").checked,
    });
    appSettings = { ...appSettings, ...result };
    $("#settingMinimizeToTray").checked = Boolean(appSettings.minimizeToTray);
    $("#settingAutostart").checked = Boolean(appSettings.autostart);
    toast("应用设置已保存");
  } catch (error) {
    toast(errorMessage(error), true);
    await refreshAppSettings();
  }
}

$("#settingMinimizeToTray").addEventListener("change", persistAppSettings);
$("#settingAutostart").addEventListener("change", persistAppSettings);
$("#quitAppBtn").addEventListener("click", async () => {
  if (!confirmQuitApp()) return;
  allowWindowClose = true;
  await invoke("quit_app");
});

$("#exportRulesBtn").addEventListener("click", async () => {
  try {
    const json = await invoke("export_rules");
    const blob = new Blob([json], { type: "application/json;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    const today = new Date().toISOString().slice(0, 10);
    link.href = url;
    link.download = `dingtalk-auto-reply-rules-${today}.json`;
    document.body.append(link);
    link.click();
    link.remove();
    URL.revokeObjectURL(url);
    toast("规则配置已导出");
  } catch (error) {
    toast(errorMessage(error), true);
  }
});

$("#importRulesBtn").addEventListener("click", () => {
  $("#importRulesFile").click();
});

$("#importRulesFile").addEventListener("change", async (event) => {
  const input = event.currentTarget;
  const file = input.files?.[0];
  input.value = "";
  if (!file) return;
  try {
    const json = await file.text();
    const result = await invoke("import_rules", { json, mode: "merge" });
    await refreshRules();
    if (!selectedRuleId && rules.length > 0) {
      loadRule(rules[0]);
    }
    toast(`已导入 ${result.imported} 条规则（当前共 ${result.total} 条）`);
  } catch (error) {
    toast(errorMessage(error), true);
  }
});

window.addEventListener("keydown", (event) => {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
    if (
      $("#replySettingsDialog").open
      || $("#wechatModal").open
      || $("#appSettingsDialog").open
      || $("#helpGuideDialog").open
      || $("#updateModal").open
    ) {
      return;
    }
    event.preventDefault();
    form.requestSubmit();
  }
});

$("#checkUpdateBtn").addEventListener("click", () => checkForUpdates({ silent: false }));
$("#settingsDownloadUpdateBtn").addEventListener("click", () => {
  closeAppSettings();
  openUpdateModal();
});
$("#openUpdateModalBtn").addEventListener("click", openUpdateModal);
$("#bannerDownloadUpdateBtn").addEventListener("click", openUpdateDownload);
$("#dismissUpdateBannerBtn").addEventListener("click", () => {
  updateBannerDismissed = true;
  renderUpdateUi();
});
$("#closeUpdateModal").addEventListener("click", closeUpdateModal);
$("#dismissUpdateModal").addEventListener("click", closeUpdateModal);
$("#downloadUpdateBtn").addEventListener("click", openUpdateDownload);
$("#copyUpdateUrlBtn").addEventListener("click", () => {
  if (updateState.downloadUrl) {
    copyText(updateState.downloadUrl, "下载链接已复制");
  }
});
bindDialogBackdropClose($("#updateModal"), closeUpdateModal);

$("#openHelpGuide").addEventListener("click", () => openHelpGuide("quickstart"));
$("#openDwsHelpLink").addEventListener("click", () => {
  openHelpGuide(envState.dwsAvailable ? "cli-access" : "manual-install");
});
$("#closeHelpGuide").addEventListener("click", closeHelpGuide);
$("#dismissHelpGuide").addEventListener("click", closeHelpGuide);
bindDialogBackdropClose($("#helpGuideDialog"), closeHelpGuide);
$("#helpGuideDialog").addEventListener("close", () => {
  $("#openHelpGuide").focus();
});
$("#helpGuideTabs").addEventListener("click", (event) => {
  const btn = event.target.closest("button[data-guide-tab]");
  if (btn) setHelpGuideTab(btn.dataset.guideTab);
});
$("#helpGuideTabs").addEventListener("keydown", (event) => {
  if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
  const tabs = [...$("#helpGuideTabs").querySelectorAll("button[data-guide-tab]")];
  const index = tabs.indexOf(event.target);
  if (index < 0) return;
  event.preventDefault();
  const next = tabs[(index + (event.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length];
  setHelpGuideTab(next.dataset.guideTab);
  next.focus();
});

async function handleSetupBannerAction(action) {
  if (action === "manual-install") {
    openHelpGuide("manual-install");
  } else if (action === "cli-guide") {
    openHelpGuide("cli-access");
  } else if (action === "recheck-cli") {
    await runCliAccessProbe({ showToast: true });
  } else if (action === "recheck-env") {
    const env = await refreshEnvironment({ probeCli: true });
    if (!env.dwsAvailable) toast("仍未检测到 DWS，请先完成安装", true);
    else if (!env.authenticated) toast("已检测到 DWS，请点击左下角“扫码授权”");
    else toast("已检测到 DWS 并已登录，正在核验企业 CLI 权限");
  }
}

$("#setupPrimaryAction").addEventListener("click", (event) => {
  handleSetupBannerAction(event.currentTarget.dataset.action);
});
$("#setupSecondaryAction").addEventListener("click", (event) => {
  handleSetupBannerAction(event.currentTarget.dataset.action);
});
$("#setupOpenGuide").addEventListener("click", () => openHelpGuide("quickstart"));

$("#runCliProbeBtn").addEventListener("click", async () => {
  const env = await refreshEnvironment({ probeCli: false });
  if (!env.dwsAvailable) {
    toast("请先安装 DWS", true);
    setHelpGuideTab("manual-install");
    return;
  }
  if (!env.authenticated) {
    toast("请先点击左下角“扫码授权”登录钉钉", true);
    return;
  }
  await runCliAccessProbe({ showToast: true });
});

$("#recheckDwsBtn").addEventListener("click", async () => {
  const env = await refreshEnvironment({ probeCli: true });
  if (env.dwsAvailable) {
    toast("已成功检测到 DWS！");
  } else {
    toast("仍未检测到 DWS；如刚完成安装，请重启应用或检查 PATH / DWS_PATH", true);
  }
});

$("#guidePanelInstall").addEventListener("click", (event) => {
  const btn = event.target.closest("button[data-copy-cmd]");
  if (!btn) return;
  copyText(btn.dataset.copyCmd || "", "安装命令已复制，请粘贴到终端执行");
});

$("#copyManagedDirBtn").addEventListener("click", () => {
  if (!envState.managedDwsDir) return;
  copyText(envState.managedDwsDir, "托管目录路径已复制");
});

$("#openManagedDirBtn").addEventListener("click", async () => {
  try {
    await invoke("open_dws_install_dir");
    toast("已打开 DWS 托管目录");
  } catch (error) {
    toast(errorMessage(error), true);
  }
});

$("#loginDws").addEventListener("click", async () => {
  const button = $("#loginDws");
  const installing = !dwsAvailable;
  let blockedByOrgCli = false;
  button.disabled = true;
  button.textContent = installing ? "正在安装…" : "等待扫码…";
  try {
    await invoke(installing ? "install_dws" : "login_dws");
    const env = await refreshEnvironment({ probeCli: !installing });
    if (installing && !env.dwsAvailable) {
      throw new Error("DWS 安装已完成，但应用仍未检测到 dws.exe");
    }
    toast(installing ? "DWS 安装成功，请继续扫码授权" : "钉钉授权成功，正在检测企业 CLI 权限…");
  } catch (error) {
    const msg = errorMessage(error);
    toast(msg, true);
    if (installing) {
      openHelpGuide("manual-install", { installError: msg });
    } else if (looksLikeCliAccessError(msg)) {
      blockedByOrgCli = true;
      cliAccessState = {
        status: "blocked",
        message: "检测到当前企业可能尚未开通“DWS CLI 管理”或账号不在可用范围。",
        detail: msg,
      };
      renderSetupBanner();
      openHelpGuide("cli-access");
    }
  } finally {
    try {
      await refreshEnvironment({ probeCli: false, preserveBlocked: blockedByOrgCli });
    } catch (_) {
      button.disabled = false;
      button.textContent = dwsAvailable ? "扫码授权" : "一键安装 DWS";
    }
  }
});

$("#wechatAuth").addEventListener("click", () => {
  if (wechatState.bound) logoutWechat();
  else openWechatModal();
});

$("#closeWechatModal").addEventListener("click", closeWechatModal);
$("#dismissWechatModal").addEventListener("click", closeWechatModal);
$("#wechatLogout").addEventListener("click", logoutWechat);
bindDialogBackdropClose($("#wechatModal"), closeWechatModal);
$("#wechatModal").addEventListener("close", () => {
  wechatLoginGeneration += 1;
  stopWechatLoginPolling();
  $("#wechatAuth").focus();
});

for (const dialog of document.querySelectorAll("dialog")) {
  dialog.addEventListener("close", () => {
    const toastNode = $("#toast");
    if (toastNode && toastNode.parentElement === dialog) {
      mountToastFallback(toastNode);
    }
  });
}

window.addEventListener("beforeunload", (event) => {
  if (!formDirty || allowWindowClose) return;
  event.preventDefault();
  event.returnValue = "";
});

appWindow.onCloseRequested(async (event) => {
  if (appSettings.minimizeToTray && appSettings.trayAvailable) {
    event.preventDefault();
    try {
      const hidden = await invoke("hide_to_tray");
      if (hidden) return;
    } catch (error) {
      console.warn("最小化到托盘失败", error);
    }
    if (confirmQuitApp()) {
      allowWindowClose = true;
      await invoke("quit_app");
    }
    return;
  }
  if (confirmQuitApp()) {
    allowWindowClose = true;
    return;
  }
  event.preventDefault();
}).catch((error) => console.warn("监听窗口关闭失败", error));

$("#wechatVerifyForm").addEventListener("submit", async (event) => {
  event.preventDefault();
  const code = $("#wechatVerifyCode").value.trim();
  if (!code) return;
  const button = event.submitter || $("#wechatVerifyForm").querySelector("button");
  button.disabled = true;
  try {
    await invoke("wechat_submit_verify_code", { code });
    $("#wechatVerifyCode").value = "";
    toast("验证码已提交");
    await pollWechatLogin();
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    button.disabled = false;
  }
});

async function poll() {
  if (polling || document.hidden) return;
  polling = true;
  try {
    const tasks = [refreshRules(), refreshWechatStatus()];
    if (!$("#activityPane").hidden) tasks.push(refreshLogs());
    await Promise.all(tasks);
  } catch (error) {
    console.warn("刷新状态失败", error);
  } finally {
    polling = false;
  }
}

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) poll();
});

async function init() {
  resetForm();
  try {
    await Promise.all([
      refreshEnvironment(),
      refreshRules(),
      refreshWechatStatus(),
      refreshAppSettings(),
    ]);
    if (!selectedRuleId && rules.length > 0) {
      loadRule(rules[0]);
    }
    checkForUpdates({ silent: true });
  } catch (error) {
    toast(errorMessage(error), true);
  }
  window.setInterval(poll, 3000);
}

init();
