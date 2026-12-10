// Alerts when the page is closed: signs this browser up for the server's push notifications.
// A page module (see crates/cards-http/src/assets.rs). Imports what it uses; exports what other modules use.
import { $, api } from "./helpers.js";
import { setupNotify } from "./reminders.js";

/* ---------- push alerts ----------
   The server sends a push message when a reminder is due, even with no Cards tab open; /sw.js (the service worker)
   shows it. This needs a browser with push support, a page served over https (or localhost), and a server that runs
   push (GET /api/push/key answers). Otherwise the button falls back to the in-tab alerts in reminders.js. */
const supported = () => "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
const zone = () => { try { return Intl.DateTimeFormat().resolvedOptions().timeZone || ""; } catch { return ""; } };

function keyBytes(b64url) {
  const pad = "=".repeat((4 - (b64url.length % 4)) % 4);
  const raw = atob((b64url + pad).replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(raw, c => c.charCodeAt(0));
}

const send = sub => api("/api/push/subscription", { method: "POST", body: JSON.stringify({ ...sub.toJSON(), tz: zone() }) });

export async function setupPush() {
  const b = $("notify");
  if (!supported()) return setupNotify();
  let key;
  try { key = (await api("/api/push/key")).key; } catch { return setupNotify(); }   // push is not enabled on this server
  let reg;
  try { reg = await navigator.serviceWorker.register("/sw.js"); await navigator.serviceWorker.ready; } catch { return setupNotify(); }

  const show = (on, text) => { b.hidden = false; b.textContent = text; b.classList.toggle("on", on); b.dataset.state = on ? "on" : "off"; };
  const refresh = async () => {
    const sub = await reg.pushManager.getSubscription();
    if (Notification.permission === "denied") { b.hidden = false; b.disabled = true; b.textContent = "Alerts blocked"; b.title = "Allow notifications for this site in the browser's settings"; return; }
    if (sub && Notification.permission === "granted") {
      show(true, "Alerts on ✓");
      b.title = "Reminders reach this device even when Cards is closed. Click to turn off.";
      try { await send(sub); } catch { /* the server will be told next time the page opens */ }   // also refreshes a changed subscription
    } else {
      show(false, "Enable alerts");
      b.title = "Get reminders on this device even when Cards is closed";
    }
  };
  b.onclick = async () => {
    b.disabled = true;
    try {
      const sub = await reg.pushManager.getSubscription();
      if (sub) {
        await api("/api/push/unsubscribe", { method: "POST", body: JSON.stringify({ endpoint: sub.endpoint }) });
        await sub.unsubscribe();
      } else {
        if ((await Notification.requestPermission()) !== "granted") return;
        const made = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(key) });
        try { await send(made); } catch (e) { await made.unsubscribe(); throw e; }
      }
    } catch (e) {
      alert("Couldn't change alerts: " + e.message);
    } finally {
      b.disabled = false;
      await refresh();
    }
  };
  await refresh();
}
