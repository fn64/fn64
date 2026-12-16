// Drives the grid in headless Chrome for test_grid_browser.py: argv = chrome path, base url, token, profile dir, family-key, loner-key.
// Prints one JSON object of observations; the Python test asserts on it.
import { spawn } from "node:child_process";
const [chromePath, base, token, profile, famKey, lonerKey] = process.argv.slice(2);
const chrome = spawn(chromePath, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--window-size=1300,900", "about:blank"], { stdio: "ignore" });
const sleep = ms => new Promise(r => setTimeout(r, ms));
let port;
for (let i = 0; i < 100 && !port; i++) {
  try { port = (await import("node:fs")).readFileSync(`${profile}/DevToolsActivePort`, "utf8").split("\n")[0]; } catch { await sleep(100); }
}
let targets;
for (let i = 0; i < 50 && !targets; i++) { try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); } catch { await sleep(100); } }
const ws = new WebSocket(targets.find(t => t.type === "page").webSocketDebuggerUrl);
await new Promise(r => ws.onopen = r);
let id = 0; const pending = new Map(); const errors = [];
ws.onmessage = m => {
  const d = JSON.parse(m.data);
  if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); }
  if (d.method === "Runtime.exceptionThrown") errors.push(d.params.exceptionDetails.exception?.description || d.params.exceptionDetails.text);
};
const send = (method, params = {}) => new Promise(r => { const i = ++id; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
const ev = async expr => {
  const r = await send("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true });
  if (r.result.exceptionDetails) throw new Error(JSON.stringify(r.result.exceptionDetails.exception?.description || r.result.exceptionDetails));
  return r.result.result.value;
};
let first = true;
const load = async () => {
  await send("Page.navigate", { url: first ? `${base}/?k=${token}` : `${base}/` }); first = false;
  for (let i = 0; i < 100; i++) { await sleep(100); if (await ev(`typeof S !== "undefined" && S.tiles.length > 0 && document.querySelector("#grid .tile") !== null`)) return; }
  throw new Error("the grid never rendered");
};
const setSel = (sel, v) => ev(`(() => { const s = document.getElementById(${JSON.stringify(sel)}); s.value = ${JSON.stringify(v)}; s.dispatchEvent(new Event("change")); })(); 1`);
const keys = () => ev(`[...document.querySelectorAll(".tile")].map(e => e.dataset.key)`);
const gridKeys = () => ev(`[...document.querySelectorAll("#grid > .tile")].map(e => e.dataset.key)`);
await send("Runtime.enable"); await send("Page.enable");
const out = {};
await load();
await setSel("appr", "none");
out.before = await keys();
await ev(`approve([{ rom: ${JSON.stringify(famKey)}, frame: "d-0030" }])`); await sleep(300);
out.afterFamilyApproved = await keys();
await ev(`approve([{ rom: ${JSON.stringify(lonerKey)}, frame: "d-0030" }])`); await sleep(300);
out.afterLonerApproved = await keys();
out.count = await ev(`document.getElementById("count").textContent`);
await load(); await setSel("appr", "none");
out.reloadedUnapproved = await keys();
await setSel("appr", "approved");
out.reloadedApproved = await keys();
await setSel("appr", "");
await ev(`toggleFamily(S.tiles.find(t => t.key === ${JSON.stringify(famKey)}))`); await sleep(200);
out.expandedAll = await keys();
await setSel("appr", "none"); await sleep(100);
out.expandedUnapproved = await keys();
await setSel("appr", "");
await ev(`document.getElementById("allv").click()`); await sleep(200);
await setSel("appr", "none");
out.allVariantsUnapproved = await gridKeys();
// the other filters that a change can move a ROM out of: pinned and flagged
await load(); await setSel("pins", "none");
out.noPinsBefore = await keys();
await ev(`(async () => { openModal(S.tiles.find(t => t.key === ${JSON.stringify(lonerKey)})); S.kind = "note"; S.draft = { frame: "d-0030", x: 0.3, y: 0.5, kind: "note", values: {} }; drawPinPanel(); document.getElementById("f_text").value = "hi"; await savePin(); closeModal(); })()`); await sleep(300);
out.noPinsAfter = await keys();
await load(); await setSel("pins", "none");
out.noPinsReloaded = await keys();
await setSel("pins", "has");
out.pinnedReloaded = await keys();
await setSel("pins", ""); await setSel("flag", "none");
out.unflaggedBefore = await keys();
await ev(`postFlag(S.tiles.find(t => t.key === ${JSON.stringify(famKey)}), "set", [], "")`); await sleep(300);
out.unflaggedAfter = await keys();
await load(); await setSel("flag", "none");
out.unflaggedReloaded = await keys();
await setSel("flag", "any");
out.flaggedReloaded = await keys();
await setSel("flag", "");
// the modal's next and previous stay where they were after the open tile leaves the filter
await setSel("appr", "");
await ev(`openModal(S.tiles.find(t => t.key === ${JSON.stringify(famKey)}))`); await sleep(200);
out.modalNeighbours = await ev(`(S.navList || []).map(t => t.key)`);
out.errors = errors;
console.log(JSON.stringify(out));
chrome.kill();
process.exit(0);
