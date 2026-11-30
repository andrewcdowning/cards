// Documents on cards: PDFs shown in the browser's own viewer, text files (Markdown, CSV, code) previewed inline.
// A page module (see crates/chuck-http/src/assets.rs). Imports what it uses; exports what other modules use.
import { el } from "./helpers.js";
import { mediaUrl } from "./media.js";
import { renderMarkdown } from "./cards.js";

/* ---------- documents ----------
   The server serves every text file as text/plain and every file with a "run nothing" policy, so nothing here can make
   the browser interpret a file. Text is put on the page with textContent (Markdown through the same safe renderer as
   card text), never as HTML. */
const PREVIEW_BYTES = 16 * 1024;
const PREVIEW_LINES = 14, TABLE_ROWS = 20;

export const isDoc = a => a.mime === "application/pdf" || isTextMime(a.mime);
const isTextMime = m => /^text\//.test(m) || m === "application/json";
export const docIcon = a => a.mime === "application/pdf" ? "📄" : a.mime === "text/csv" || a.mime === "text/tab-separated-values" ? "📊" : "📝";

export function fmtBytes(n) {
  if (n < 1024) return n + " B";
  if (n < 1024 * 1024) return Math.round(n / 1024) + " KB";
  return (n / 1024 / 1024).toFixed(1) + " MB";
}

/** Splits CSV (or TSV) text into rows, with quoted fields. Enough for previewing; not a full parser. */
export function parseDelimited(text, sep) {
  const rows = [];
  let row = [], field = "", quoted = false;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (quoted) {
      if (c === '"' && text[i + 1] === '"') { field += '"'; i++; }
      else if (c === '"') quoted = false;
      else field += c;
    } else if (c === '"' && field === "") quoted = true;
    else if (c === sep) { row.push(field); field = ""; }
    else if (c === "\n" || c === "\r") {
      if (c === "\r" && text[i + 1] === "\n") i++;
      row.push(field); rows.push(row); row = []; field = "";
    } else field += c;
  }
  if (field !== "" || row.length) { row.push(field); rows.push(row); }
  return rows;
}

function table(rows, more) {
  const [head, ...body] = rows;
  const t = el("table", { className: "doc-table" });
  if (head) t.append(el("thead", {}, el("tr", {}, ...head.map(h => el("th", { textContent: h })))));
  const tb = el("tbody");
  body.slice(0, TABLE_ROWS).forEach(r => tb.append(el("tr", {}, ...r.map(v => el("td", { textContent: v })))));
  t.append(tb);
  const wrap = el("div", { className: "doc-scroll" }, t);
  if (more || body.length > TABLE_ROWS) wrap.append(el("div", { className: "hint", textContent: "Showing the first rows. Open the file to see all of it." }));
  return wrap;
}

// The first part of a text file, or all of it. A range request keeps long files cheap to preview.
async function fetchText(a, all) {
  const r = await fetch(mediaUrl(a, false), all ? {} : { headers: { range: `bytes=0-${PREVIEW_BYTES - 1}` } });
  if (!r.ok) throw new Error(r.statusText || "could not load the file");
  let text = await r.text();
  const cut = !all && a.bytes > PREVIEW_BYTES;
  if (cut) text = text.slice(0, text.lastIndexOf("\n") > 0 ? text.lastIndexOf("\n") : text.length);   // never half a line
  return { text, cut };
}

function textPreview(a) {
  const box = el("div", { className: "doc-body", textContent: "Loading…" });
  const show = async all => {
    try {
      const { text, cut } = await fetchText(a, all);
      const parts = [];
      if (a.mime === "text/csv" || a.mime === "text/tab-separated-values") {
        parts.push(table(parseDelimited(text, a.mime === "text/csv" ? "," : "\t"), cut));
      } else if (a.mime === "text/markdown") {
        parts.push(el("div", { className: "doc-md" }, renderMarkdown(text)));
      } else {
        let shown = text;
        if (a.mime === "application/json" && !cut) { try { shown = JSON.stringify(JSON.parse(text), null, 2); } catch {} }
        const lines = shown.split("\n");
        const pre = el("pre", { className: "doc-pre", textContent: all ? shown : lines.slice(0, PREVIEW_LINES).join("\n") });
        parts.push(pre);
        if (!all && (cut || lines.length > PREVIEW_LINES)) {
          parts.push(el("button", { className: "linkbtn", type: "button", textContent: cut ? `Show all (${fmtBytes(a.bytes)})` : `Show all ${lines.length} lines`, onclick: () => show(true) }));
        }
      }
      box.replaceChildren(...parts);
    } catch (e) {
      box.replaceChildren(el("div", { className: "err", textContent: "Couldn't show this file: " + e.message }));
    }
  };
  // load when it comes into view, so a long feed does not fetch every file at once
  const seen = new IntersectionObserver(es => { if (es.some(e => e.isIntersecting)) { seen.disconnect(); show(false); } });
  seen.observe(box);
  return box;
}

function pdfPreview(a, compact) {
  // The browser's own PDF viewer, in a frame. The file is served under a policy that lets nothing in it run.
  return el("iframe", { className: "doc-pdf" + (compact ? " compact" : ""), src: mediaUrl(a, false) + "#navpanes=0&view=FitH", title: a.name || "PDF", loading: "lazy" });
}

/** A document on a card: a header with its name, size, Open and Download, then a preview. */
export function docEl(a, compact) {
  const url = mediaUrl(a, false);
  const head = el("div", { className: "doc-head" },
    el("span", { className: "doc-icon", textContent: docIcon(a) }),
    el("span", { className: "doc-name", textContent: a.name || "file", title: a.name || "" }),
    el("span", { className: "doc-size", textContent: fmtBytes(a.bytes) }),
    el("a", { className: "doc-act", href: url, target: "_blank", rel: "noopener", textContent: "Open" }),
    el("a", { className: "doc-act", href: url, download: a.name || "file", textContent: "Download" }));
  const preview = a.mime === "application/pdf" ? pdfPreview(a, compact) : textPreview(a);
  return el("div", { className: "doc" }, head, preview);
}
