// Themes, views and modes, then start-up.
// A page module (see crates/cards-http/src/assets.rs). Imports what it uses; exports what other modules use.
import { $, S, mark } from "./helpers.js";
import { setupMedia } from "./audio.js";
import { composerText, renderComposer, switchType } from "./composer.js";
import { setupRules } from "./settings.js";
import { loadFeed, packCard, refresh } from "./feed.js";
import { checkReminders } from "./reminders.js";
import { setupPush } from "./push.js";

/* ---------- chrome: themes, views, modes ---------- */
function setTheme(t) { document.documentElement.dataset.theme = t; localStorage.setItem("cards-theme", t); mark("themes", "t", t); }
function setView(v) { S.view = v; localStorage.setItem("cards-view", v); mark("views", "v", v); $("layouts").hidden = v !== "board"; refresh(); }
function setLayout(l) {
  S.boardLayout = l;
  localStorage.setItem("cards-layout", l);
  mark("layouts", "l", l);
  // Switching only changes the board's class; the packer re-measures every card.
  if (S.view === "board") {
    $("out").className = "grid " + l;
    document.querySelectorAll("#out > .note").forEach(packCard);
  }
}
function setMode(m) { switchType(m, composerText()); }
document.querySelectorAll("#themes button").forEach(b => b.onclick = () => setTheme(b.dataset.t));
document.querySelectorAll("#views button").forEach(b => b.onclick = () => setView(b.dataset.v));
document.querySelectorAll("#modes button").forEach(b => b.onclick = () => setMode(b.dataset.m));
setTheme(document.documentElement.dataset.theme); mark("views", "v", S.view); mark("modes", "m", S.mode);
mark("layouts", "l", S.boardLayout); $("layouts").hidden = S.view !== "board";
document.querySelectorAll("#layouts button").forEach(b => b.onclick = () => setLayout(b.dataset.l));

let timer;
["q", "from", "to"].forEach(id => $(id).addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(refresh, 200); }));
$("more").onclick = () => loadFeed(false);
setupMedia(); renderComposer(); setupPush(); setupRules(); refresh();
checkReminders(); setInterval(checkReminders, 30000);
