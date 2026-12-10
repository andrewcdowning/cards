# Browser click-through tests

These drive the real page in headless Chrome: write, edit and delete a note, todo ticking, search, tag filter, reminders,
Load more (cursor paging), drag and keyboard reordering, board view, themes, auto-tag rules, the account panel. Every test
also fails on any script error, console error or failed request.

Setup, once: `cd e2e && npm install`. Needs Node and Chrome (or set `CHROME` to the browser's path).

Run: `cargo test --test browser`. It starts the server on a scratch database and a free port, runs `page.test.mjs`, and
stops the server. Without Node, Chrome or the npm install it prints why and passes; set `CARDS_REQUIRE_BROWSER=1` (for CI)
to make that a failure instead.

To run against a server you already have (it deletes every note in the account it signs in as, so use a scratch one):
`CARDS_URL=http://127.0.0.1:3101 node --test e2e/`.
