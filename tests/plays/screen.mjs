// The page in a real browser without a window, for tests/plays/screen.rs. No dependency: node talks
// to the browser over its DevTools socket. One JSON line in, one out.
//   node screen.mjs <browser> <folder for its profile> <page address>
//
// A `vlc://` address must never leave this browser: on a Mac it would open the owner's VLC, over
// whatever is on their screen. So the one line of the page that opens it is replaced before the
// page is run, and if that line is not found, nothing is run at all.
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const [browser, profile, address] = process.argv.slice(2);
const child = spawn(browser, [
  "--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--mute-audio",
  "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--window-size=1300,1000",
  "--disable-features=MediaSessionService,HardwareMediaKeyHandling",
  // Nothing but this machine can be reached: no posters, fonts or scripts from the outside.
  "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost", "about:blank",
], { stdio: ["ignore", "ignore", "pipe"] });
const end = (why) => { if (why) console.error(why); child.kill("SIGKILL"); process.exit(why ? 1 : 0); };
child.on("exit", () => process.exit(1));
// Whoever started this is gone, however it went: so is the browser. The end of the input says so too (below).
for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) process.on(signal, () => end());

const socket = await new Promise((found) => {
  createInterface({ input: child.stderr }).on("line", (l) => {
    const m = l.match(/listening on (ws:\S+)/);
    if (m) found(m[1]);
  });
});
const port = new URL(socket).port;
const tabs = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const ws = new WebSocket(tabs.find((t) => t.type === "page").webSocketDebuggerUrl);
await new Promise((open) => { ws.onopen = open; });

let last = 0;
const waiting = new Map(), faults = [];
const ask = (method, params = {}) => new Promise((done) => {
  waiting.set(++last, done);
  ws.send(JSON.stringify({ id: last, method, params }));
});
const OPENS = 'window.location.href = httpUrl.replace(/^https?:\\/\\//, "vlc://");';
ws.onmessage = async ({ data }) => {
  const m = JSON.parse(data);
  if (m.id) { waiting.get(m.id)?.(m.result ?? { error: m.error }); waiting.delete(m.id); return; }
  if (m.method === "Runtime.exceptionThrown") {
    const e = m.params.exceptionDetails;
    faults.push(e.exception?.description ?? e.text);
  }
  if (m.method === "Fetch.requestPaused") {
    const { requestId, responseHeaders = [], responseStatusCode: responseCode } = m.params;
    if (responseCode >= 300 && responseCode < 400) return ask("Fetch.continueRequest", { requestId });
    const got = await ask("Fetch.getResponseBody", { requestId });
    const page = Buffer.from(got.body ?? "", got.base64Encoded ? "base64" : "utf8").toString();
    const parts = page.split(OPENS);
    if (parts.length !== 2) end("the page no longer opens VLC by the line this test replaces");
    const body = Buffer.from(parts.join('window.__opened.push(httpUrl.replace(/^https?:\\/\\//, "vlc://"));'));
    const keep = responseHeaders.filter((h) => !/^content-(length|encoding)$/i.test(h.name));
    await ask("Fetch.fulfillRequest", { requestId, responseCode, responseHeaders: keep, body: body.toString("base64") });
  }
};
await ask("Runtime.enable");
await ask("Page.enable");
await ask("Page.addScriptToEvaluateOnNewDocument", { source: "window.__opened = [];" });
await ask("Fetch.enable", { patterns: [{ resourceType: "Document", requestStage: "Response" }] });
const went = await ask("Page.navigate", { url: address });
if (went.errorText) end(went.errorText);

const lines = createInterface({ input: process.stdin });
lines.on("line", async (l) => {
  const { js, type } = JSON.parse(l);
  if (type) {   // as a person types: into what has the cursor, then Enter
    await ask("Input.insertText", { text: type });
    for (const t of ["rawKeyDown", "char", "keyUp"])
      await ask("Input.dispatchKeyEvent", { type: t, key: "Enter", code: "Enter", text: "\r", windowsVirtualKeyCode: 13 });
  }
  const r = await ask("Runtime.evaluate", { expression: js, awaitPromise: true, returnByValue: true });
  const threw = r.exceptionDetails && (r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
  console.log(JSON.stringify({ value: r.result?.value ?? null, threw: threw ?? null, faults }));
});
lines.on("close", () => end());
console.log(JSON.stringify({ ready: true }));
