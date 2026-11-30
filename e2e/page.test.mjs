// Click-through tests for the Chuck page, driven through headless Chrome. Run by `cargo test --test browser`
// (which starts a server and sets CHUCK_URL), or by hand: CHUCK_URL=http://127.0.0.1:3000 node --test e2e/
//
// Every test starts from an empty account and fails on any script error or console error, so a broken script
// (a missing global, a bad import) shows up here even when the feature under test happens to work.

import { test, before, after, beforeEach, afterEach } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import puppeteer from "puppeteer-core";

const URL_ = process.env.CHUCK_URL;
assert.ok(URL_, "CHUCK_URL is not set");

function chromePath() {
  const candidates = [
    process.env.CHROME,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  const found = candidates.find(p => fs.existsSync(p));
  assert.ok(found, "no Chrome found; set CHROME to its path");
  return found;
}

let browser, page, problems;

before(async () => {
  browser = await puppeteer.launch({ executablePath: chromePath(), headless: true, args: ["--no-sandbox", "--disable-gpu"] });
});
after(async () => { await browser?.close(); });

const api = async (path, init) => {
  const r = await fetch(URL_ + path, { ...init, headers: { "content-type": "application/json" } });
  if (!r.ok && r.status !== 204) throw new Error(`${path}: ${r.status}`);
  return r.status === 204 ? null : r.json();
};
const clearAll = async () => {
  for (;;) {
    const { notes, next } = await api("/api/notes?limit=200");
    for (const n of notes) await api("/api/notes/" + n.id, { method: "DELETE" });
    if (!next && !notes.length) return;
    if (!next) return;
  }
};
const addNote = body => api("/api/notes", { method: "POST", body: JSON.stringify({ body }) });

beforeEach(async () => {
  await clearAll();
  page = await browser.newPage();
  await page.setViewport({ width: 1200, height: 900 });
  problems = [];
  page.on("pageerror", e => problems.push("pageerror: " + e.message));
  page.on("console", m => { if (m.type() === "error" && !m.text().startsWith("Failed to load resource")) problems.push("console: " + m.text()); });
  // a failed request is a problem unless it is the browser asking for a favicon
  page.on("response", r => { if (r.status() >= 400 && !r.url().endsWith("/favicon.ico")) problems.push(`${r.status()} ${r.url()}`); });
  page.on("dialog", d => d.accept());
  await page.evaluateOnNewDocument(() => localStorage.setItem("chuck-view", "feed"));
});
afterEach(async () => {
  await page.close();
  assert.deepEqual(problems, [], "the page reported errors");
});

// Loaded means the first feed request has been drawn: either cards or the "Nothing here yet" line.
const settle = () => page.waitForFunction(() => document.querySelector("#out")?.children.length > 0, { timeout: 15000 });
const open = async () => { await page.goto(URL_ + "/", { waitUntil: "load" }); await settle(); };
const reopen = async () => { await page.reload({ waitUntil: "load" }); await settle(); };
const bodies = () => page.$$eval("#out > .note .body", els => els.map(e => e.innerText.trim()));
const cardIds = () => page.$$eval("#out > .note", els => els.map(e => e.dataset.id));
const waitCards = n => page.waitForFunction(n => document.querySelectorAll("#out > .note").length === n, {}, n);
const compose = async text => {
  await page.click("#composer textarea");
  await page.type("#composer textarea", text);
  await page.click("#composer .btn.primary");
};
const clickText = async (selector, text) => {
  const h = await page.evaluateHandle((s, t) => [...document.querySelectorAll(s)].find(e => e.textContent.trim().startsWith(t)), selector, text);
  assert.ok(h.asElement(), `no ${selector} with text ${text}`);
  await h.asElement().click();
};

test("the page loads with no errors and an empty feed", async () => {
  await open();
  assert.equal(await page.title(), "Chuck");
  assert.match(await page.$eval("#out", e => e.textContent), /Nothing here yet/);
  assert.ok(await page.$("#composer textarea"));
});

test("a note can be written, shows its tag, and survives a reload", async () => {
  await open();
  await compose("Call the plumber #home");
  await waitCards(1);
  assert.deepEqual(await bodies(), ["Call the plumber #home"]);
  assert.ok(await page.$eval("#out .tag", e => e.textContent.includes("#home")));
  assert.match(await page.$eval("#tags", e => e.innerText), /#home/);
  await reopen();
  assert.deepEqual(await bodies(), ["Call the plumber #home"]);
});

test("a note can be edited and deleted", async () => {
  await addNote("first draft");
  await open();
  await clickText("#out .acts button", "Edit");
  await page.$eval("#out textarea", t => { t.value = ""; });
  await page.type("#out textarea", "second draft");
  await clickText("#out .btn.primary", "Save");
  await page.waitForFunction(() => document.querySelector("#out .body")?.innerText.includes("second draft"));
  await clickText("#out .acts button", "Delete");
  await page.waitForFunction(() => !document.querySelector("#out > .note"));
  assert.match(await page.$eval("#out", e => e.textContent), /Nothing here yet/);
});

test("a todo card ticks items, shows progress, and keeps them after a reload", async () => {
  await open();
  await clickText("#modes button", "Todo");
  await page.waitForSelector("#composer input");
  await page.type("#composer input", "Groceries");
  await page.type("#composer textarea", "milk\neggs");
  await page.click("#composer .btn.primary");
  await waitCards(1);
  assert.equal((await page.$$("#out .box")).length, 2);
  assert.match(await page.$eval("#out .progress", e => e.innerText), /0\/2/);
  await (await page.$("#out .box")).click();
  await page.waitForFunction(() => /1\/2/.test(document.querySelector("#out .progress")?.innerText || ""));
  await reopen();
  assert.match(await page.$eval("#out .progress", e => e.innerText), /1\/2/);
});

test("search narrows the feed and clearing it brings everything back", async () => {
  await addNote("apples and pears");
  await addNote("tax return");
  await open();
  await waitCards(2);
  await page.type("#q", "tax");
  await page.waitForFunction(() => document.querySelectorAll("#out > .note").length === 1);
  assert.deepEqual(await bodies(), ["tax return"]);
  await page.$eval("#q", e => { e.value = ""; e.dispatchEvent(new Event("input")); });
  await waitCards(2);
});

test("clicking a tag filters the feed", async () => {
  await addNote("one #red");
  await addNote("two #blue");
  await open();
  await waitCards(2);
  await clickText("#tags .pill", "#red");
  await page.waitForFunction(() => document.querySelectorAll("#out > .note").length === 1);
  assert.deepEqual(await bodies(), ["one #red"]);
});

test("a reminder card is created from words and listed under Reminders", async () => {
  await open();
  await clickText("#modes button", "Reminder");
  await compose("remind me tomorrow at 3pm to call Bob");
  await waitCards(1);
  assert.ok(await page.$("#out .rem-chip"));
  assert.match(await page.$eval("#tags", e => e.innerText), /Reminders\s*1/);
  await clickText("#tags .pill", "🔔 Reminders");
  await waitCards(1);
});

test("Load more follows the cursor: 60 cards arrive as 50 and then 10, in order", async () => {
  for (let i = 1; i <= 60; i++) await addNote("card " + String(i).padStart(2, "0"));
  await open();
  await waitCards(50);
  assert.equal((await bodies())[0], "card 60");
  await page.click("#more");
  await waitCards(60);
  const all = await bodies();
  assert.equal(new Set(all).size, 60, "no repeats");
  assert.equal(all[59], "card 01");
  assert.equal(await page.$eval("#more", e => e.hidden), true);
});

test("dragging a card by its grip reorders it, and the order survives a reload", async () => {
  for (const t of ["a-first", "b-second", "c-third"]) await addNote(t);   // shown newest first: c, b, a
  await open();
  await waitCards(3);
  assert.deepEqual(await bodies(), ["c-third", "b-second", "a-first"]);
  const grip = await (await page.$("#out > .note:last-child .grip")).boundingBox();
  const top = await (await page.$("#out > .note:first-child")).boundingBox();
  await page.mouse.move(grip.x + grip.width / 2, grip.y + grip.height / 2);
  await page.mouse.down();
  await page.mouse.move(grip.x + 20, grip.y - 30, { steps: 5 });
  await page.mouse.move(grip.x + 20, top.y + 5, { steps: 15 });
  await page.mouse.up();
  await page.waitForFunction(() => !document.querySelector(".note.dragging, .note.placeholder"));
  assert.deepEqual(await bodies(), ["a-first", "c-third", "b-second"]);
  await new Promise(r => setTimeout(r, 400));   // the move is saved in the background
  await reopen();
  assert.deepEqual(await bodies(), ["a-first", "c-third", "b-second"]);
});

test("a card can be moved with the keyboard, and Escape puts it back", async () => {
  for (const t of ["a-first", "b-second", "c-third"]) await addNote(t);
  await open();
  await waitCards(3);
  await page.focus("#out > .note:first-child .grip");
  await page.keyboard.press("Space");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Escape");
  assert.deepEqual(await bodies(), ["c-third", "b-second", "a-first"], "cancelled move changes nothing");
  await page.focus("#out > .note:first-child .grip");
  await page.keyboard.press("Space");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Space");
  assert.deepEqual(await bodies(), ["b-second", "c-third", "a-first"]);
  await new Promise(r => setTimeout(r, 400));
  await reopen();
  assert.deepEqual(await bodies(), ["b-second", "c-third", "a-first"]);
});

test("the board view lays cards out in a grid, and theme and view choices are remembered", async () => {
  await addNote("x");
  await addNote("y");
  await open();
  await clickText("#views button", "Board");
  await page.waitForFunction(() => document.querySelector("#out")?.classList.contains("grid"));
  await clickText("#themes button", "Light");
  assert.equal(await page.evaluate(() => document.documentElement.dataset.theme), "light");
  assert.equal(await page.evaluate(() => localStorage.getItem("chuck-theme")), "light");
  assert.equal(await page.evaluate(() => localStorage.getItem("chuck-view")), "board");
});

test("auto-tag rules can be added and applied to existing notes", async () => {
  await addNote("renew the passport");
  await open();
  await page.click("#rules summary");
  await page.type("#rule-kw", "passport");
  await page.type("#rule-tag", "travel");
  await page.click("#rule-add");
  await page.waitForFunction(() => document.querySelector("#rulelist")?.innerText.includes("travel"));
  await page.click("#rule-apply");
  await page.waitForFunction(() => document.querySelector("#tags")?.innerText.includes("#travel"));
});

test("the account panel shows who is signed in", async () => {
  await open();
  await page.click("#acct summary");
  await page.waitForFunction(() => document.querySelector("#acct-who")?.innerText.trim().length > 0);
});

test("a due reminder raises an alert toast while the page is open", async () => {
  await api("/api/notes", { method: "POST", body: JSON.stringify({ body: "stand up and stretch", remind_at: Math.floor(Date.now() / 1000) - 60 }) });
  await open();
  await page.waitForFunction(() => document.querySelector("#toasts .toast")?.innerText.includes("stand up and stretch"));
  await clickText("#toasts .toast button", "OK");
  await page.waitForFunction(() => !document.querySelector("#toasts .toast"));
});

test("a picture can be attached to a new card and opened full size", async () => {
  const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEUlEQVR4nGM4YWODFTEMLQkAZZlQAVIPr1MAAAAASUVORK5CYII=", "base64");
  const file = `${process.env.TMPDIR || "/tmp"}/chuck-e2e-${process.pid}.png`;
  fs.writeFileSync(file, png);
  try {
    await open();
    const input = await page.$("input[type=file]");
    await input.uploadFile(file);
    await page.waitForSelector("#tray *");
    await page.click("#composer textarea");
    await page.type("#composer textarea", "with a picture");
    await page.waitForFunction(() => !/Still preparing/.test(document.querySelector("#composer .err")?.textContent || ""));
    await page.click("#composer .btn.primary");
    await page.waitForSelector("#out > .note .media img", { timeout: 15000 });
    await page.click("#out > .note .media img");
    await page.waitForSelector(".lightbox");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.querySelector(".lightbox"));
  } finally {
    fs.rmSync(file, { force: true });
  }
});

test("the page registers its service worker and offers to turn alerts on", async () => {
  await open();
  await page.waitForSelector('#notify[data-state="off"]', { timeout: 15000 });
  assert.equal(await page.$eval("#notify", e => e.textContent), "Enable alerts");
  assert.equal(await page.evaluate(async () => (await navigator.serviceWorker.getRegistration())?.scope), URL_ + "/");
  const r = await fetch(URL_ + "/sw.js");
  assert.match(r.headers.get("content-type"), /javascript/);
  assert.match(await r.text(), /showNotification/);
});

/** Uploads a file through the API onto a new card, as the page's own upload does. */
async function cardWithFile(body, name, bytes) {
  const card = await api("/api/notes?media=true", { method: "POST", body: JSON.stringify({ body }) });
  const r = await fetch(`${URL_}/api/notes/${card.id}/attachments?name=${encodeURIComponent(name)}`, { method: "POST", body: bytes });
  assert.equal(r.status, 201, await r.text());
  return card;
}

const SMALL_PDF = "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n" +
  "3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n" +
  "4 0 obj << /Length 40 >> stream\nBT /F1 24 Tf 40 100 Td (Hello PDF) Tj ET\nendstream endobj\n" +
  "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n";

test("a PDF on a card is shown in the browser's viewer, with Open and Download", async () => {
  await cardWithFile("the report", "report.pdf", SMALL_PDF);
  await open();
  await page.waitForSelector("#out .doc iframe.doc-pdf");
  assert.equal(await page.$eval("#out .doc-name", e => e.textContent), "report.pdf");
  const src = await page.$eval("#out .doc iframe", e => e.src);
  const r = await fetch(src);
  assert.equal(r.headers.get("content-type"), "application/pdf");
  assert.deepEqual(await page.$$eval("#out .doc-act", as => as.map(a => a.textContent)), ["Open", "Download"]);
  assert.equal(await page.$eval("#out .doc-act[download]", a => a.getAttribute("download")), "report.pdf");
});

test("text files are previewed: Markdown rendered safely, CSV as a table, code as text", async () => {
  await cardWithFile("md", "plan.md", "# Plan\n\n- **first** step\n- <img src=x onerror=alert(1)>\n");
  await cardWithFile("csv", "list.csv", 'item,qty\nmilk,2\n"eggs, large",12\n');
  const code = Array.from({ length: 40 }, (_, i) => `let x${i} = ${i};`).join("\n");
  await cardWithFile("code", "main.rs", code);
  await open();
  await page.waitForFunction(() => document.querySelectorAll("#out .doc-body").length === 3 && ![...document.querySelectorAll("#out .doc-body")].some(b => b.textContent === "Loading…"));
  // Markdown: the bold is rendered; HTML in it goes through the same allowlist as notes, which drops images
  assert.ok(await page.$("#out .doc-md strong"));
  assert.equal(await page.$("#out .doc-md img"), null, "no image element was made from the file's HTML");
  assert.equal(await page.$eval("#out .doc-md", e => e.textContent).then(t => t.includes("onerror")), false, "the HTML image is dropped, not shown or run");
  // CSV: a table, with the quoted comma kept in one cell
  assert.deepEqual(await page.$$eval("#out .doc-table th", t => t.map(x => x.textContent)), ["item", "qty"]);
  assert.deepEqual(await page.$$eval("#out .doc-table tbody tr:last-child td", t => t.map(x => x.textContent)), ["eggs, large", "12"]);
  // code: the first lines, and a button for the rest
  assert.equal((await page.$eval("#out .doc-pre", e => e.textContent)).split("\n").length, 14);
  await clickText("#out .doc .linkbtn", "Show all 40 lines");
  await page.waitForFunction(() => document.querySelector("#out .doc-pre").textContent.split("\n").length === 40);
});

test("a document can be attached from the composer", async () => {
  const file = `${process.env.TMPDIR || "/tmp"}/chuck-e2e-${process.pid}.csv`;
  fs.writeFileSync(file, "a,b\n1,2\n");
  try {
    await open();
    await (await page.$("input[type=file]")).uploadFile(file);
    await page.waitForFunction(() => document.querySelector("#tray .doc-tile")?.textContent.includes(".csv"));
    await page.type("#composer textarea", "numbers");
    await page.click("#composer .btn.primary");
    await page.waitForSelector("#out .doc-table", { timeout: 15000 });
  } finally {
    fs.rmSync(file, { force: true });
  }
});

test("a link on a card gets a preview with the site, title, description and picture", async () => {
  const http = await import("node:http");
  const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==", "base64");
  const site = http.createServer((req, res) => {
    if (req.url === "/post") {
      res.writeHead(200, { "content-type": "text/html" });
      res.end('<html><head><meta property="og:site_name" content="Fake Times"><meta property="og:title" content="Ten things about <Rust>">' +
        '<meta property="og:description" content="A long read"><meta property="og:image" content="/pic.png"></head></html>');
    } else if (req.url === "/pic.png") {
      res.writeHead(200, { "content-type": "image/png" });
      res.end(png);
    } else { res.writeHead(404); res.end(); }
  });
  await new Promise(r => site.listen(0, "127.0.0.1", r));
  const url = `http://127.0.0.1:${site.address().port}/post`;
  try {
    await addNote(`worth reading ${url}`);
    await open();
    await page.waitForSelector("#out .unfurl:not(.loading)", { timeout: 15000 });
    assert.equal(await page.$eval("#out .unfurl-site", e => e.textContent), "Fake Times");
    assert.equal(await page.$eval("#out .unfurl-title", e => e.textContent), "Ten things about <Rust>", "markup in the title is text");
    assert.equal(await page.$eval("#out .unfurl-title", e => e.href), url);
    assert.equal(await page.$eval("#out .unfurl-desc", e => e.textContent), "A long read");
    const src = await page.$eval("#out .unfurl-img img", e => e.getAttribute("src"));
    assert.match(src, /^\/api\/links\/[0-9a-f]{32}\/image\?v=/, "the picture comes from this server, not the linked site");
    await page.waitForFunction(() => document.querySelector("#out .unfurl-img img").complete && document.querySelector("#out .unfurl-img img").naturalWidth === 1);
  } finally {
    site.close();
  }
});

test("a link to a page with nothing to show stays a plain link", async () => {
  await addNote("see http://127.0.0.1:9/nothing-listens-here");
  await open();
  await page.waitForFunction(() => document.querySelector("#out .unfurls") && !document.querySelector("#out .unfurl"), { timeout: 15000 });
  assert.ok(await page.$("#out .body a[href^='http://127.0.0.1:9/']"));
});

test("HTML in a note renders formatting, lists, tables and links", async () => {
  await addNote('<h2>Trip</h2><p>Pack <b>boots</b>, <i>map</i> and <mark>tickets</mark> #travel</p>' +
    '<ul><li>day <u>one</u></li><li>day two</li></ul>' +
    '<table style="color:red" class="x"><tr><th colspan="2">Costs</th></tr><tr><td>train</td><td>40</td></tr></table>' +
    '<a href="https://example.com/guide" onclick="window.__x=1">guide</a>');
  await open();
  await waitCards(1);
  const body = "#out .body";
  assert.equal(await page.$eval(`${body} h2`, e => e.textContent), "Trip");
  assert.equal(await page.$eval(`${body} b`, e => e.textContent), "boots");
  assert.ok(await page.$(`${body} mark`));
  assert.deepEqual(await page.$$eval(`${body} li`, l => l.map(x => x.textContent)), ["day one", "day two"]);
  assert.equal(await page.$eval(`${body} th`, e => e.getAttribute("colspan")), "2", "colspan is kept");
  assert.equal(await page.$eval(`${body} table`, e => e.getAttribute("style") ?? e.getAttribute("class")), null, "style and class are not");
  assert.ok(await page.$(`${body} .tag`), "a #tag inside HTML is still a tag");
  const a = await page.$eval(`${body} a[href^="https://example.com"]`, e => ({ target: e.target, rel: e.rel, onclick: e.getAttribute("onclick") }));
  assert.deepEqual(a, { target: "_blank", rel: "noopener noreferrer nofollow", onclick: null });
});

test("HTML in a note cannot run anything, load anything, or style the page", async () => {
  // each tries to set window.__x; none may manage it
  const attacks = [
    '<img src=x onerror="window.__x=1">',
    '<svg><script>window.__x=1</script></svg>',
    '<svg onload="window.__x=1"></svg>',
    '<script>window.__x=1</script>',
    '<iframe srcdoc="<script>parent.__x=1</script>"></iframe>',
    '<a id=js href="javascript:window.__x=1">click me</a>',
    '<a id=js2 href=" javascript:window.__x=1">spaced</a>',
    '<a id=data href="data:text/html,<script>alert(1)</script>">data</a>',
    '<details open ontoggle="window.__x=1"><summary>s</summary>x</details>',
    '<div onmouseover="window.__x=1" style="position:fixed;inset:0">cover</div>',
    '<style>body{display:none}</style>',
    '<object data="javascript:window.__x=1"></object><embed src="javascript:window.__x=1">',
    '<math><mtext><table><mglyph><style><img src=x onerror="window.__x=1">',
    '<noscript><p title="</noscript><img src=x onerror=window.__x=1>"></noscript>',
    '<form action="javascript:window.__x=1"><button id=fb>go</button></form>',
    '<base href="https://evil.example/">',
    '<meta http-equiv="refresh" content="0;url=javascript:window.__x=1">',
    '<p><b><i><u><s>'.repeat(200) + 'deep',
  ];
  for (const a of attacks) await addNote(a);
  await open();
  await waitCards(attacks.length);
  await new Promise(r => setTimeout(r, 300));
  // click and hover what could have been made clickable
  for (const sel of ["#out #js", "#out #js2", "#out #data", "#out #fb", "#out [onmouseover]"]) {
    const h = await page.$(sel);
    if (h) await h.click().catch(() => {});
  }
  await page.mouse.move(400, 400);
  await new Promise(r => setTimeout(r, 300));
  assert.equal(await page.evaluate(() => window.__x), undefined, "nothing ran");
  const bad = await page.$$eval("#out .body *", els => els.filter(e =>
    ["script", "style", "iframe", "object", "embed", "img", "svg", "math", "form", "button", "base", "meta", "noscript"].includes(e.localName) ||
    [...e.attributes].some(at => /^on/i.test(at.name) || at.name === "style" || at.name === "srcdoc") ||
    (e.localName === "a" && e.closest(".body") && !/^(https?:|mailto:)/i.test(e.getAttribute("href") || ""))).map(e => e.outerHTML.slice(0, 80)));
  assert.deepEqual(bad, [], "no dangerous element or attribute was made");
  // A handler hidden where the renaming does not reach (inside a quoted value) is still parsed, and the browser reports
  // refusing it. That refusal is the page policy working, not a fault.
  problems = problems.filter(p => !/Content Security Policy/i.test(p));
  assert.notEqual(await page.evaluate(() => getComputedStyle(document.body).display), "none", "the page's own style is untouched");
  assert.equal(await page.evaluate(() => document.baseURI), URL_ + "/", "no <base> took effect");
  // the deep one rendered (cut at a safe depth) rather than hanging the page
  assert.match(await page.$eval("#out", e => e.textContent), /deep/);
});

test("the page is served with a policy that blocks inline scripts", async () => {
  const r = await fetch(URL_ + "/");
  const csp = r.headers.get("content-security-policy") || "";
  assert.match(csp, /script-src 'self' 'sha256-/);
  assert.match(csp, /object-src 'none'/);
  await open();
  // an inline handler added by anything would be refused by the browser
  const ran = await page.evaluate(() => new Promise(res => {
    window.__y = 0;
    const d = document.createElement("div");
    d.setAttribute("onclick", "window.__y=1");
    document.body.append(d);
    d.click();
    setTimeout(() => res(window.__y), 50);
  }));
  assert.equal(ran, 0);
  // the browser reports the refusal as a console error, which is the point of this test, not a problem with the page
  problems = problems.filter(p => !/Content Security Policy|inline event handler/i.test(p));
});
