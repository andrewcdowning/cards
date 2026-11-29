// Tries the real thing: turns alerts on in headless Chrome (which subscribes through Google's push service), creates a
// reminder that is already due, and waits for the server's sender to push it back. Needs internet access and a server
// started with CHUCK_PUSH_SECONDS=2 or similar. Debug aid, not part of the test suite:
//   CHUCK_URL=http://127.0.0.1:3103 node e2e/push-probe.mjs
import puppeteer from "puppeteer-core";
import fs from "node:fs";

const URL_ = process.env.CHUCK_URL;
const exe = process.env.CHROME || ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"].find(p => fs.existsSync(p));
const b = await puppeteer.launch({ executablePath: exe, headless: true, args: ["--no-sandbox"] });
const ctx = b.defaultBrowserContext();
await ctx.overridePermissions(URL_, ["notifications"]);
const p = await b.newPage();
p.on("pageerror", e => console.log("pageerror:", e.message));
p.on("console", m => console.log("console:", m.type(), m.text()));
p.on("dialog", async d => { console.log("dialog:", d.message()); await d.accept(); });
await p.goto(URL_ + "/", { waitUntil: "load" });
await new Promise(r => setTimeout(r, 1500));
console.log("button:", await p.$eval("#notify", e => ({ hidden: e.hidden, text: e.textContent, state: e.dataset.state })));
if (await p.$eval("#notify", e => !e.hidden)) {
  await p.click("#notify");
  await p.waitForSelector('#notify[data-state="on"]', { timeout: 40000 }).catch(() => console.log("alerts did not turn on within 40s"));
  console.log("button after click:", await p.$eval("#notify", e => ({ text: e.textContent, state: e.dataset.state })));
}
// a reminder that is already due; the page is on another tab-less state so only the server's sender can deliver it
await p.evaluate(() => fetch("/api/notes", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ body: "probe: call the plumber", remind_at: Math.floor(Date.now() / 1000) - 5 }) }));
// stop the page's own in-tab check from winning the race: it is still open, so give the server's sender the first look
let shown = [];
for (let i = 0; i < 30 && !shown.length; i++) {
  await new Promise(r => setTimeout(r, 1000));
  shown = await p.evaluate(async () => (await (await navigator.serviceWorker.getRegistration()).getNotifications()).map(n => ({ title: n.title, body: n.body, tag: n.tag })));
}
console.log("notifications shown by the service worker:", JSON.stringify(shown));
const notes = await (await fetch(URL_ + "/api/notes")).json();
console.log("card:", JSON.stringify(notes.notes.map(n => ({ body: n.body, done: n.reminder_done }))));
await b.close();
