// Prints every script error, console message and failed request while the page loads. Debug aid: CARDS_URL=... node e2e/probe.mjs
import puppeteer from "puppeteer-core";
import fs from "node:fs";
const exe = process.env.CHROME || ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"].find(p => fs.existsSync(p));
const b = await puppeteer.launch({ executablePath: exe, headless: true, args: ["--no-sandbox"] });
const p = await b.newPage();
p.on("pageerror", e => console.log("pageerror:", e.message));
p.on("console", m => console.log("console:", m.type(), m.text()));
p.on("response", r => { if (r.status() >= 400) console.log(r.status(), r.url()); });
await p.goto(process.env.CARDS_URL + "/", { waitUntil: "load" });
await new Promise(r => setTimeout(r, 1500));
await b.close();
