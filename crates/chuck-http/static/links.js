// Link previews: a small card under each link on a note, with the page's site, title, description and picture.
// A page module (see crates/chuck-http/src/assets.rs). Imports what it uses; exports what other modules use.
import { el } from "./helpers.js";

/* ---------- link previews ----------
   The server fetches each linked page once and keeps what it found, including the picture, which it serves itself, so
   this page never loads anything from the linked site. Text goes in with textContent only. When the server has
   previews turned off (404), they are not asked for again until the page is reloaded. */
const MAX_PER_CARD = 3;
const URL_IN_TEXT = /\[[^\]\n]+\]\((https?:\/\/[^)\s]+)\)|(https?:\/\/[^\s<>()]*[^\s<>().,;:!?'"])/gi;
let enabled = true;
const pending = new Map();   // url -> promise, so the same link on several cards is asked for once per page load

/** The links in a card's text, in order, without repeats: [text](url) targets and bare addresses. Code is skipped. */
export function linksIn(body) {
  const text = body.replace(/```[\s\S]*?```/g, "").replace(/`[^`\n]*`/g, "");
  const out = [];
  for (const m of text.matchAll(URL_IN_TEXT)) {
    const u = (m[1] || m[2]).split("#")[0];
    if (!out.includes(u)) out.push(u);
    if (out.length === MAX_PER_CARD) break;
  }
  return out;
}

function fetchPreview(url) {
  if (!pending.has(url)) {
    pending.set(url, fetch("/api/links/preview?url=" + encodeURIComponent(url)).then(async r => {
      if (r.status === 404) { enabled = false; return null; }
      return r.ok ? r.json() : null;
    }).catch(() => null));
  }
  return pending.get(url);
}

/** One preview: wide pictures go under the text, small or square ones beside it. */
export function unfurlEl(p) {
  const wide = p.image && p.image_width >= 400 && p.image_width / Math.max(1, p.image_height) >= 1.3;
  const text = el("div", { className: "unfurl-text" });
  if (p.site) text.append(el("div", { className: "unfurl-site", textContent: p.site }));
  const title = el("a", { className: "unfurl-title", href: p.url, target: "_blank", rel: "noopener noreferrer nofollow", textContent: p.title || p.url });
  text.append(title);
  if (p.description) text.append(el("div", { className: "unfurl-desc", textContent: p.description }));
  const box = el("div", { className: "unfurl" + (wide ? " wide" : "") }, text);
  if (p.image) {
    const img = el("img", { src: p.image, alt: "", loading: "lazy", decoding: "async" });
    if (p.image_width && p.image_height) { img.width = p.image_width; img.height = p.image_height; }
    const link = el("a", { className: "unfurl-img", href: p.url, target: "_blank", rel: "noopener noreferrer nofollow", tabIndex: -1 }, img);
    box.append(link);
  }
  return box;
}

/** Previews for the links in a card's text, filled in when the card scrolls into view. Null when there are no links. */
export function linkPreviewsEl(body) {
  if (!enabled) return null;
  const urls = linksIn(body);
  if (!urls.length) return null;
  const box = el("div", { className: "unfurls" });
  const load = async () => {
    for (const u of urls) {
      const slot = el("div", { className: "unfurl loading" });
      box.append(slot);
      const p = await fetchPreview(u);
      if (p && p.ok) slot.replaceWith(unfurlEl(p));
      else slot.remove();
    }
  };
  const seen = new IntersectionObserver(es => { if (es.some(e => e.isIntersecting)) { seen.disconnect(); load(); } });
  seen.observe(box);
  return box;
}
