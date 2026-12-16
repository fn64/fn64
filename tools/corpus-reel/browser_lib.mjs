// Headless Chrome over the debugging protocol, for the grid's browser tests (browser_check.mjs, browser_cohort.mjs).
import { spawn } from "node:child_process";
import fs from "node:fs";

export const sleep = ms => new Promise(r => setTimeout(r, ms));

export async function startBrowser({ chromePath, base, token, profile }) {
  const chrome = spawn(chromePath, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--window-size=1300,900", "about:blank"], { stdio: "ignore" });
  let port;
  for (let i = 0; i < 100 && !port; i++) {
    try { port = fs.readFileSync(`${profile}/DevToolsActivePort`, "utf8").split("\n")[0]; } catch { await sleep(100); }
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
    for (let i = 0; i < 100; i++) { await sleep(100); if (await ev(`typeof S !== "undefined" && S.tiles.length > 0 && document.querySelector("#grid .tile") !== null`)) { await sleep(150); return; } }
    throw new Error("the grid never rendered");
  };
  const setSel = (sel, v) => ev(`(() => { const s = document.getElementById(${JSON.stringify(sel)}); s.value = ${JSON.stringify(v)}; s.dispatchEvent(new Event("change")); })(); 1`);
  const keys = () => ev(`[...document.querySelectorAll(".tile")].map(e => e.dataset.key)`);
  const gridKeys = () => ev(`[...document.querySelectorAll("#grid > .tile")].map(e => e.dataset.key)`);
  await send("Runtime.enable"); await send("Page.enable");
  return { ev, send, load, setSel, keys, gridKeys, errors, sleep, close: () => { chrome.kill(); } };
}
