import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import vm from "node:vm";

const [html, js] = await Promise.all([
  readFile(new URL("./src/index.html", import.meta.url), "utf8"),
  readFile(new URL("./src/app.js", import.meta.url), "utf8"),
]);

const htmlIds = [...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id);
assert.equal(new Set(htmlIds).size, htmlIds.length, "HTML id 必须唯一");

const queriedIds = new Set([...js.matchAll(/\$\("#([^"]+)"\)/g)].map(([, id]) => id));
for (const id of queriedIds) assert(htmlIds.includes(id), `缺少 #${id}`);

assert.match(html, /<form id="ruleForm"[\s\S]*?<button class="primary" type="submit">/);
assert.match(html, /id="configPane"[\s\S]*id="activityPane"/);
assert.match(html, /<div id="toast"[^>]*popover="manual"/, "#toast 必须启用 popover=\"manual\" 以渲染在 modal dialog 顶层之上");
assert.equal((js.match(/\.showModal\(/g) || []).length, 1, "所有模态弹窗必须通过 showModalDialog() 打开");
assert.match(js, /if \(event\.target !== dialog\) return;/, "弹窗遮罩点击关闭必须校验 event.target === dialog，避免误关闭下拉选择");

// Verify frontend splitReplyVariants matches backend rules
const splitSlice = js.match(/function isReplyDividerLine[\s\S]*?function updateReplyVariantsHint/);
assert(splitSlice, "缺少 splitReplyVariants 实现");
const sandbox = {};
vm.runInNewContext(`${splitSlice[0].replace(/function updateReplyVariantsHint$/, "")}\nthis.splitReplyVariants = splitReplyVariants;`, sandbox);
const split = (text) => Array.from(sandbox.splitReplyVariants(text));
assert.deepEqual(split("话术1\n---\n话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("话术1\n—-\n话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("话术1\n——\n话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("话术1\n－－－\n话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("话术1---话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("话术1 --- 话术2"), ["话术1", "话术2"]);
assert.deepEqual(split("资料：https://example.com/a---b --- 收到"), ["资料：https://example.com/a---b", "收到"]);
assert.deepEqual(split("你好——我在开会\n12月16日—12月18日"), ["你好——我在开会\n12月16日—12月18日"]);
assert.deepEqual(split("---\n---"), []);

console.log(`UI contract OK: ${htmlIds.length} unique IDs, ${queriedIds.size} JS bindings`);
