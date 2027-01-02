// Headless Chrome over the debugging protocol, for the grid's browser tests (browser_check.mjs, browser_cohort.mjs).
import { spawn } from "node:child_process";
import fs from "node:fs";

export const sleep = ms => new Promise(r => setTimeout(r, ms));

const STARTUP_TIMEOUT_MS = 20_000;
const POLL_INTERVAL_MS = 100;
const MAX_STDERR_BYTES = 8192;

export async function startBrowser({ chromePath, base, token, profile }) {
  const chrome = spawn(
    chromePath,
    ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--window-size=1300,900", "about:blank"],
    { stdio: ["ignore", "ignore", "pipe"] }
  );
  let stderrBuf = "";
  chrome.stderr?.on("data", chunk => {
    stderrBuf += chunk.toString("utf8");
    if (stderrBuf.length > MAX_STDERR_BYTES) stderrBuf = stderrBuf.slice(-MAX_STDERR_BYTES);
  });
  let spawnErr = null;
  let exited = null;
  chrome.on("error", err => { spawnErr = err; });
  chrome.on("exit", (code, signal) => { exited = { code, signal }; });

  const failDetail = reason => {
    const bits = [reason];
    if (spawnErr) bits.push(`spawn error: ${spawnErr.message}`);
    if (exited) bits.push(`chrome exited (code=${exited.code}, signal=${exited.signal})`);
    const trimmed = stderrBuf.trim();
    if (trimmed) bits.push(`stderr: ${trimmed}`);
    return new Error(bits.join("; "));
  };

  let ws = null;
  try {
    const deadline = Date.now() + STARTUP_TIMEOUT_MS;
    let port = null;
    while (!port) {
      if (spawnErr || exited) throw failDetail("Chrome terminated before writing DevToolsActivePort");
      try {
        const line = fs.readFileSync(`${profile}/DevToolsActivePort`, "utf8").split(/\r?\n/)[0]?.trim();
        if (line && /^\d+$/.test(line)) { port = line; break; }
      } catch {}
      if (Date.now() >= deadline) throw failDetail(`timed out after ${STARTUP_TIMEOUT_MS}ms waiting for DevToolsActivePort`);
      await sleep(POLL_INTERVAL_MS);
    }

    let page = null;
    let lastTargetsErr = null;
    while (!page) {
      if (spawnErr || exited) throw failDetail("Chrome terminated before exposing a DevTools page target");
      try {
        const res = await fetch(`http://127.0.0.1:${port}/json`);
        if (res.ok) {
          const targets = await res.json();
          if (Array.isArray(targets)) {
            const found = targets.find(t => t && t.type === "page" && typeof t.webSocketDebuggerUrl === "string" && t.webSocketDebuggerUrl.length > 0);
            if (found) { page = found; break; }
          }
          lastTargetsErr = `no page target yet (got ${Array.isArray(targets) ? targets.length : typeof targets})`;
        } else {
          lastTargetsErr = `HTTP ${res.status}`;
        }
      } catch (err) {
        lastTargetsErr = err?.message || String(err);
      }
      if (Date.now() >= deadline) {
        throw failDetail(`timed out after ${STARTUP_TIMEOUT_MS}ms waiting for DevTools page target (${lastTargetsErr || "no response"})`);
      }
      await sleep(POLL_INTERVAL_MS);
    }

    ws = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      const done = fn => val => {
        clearTimeout(timer);
        ws.onopen = ws.onerror = ws.onclose = null;
        fn(val);
      };
      const timer = setTimeout(() => done(reject)(failDetail("timed out opening DevTools WebSocket")), Math.max(1000, deadline - Date.now()));
      ws.onopen = done(resolve);
      ws.onerror = ev => done(reject)(failDetail(`DevTools WebSocket error (${ev?.message || "unknown"})`));
      ws.onclose = ev => done(reject)(failDetail(`DevTools WebSocket closed during startup (code=${ev?.code})`));
    });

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
    return { ev, send, load, setSel, keys, gridKeys, errors, sleep, close: () => { try { ws.close(); } catch {} chrome.kill(); } };
  } catch (err) {
    try { ws?.close(); } catch {}
    try { chrome.kill(); } catch {}
    throw err;
  }
}
