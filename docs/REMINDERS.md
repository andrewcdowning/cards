# Reminder alerts when Cards is closed

A reminder used to fire only while a Cards tab was open. Now the server can tell people when a reminder is due, with the page
closed, by browser push (Web Push). It is on by default and does nothing until someone turns alerts on in their browser.

## Turning it on (a person)

Click **Enable alerts** at the top of the page and allow notifications. The button changes to **Alerts on ✓**; click it again to
turn them off for that browser. Each browser or device is separate (up to 10 per account). If the browser's notification
permission is blocked, the button says so and the site has to be allowed in the browser's settings.

Browsers only allow push on pages served over **https** (or `http://localhost`). A self-hosted install on another machine needs
TLS in front of it; without it the button stays on the older in-tab alerts.

## How it works

1. The page registers a service worker (`/sw.js`), asks the server for its public key (`GET /api/push/key`), subscribes with the
   browser's push service, and sends the subscription and the person's time zone to `POST /api/push/subscription`.
2. Every `CARDS_PUSH_SECONDS` (default 30) the server looks for reminders that are due for people who have at least one device
   signed up. For each it sends an encrypted message to each of their devices (RFC 8291; only that browser can read it) and
   then moves the reminder on: a one-off is marked done, a repeating one goes to its next time **in the person's own time
   zone**, so "daily at 8am" stays at 8am across a clock change.
3. The service worker shows the notification. Clicking it brings Cards to the front, or opens it.

People with no device signed up are unaffected: the open page alerts them as before. If the page is open and a device is signed
up, whichever notices first wins; the other finds the reminder already handled.

## Settings

| Variable | Default | |
| --- | --- | --- |
| `CARDS_PUSH` | on | `0` turns browser push off: no routes, no sender, the page keeps its in-tab alerts. |
| `CARDS_PUSH_SECONDS` | 30 | How often due reminders are sent. `0` turns the sender off (devices can still sign up). |
| `CARDS_PUSH_SUBJECT` | `mailto:cards-admin@localhost` | Who push services can contact about this server. Set it to a real `mailto:` or `https:` address; some push services reject a made-up one. |

The server's signing key is made the first time it starts and kept in the database (the `settings` table), so it survives
restarts. Changing it later would stop every signed-up device from receiving alerts until its owner turns alerts off and on.

## What can go wrong, and what happens

- **The device is gone** (the user revoked permission or removed the browser): the push service says so, Cards forgets that
  device, and the reminder is left for the open page.
- **A push service is down or busy**: the reminder is tried again on every tick for an hour, then moved on without being
  delivered, so one broken device cannot hold a reminder forever.
- **A crash between sending and moving on** sends that reminder twice. This is the safer way round (twice rather than never).
- **Run one sender per database.** Two servers on one database could both send the same reminder before either moves it on.
- Devices are tried one after another, each with a 15 second limit. Many dead devices slow a tick down but do not stop it.
- A monthly reminder set for the 31st becomes the 28th (or 29th, 30th) in short months and stays there; it does not return to the
  31st.

## Safety of the addresses people send

A subscription address is chosen by the browser, so the server would otherwise POST to whatever address a client names. Cards
accepts only `https` addresses on the standard port, with no password, whose name resolves only to public internet addresses,
and checks again each time it connects (a name that is later pointed at an internal address is refused). Loopback, private,
link-local (including cloud metadata addresses), shared and documentation ranges are all refused.

## Adding another way to deliver (email, chat, ...)

Browser push is one implementation of `cards_data::notify::Channel`. To add another:

1. Implement `Channel`: a `name()` and `deliver(target, message)`. Return `DeliveryError::Gone` when the address no longer
   exists, `Retry` for a temporary problem, `Failed` for a refusal that will not change.
2. Register it: `Options::from_env().with_channel(Arc::new(MyChannel::new(...)))`.
3. Let people add targets for it. A `Target` is `{ channel, key, data, tz }` stored by `NotifyRecords::put_target`; `key` identifies
   the address within the channel (an email address, say) and `data` holds anything else the channel needs, as JSON text. No new
   table is needed. Add a route (like `/api/push/subscription`) that validates the address and stores the target.

The sender (`cards-mgmt::reminders::ReminderDispatcher`) then delivers through it with the same retry, clean-up and
time-zone rules. `tests/reminders_push.rs` shows a channel written as a few lines for tests.

## Checking it for real

`e2e/push-probe.mjs` turns alerts on in a real headless Chrome (through Google's push service), creates a due reminder, and waits
for the notification to arrive. It needs internet access, so it is not part of `cargo test`. It was run during development: the
notification arrived and the reminder was marked done by the server's sender.
