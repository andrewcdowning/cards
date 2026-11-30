// HTML in notes: rendered through an allowlist, the way an email client shows mail.
// A page module (see crates/chuck-http/src/assets.rs). Imports what it uses; exports what other modules use.
import { el } from "./helpers.js";

/* ---------- HTML in notes ----------
   The note's HTML is parsed into a separate, inert document (DOMParser: nothing in it runs or loads), and a new tree is
   built from it with document.createElement, keeping only the elements in KEEP and copying only the attributes listed in
   ATTRS, checked one by one. Nothing from the parsed document is ever inserted directly, and no HTML string is ever
   assigned to the page. Elements in DROP go with everything inside them; any other element is replaced by its contents.
   Text inside goes through the Markdown inline renderer, so #tags, links and **bold** still work in it.
   Pictures are not shown (an <img> would fetch from another site and can track who reads the note); the page's
   Content-Security-Policy is a second line of defence in case anything here is wrong. */
export const KEEP = new Set([
  "a", "abbr", "b", "blockquote", "br", "caption", "code", "dd", "del", "details", "div", "dl", "dt", "em", "h1", "h2", "h3",
  "h4", "h5", "h6", "hr", "i", "ins", "kbd", "li", "mark", "ol", "p", "pre", "q", "s", "small", "span", "strong", "sub",
  "summary", "sup", "table", "tbody", "td", "tfoot", "th", "thead", "tr", "u", "ul",
]);
export const DROP = new Set([
  "script", "style", "template", "iframe", "frame", "frameset", "object", "embed", "applet", "noscript", "noembed", "svg", "math",
  "head", "title", "meta", "link", "base", "textarea", "select", "option", "input", "button", "form", "img", "picture", "source",
  "video", "audio", "track", "canvas", "map", "area", "portal", "dialog",
]);
const SAFE_URL = /^(https?:|mailto:)/i;
const MAX_DEPTH = 40, MAX_NODES = 5000;
const smallInt = v => /^\d{1,2}$/.test(v) && +v >= 1 && +v <= 20;
// attribute -> check of its value. Anything not listed (style, class, id, on*, src, ...) is never copied.
const ATTRS = {
  a: { href: v => SAFE_URL.test(v.trim()), title: () => true },
  abbr: { title: () => true },
  span: { title: () => true },
  td: { colspan: smallInt, rowspan: smallInt },
  th: { colspan: smallInt, rowspan: smallInt },
  ol: { start: v => /^\d{1,6}$/.test(v) },
  details: { open: () => true },
};
const TAG_NAMES = [...KEEP, ...DROP].join("|");
/** True when the text holds at least one tag this renderer knows about (so "a < b" or "<3" stay plain text). */
export const hasHtml = text => new RegExp(`</?(${TAG_NAMES})(\\s[^<>]*)?/?>`, "i").test(text);
/** A line that starts a block of HTML, such as a table or a list, which may span blank lines. */
const BLOCK_START = /^\s*<(table|ul|ol|dl|div|blockquote|pre|details|p|h[1-6])(\s[^<>]*)?>/i;

// Event handler attributes are renamed before parsing. This is not what keeps them from running (the rebuild below never
// copies them, and the page policy refuses them): it only stops the browser from reporting each one it parses as a
// policy violation in the console.
const quiet = source => source.replace(/<[a-z][^>]*>/gi, tag => tag.replace(/(\s|\/)on([a-z]+\s*=)/gi, "$1data-was-on$2"));

/** Renders an HTML snippet as safe nodes. `inline(text, inLink)` renders the text between tags. */
export function renderHtml(source, inline) {
  const doc = new DOMParser().parseFromString(`<!doctype html><body>${quiet(source)}`, "text/html");
  let count = 0;
  const build = (node, depth, inLink, out) => {
    for (const child of node.childNodes) {
      if (++count > MAX_NODES) return;
      if (child.nodeType === Node.TEXT_NODE) {
        if (child.data) out.append(inline(child.data, inLink));
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;   // comments, processing instructions
      const tag = child.localName;
      if (child.namespaceURI !== "http://www.w3.org/1999/xhtml" || DROP.has(tag)) continue;
      if (!KEEP.has(tag) || depth >= MAX_DEPTH) { build(child, depth, inLink, out); continue; }   // unwrap
      if (tag === "a" && inLink) { build(child, depth, inLink, out); continue; }                 // no links in links
      const made = document.createElement(tag);
      for (const [name, ok] of Object.entries(ATTRS[tag] || {})) {
        const v = child.getAttribute(name);
        if (v !== null && ok(v)) made.setAttribute(name, v);
      }
      if (tag === "a") {
        if (!made.hasAttribute("href")) { build(child, depth, inLink, out); continue; }   // a link with no safe target is just text
        made.target = "_blank";
        made.rel = "noopener noreferrer nofollow";
      }
      build(child, depth + 1, inLink || tag === "a", made);
      out.append(made);
    }
  };
  const frag = document.createDocumentFragment();
  build(doc.body, 0, false, frag);
  return frag;
}

/** For the Markdown block renderer: if `lines[i]` starts an HTML block, the index after it ends (blank lines included). */
export function htmlBlockEnd(lines, i) {
  const m = BLOCK_START.exec(lines[i]);
  if (!m) return -1;
  const tag = m[1].toLowerCase();
  const open = new RegExp(`<${tag}(\\s[^<>]*)?>`, "gi"), close = new RegExp(`</${tag}\\s*>`, "gi");
  let depth = 0;
  for (let j = i; j < lines.length && j < i + 500; j++) {
    depth += (lines[j].match(open) || []).length - (lines[j].match(close) || []).length;
    if (depth <= 0) return j + 1;
  }
  return Math.min(lines.length, i + 500);   // never closed: the rest of the note (the parser closes it)
}

export const htmlBlockEl = (html, inline) => el("div", { className: "md-html" }, renderHtml(html, inline));
