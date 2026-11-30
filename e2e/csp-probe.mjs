// Reports which element and code caused each Content-Security-Policy violation on the page. Debug aid:
//   CHUCK_URL=... node e2e/csp-probe.mjs
import puppeteer from "puppeteer-core";
import fs from "node:fs";
const exe = process.env.CHROME || ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"].find(p => fs.existsSync(p));
const b = await puppeteer.launch({ executablePath: exe, headless: true, args: ["--no-sandbox"] });
const p = await b.newPage();
await p.evaluateOnNewDocument(() => {
  document.addEventListener("securitypolicyviolation", e => {
    console.log("VIOLATION " + JSON.stringify({ directive: e.violatedDirective, source: e.sourceFile, line: e.lineNumber, col: e.columnNumber, sample: e.sample, target: e.target && e.target.outerHTML ? e.target.outerHTML.slice(0, 160) : String(e.target) }));
  }, true);
});
p.on("console", m => console.log("console:", m.type(), m.text().slice(0, 300)));
await p.goto(process.env.CHUCK_URL + "/", { waitUntil: "load" });
await new Promise(r => setTimeout(r, 2000));
await b.close();
