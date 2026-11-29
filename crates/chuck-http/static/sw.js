// Service worker: shows reminder notifications sent by the server, and brings Chuck forward when one is clicked.
// Served at /sw.js (not under /assets/) so that it can control the whole site. It holds no data and caches nothing.

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", e => e.waitUntil(self.clients.claim()));

self.addEventListener("push", e => {
  let m = {};
  try { m = e.data ? e.data.json() : {}; } catch { m = { body: e.data ? e.data.text() : "" }; }
  // A browser requires every push to show something, so this always does.
  e.waitUntil(self.registration.showNotification(m.title || "Reminder", {
    body: m.body || "",
    tag: m.id || "chuck-reminder",   // a repeat of the same card replaces the earlier notification
    renotify: true,
    requireInteraction: true,
  }));
});

self.addEventListener("notificationclick", e => {
  e.notification.close();
  e.waitUntil((async () => {
    const open = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    for (const c of open) if ("focus" in c) return c.focus();
    return self.clients.openWindow("/");
  })());
});
