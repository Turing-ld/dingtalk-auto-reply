import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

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
console.log(`UI contract OK: ${htmlIds.length} unique IDs, ${queriedIds.size} JS bindings`);
