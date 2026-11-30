// Screenshot of the page, for checking layout by eye. Debug aid: CHUCK_URL=... node e2e/shot.mjs out.png [width] [height]
import puppeteer from "puppeteer-core";
import fs from "node:fs";
const exe = process.env.CHROME || ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"].find(p => fs.existsSync(p));
const [out, w = "1200", h = "1400"] = process.argv.slice(2);
const b = await puppeteer.launch({ executablePath: exe, headless: true, args: ["--no-sandbox"] });
const p = await b.newPage();
await p.setViewport({ width: +w, height: +h });
await p.goto(process.env.CHUCK_URL + "/", { waitUntil: "load" });
await new Promise(r => setTimeout(r, 2500));
await p.screenshot({ path: out });
await b.close();
