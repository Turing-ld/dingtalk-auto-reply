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
let toastTimer;
let wechatState = { authenticated: false, bound: false, status: "", message: "" };
let wechatSessionId = "";
let wechatLoginTimer;
let wechatLoginBusy = false;
let wechatLoginGeneration = 0;
let allowWindowClose = false;

function errorMessage(error) {
  if (typeof error === "string") return error;
  if (error && typeof error.message === "string") return error.message;
  return String(error);
}

function toast(message, error = false) {
  const node = $("#toast");
  node.textContent = String(message);
  node.className = error ? "show error" : "show";
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    node.className = "";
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
    hint.textContent = "请在微信中给 ClawBot 发送“绑定通知”";
    button.textContent = "完成绑定";
  } else {
    badge.textContent = "微信通知 Beta · 未授权";
    badge.classList.add("warning");
    hint.textContent = wechatState.message || "扫码授权微信机器人后可接收通知";
    button.textContent = "扫码授权";
  }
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
  if (!dialog.open) dialog.showModal();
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
  if (!dialog.open) dialog.showModal();
  $("#replyDelaySeconds").focus();
}

function closeReplySettings() {
  const dialog = $("#replySettingsDialog");
  if (dialog.open) dialog.close();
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

function updateRuleSummary() {
  const targetCount = splitLines($("#groupIds").value).length + splitLines($("#people").value).length;
  const triggerCount = splitLines($("#triggers").value).length;
  const schedule = $("#scheduleRange").value.trim();
  const delay = Number($("#replyDelaySeconds").value || 0);
  const cooldown = Number($("#replyCooldownMinutes").value || 0);

  $("#formTitle").textContent = $("#name").value.trim() || (selectedRuleId ? "未命名规则" : "新增规则");
  $("#summaryTargets").textContent = targetCount ? String(targetCount) : "不限";
  $("#summaryTriggers").textContent = triggerCount ? String(triggerCount) : "全部";
  $("#summarySchedule").textContent = schedule ? schedule.replace(/\s*-\s*/, "–") : "全天";
  $("#replySettingsSummary").textContent = `${delay ? `延迟 ${delay} 秒` : "立即回复"} · ${cooldown ? `冷却 ${cooldown} 分钟` : "不冷却"}`;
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
  if (!rule) {
    status.textContent = formDirty ? "有未保存修改" : "未保存";
    status.className = formDirty ? "status-pill unsaved" : "status-pill neutral";
    startStop.textContent = "启动规则";
    startStop.disabled = true;
    startStop.toggleAttribute("aria-busy", false);
    $("#deleteRule").hidden = true;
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
}

function resetForm() {
  selectedRuleId = null;
  form.reset();
  $("#windowsNotify").checked = true;
  $("#wechatNotify").checked = false;
  $("#aiTag").checked = true;
  $("#mentionSender").checked = false;
  $("#scheduleAutoStart").checked = false;
  $("#replyDelaySeconds").value = "10";
  $("#replyCooldownMinutes").value = "3";
  $("#scheduleRange").value = "8:00-22:00";
  $("#ruleId").value = "";
  $("#formTitle").textContent = "新增规则";
  formDirty = false;
  setStatus(null);
  updateRuleSummary();
  setWorkspaceView("config");
  renderRules();
  $("#logs").textContent = "选择规则后查看日志。";
  $("#logHint").textContent = "选择规则后查看";
  $("#activityCount").textContent = "0";
}

function loadRule(rule) {
  selectedRuleId = rule.id;
  $("#ruleId").value = rule.id;
  $("#name").value = rule.name;
  $("#groupIds").value = (rule.groupIds || []).join("\n");
  $("#people").value = (rule.people || []).join("\n");
  $("#triggers").value = (rule.triggers || []).join("\n");
  $("#replyText").value = rule.replyText || "";
  $("#replyDelaySeconds").value = rule.replyDelaySeconds ?? 0;
  $("#replyCooldownMinutes").value = rule.replyCooldownMinutes ?? 0;
  const scheduleStart = rule.scheduleStart ?? "";
  const scheduleEnd = rule.scheduleEnd ?? "";
  $("#scheduleRange").value = scheduleStart || scheduleEnd ? `${scheduleStart}-${scheduleEnd}` : "";
  $("#scheduleAutoStart").checked = Boolean(rule.scheduleAutoStart);
  $("#windowsNotify").checked = Boolean(rule.windowsNotify);
  $("#wechatNotify").checked = Boolean(rule.wechatNotify);
  $("#aiTag").checked = Boolean(rule.aiTag);
  $("#mentionSender").checked = Boolean(rule.mentionSender);
  $("#formTitle").textContent = rule.name;
  formDirty = false;
  setStatus(rule);
  updateRuleSummary();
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

async function refreshLogs() {
  if (!selectedRuleId) return;
  const ruleId = selectedRuleId;
  const logNode = $("#logs");
  const stayAtBottom = logNode.scrollHeight - logNode.scrollTop - logNode.clientHeight < 32;
  try {
    const lines = await invoke("get_logs", { ruleId });
    if (ruleId !== selectedRuleId) return;
    logNode.textContent = lines.length ? lines.join("\n") : "暂无日志。";
    $("#logHint").textContent = `最近 ${lines.length} 条（最多 100 条）`;
    $("#activityCount").textContent = String(lines.length);
    if (stayAtBottom) logNode.scrollTop = logNode.scrollHeight;
  } catch (error) {
    if (ruleId !== selectedRuleId) return;
    logNode.textContent = `读取日志失败：${errorMessage(error)}`;
  }
}

async function refreshEnvironment() {
  const env = await invoke("environment");
  const badge = $("#environment");
  const button = $("#loginDws");
  dwsAvailable = env.dwsAvailable;
  badge.className = "env-badge";
  button.disabled = false;
  button.textContent = env.dwsAvailable ? "扫码授权" : "一键安装 DWS";

  if (!env.dwsAvailable) {
    badge.textContent = "未检测到 DWS";
    badge.classList.add("error");
    $("#environmentHint").textContent = "无需 Node，点击右侧即可安装";
  } else if (!env.authenticated) {
    badge.textContent = "DWS 未授权";
    badge.classList.add("warning");
    $("#environmentHint").textContent = env.dwsPath || "点击按钮完成扫码授权";
  } else {
    badge.textContent = "DWS 已授权";
    badge.classList.add("ok");
    $("#environmentHint").textContent = env.dwsPath || "授权状态正常";
  }
  return env;
}

form.addEventListener("input", () => {
  markFormDirty();
  updateRuleSummary();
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

  const input = {
    id: $("#ruleId").value || null,
    name: $("#name").value.trim(),
    groupIds: splitLines($("#groupIds").value),
    people: splitLines($("#people").value),
    triggers: splitLines($("#triggers").value),
    replyText: $("#replyText").value.trim(),
    replyDelaySeconds: Number($("#replyDelaySeconds").value || 0),
    replyCooldownMinutes: Number($("#replyCooldownMinutes").value || 0),
    scheduleStart: schedule.scheduleStart,
    scheduleEnd: schedule.scheduleEnd,
    scheduleAutoStart: $("#scheduleAutoStart").checked,
    windowsNotify: $("#windowsNotify").checked,
    wechatNotify: $("#wechatNotify").checked,
    aiTag: $("#aiTag").checked,
    mentionSender: $("#mentionSender").checked,
  };

  const submitButton = event.submitter || form.querySelector('button[type="submit"]');
  const submitLabel = submitButton.textContent;
  const previousFocus = document.activeElement;
  form.inert = true;
  ruleList.inert = true;
  $("#newRule").disabled = true;
  form.setAttribute("aria-busy", "true");
  submitButton.disabled = true;
  submitButton.textContent = "正在保存…";
  try {
    selectedRuleId = await invoke("save_rule", { input });
    formDirty = false;
    await refreshRules({ reloadForm: true });
    toast("规则已保存");
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    form.inert = false;
    ruleList.inert = false;
    $("#newRule").disabled = false;
    form.removeAttribute("aria-busy");
    submitButton.disabled = false;
    submitButton.textContent = submitLabel;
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
$("#replySettingsDialog").addEventListener("close", () => {
  $("#openReplySettings").focus();
});

$("#loginDws").addEventListener("click", async () => {
  const button = $("#loginDws");
  const installing = !dwsAvailable;
  button.disabled = true;
  button.textContent = installing ? "正在安装…" : "等待扫码…";
  try {
    await invoke(installing ? "install_dws" : "login_dws");
    const env = await refreshEnvironment();
    if (installing && !env.dwsAvailable) {
      throw new Error("DWS 安装已完成，但应用仍未检测到 dws.exe");
    }
    toast(installing ? "DWS 安装成功，请继续扫码授权" : "钉钉授权成功");
  } catch (error) {
    toast(errorMessage(error), true);
  } finally {
    try {
      await refreshEnvironment();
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
$("#wechatModal").addEventListener("click", (event) => {
  const dialog = $("#wechatModal");
  const bounds = dialog.getBoundingClientRect();
  const outside = event.clientX < bounds.left || event.clientX > bounds.right
    || event.clientY < bounds.top || event.clientY > bounds.bottom;
  if (outside) closeWechatModal();
});
$("#wechatModal").addEventListener("close", () => {
  wechatLoginGeneration += 1;
  stopWechatLoginPolling();
  $("#wechatAuth").focus();
});

window.addEventListener("beforeunload", (event) => {
  if (!formDirty || allowWindowClose) return;
  event.preventDefault();
  event.returnValue = "";
});

appWindow.onCloseRequested((event) => {
  if (!formDirty || window.confirm("当前修改尚未保存，确定关闭应用吗？")) {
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
  if (polling) return;
  polling = true;
  try {
    await Promise.all([refreshRules(), refreshLogs(), refreshWechatStatus()]);
  } catch (error) {
    console.warn("刷新状态失败", error);
  } finally {
    polling = false;
  }
}

async function init() {
  resetForm();
  try {
    await Promise.all([refreshEnvironment(), refreshRules(), refreshWechatStatus()]);
  } catch (error) {
    toast(errorMessage(error), true);
  }
  window.setInterval(poll, 3000);
}

init();
