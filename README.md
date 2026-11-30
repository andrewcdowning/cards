# Chuck

Local-first capture app: notes with `#tags`, full-text search, date filters. Rust, axum, SQLite (FTS5).

    cargo run            # http://127.0.0.1:3000, data in ./chuck.db
    cargo test
    cargo run --example custom_auth   # shows plugging in your own auth

Env: `CHUCK_DB` (db path), `CHUCK_STORE` (storage backend: `sqlite`, the default, or `dynamodb`; see [docs/BACKENDS.md](docs/BACKENDS.md)), `CHUCK_ADDR` (bind address, default loopback), `CHUCK_AUTH` (auth providers, see [docs/AUTH.md](docs/AUTH.md)).

## Cards

Everything is a card with a `kind`: `note`, `todo` (a card with `- [ ]` items, shown with progress) or `reminder`.

- **Types:** pick Note, Todo or Reminder, or type `#todo`, `#reminder` or `#note` followed by a space while writing. The composer switches type, removes the token and keeps your text. (These three words are reserved for this and are not used as tags.)
- **Todos:** open todo cards stay at the top until every item is ticked. A new todo is placed by its due date among them; after that you can reorder them. A todo card can have a due date; overdue and due-today cards are highlighted.
- **Feed and Board:** the Feed is one column; the Board is a grid. Both show cards in creation order (open todos first) with each card's tags shown on it. There are no tag columns: pick a tag in the sidebar to see just those cards. The Board has two layouts: **Columns** packs cards under each other with no gaps (cards re-pack as they change or images load), **Rows** lines cards up in rows of equal height.
- **Moving cards:** drag a card by its grip (⠿) to a new place; the board reflows as you drag and the new order is saved. Keyboard: focus the grip, Space to pick up, arrow keys to move, Space to drop, Escape to cancel. Open todos stay above the other cards, so a card moves within its group. New cards go on top.
- **Markdown:** card text renders headings (`#`), **bold**, *italic*, ~~strikethrough~~, `code` and fenced code blocks, lists, quotes, rules and links. Rendering builds DOM nodes with `textContent` only, so raw HTML in a note is shown as text, links must be http/https/mailto, and images are not loaded. Edit a card to see the raw text.
- **Pictures:** drop images on the composer (or paste, or **Attach**, or type `#photo`) to make a picture card, or drop them on any card to add to it. Photos are resized and rotated upright in the browser; location and other metadata are stripped on the server too. One picture shows at its own proportions; several form a grid; click to view full size. Files live in a `<database name>-media/` folder beside the database (`CHUCK_MEDIA_DIR` to move it), stored once per user, and are deleted once no card uses them: a sweep runs every ten minutes (`CHUCK_SWEEP_MINUTES`, 0 turns it off) and removes unused files that are more than ten minutes old, so a deleted picture's file can stay on disk for up to about twenty minutes. Deleting an account removes its files at once. Spec: `docs/specs/media-cards.md` (PR 10).
- **Files:** PDFs and text files (.md, .csv, .txt, .json, source code) attach like pictures. PDFs show in the browser's viewer on the card; Markdown is rendered, CSV shown as a table, and code or text as its first lines. Text is always served as plain text, so a browser never runs anything in it. Limits: PDF 25 MB, text 2 MB.
- **Link previews:** a link on a card gets a small card under it, as in a chat app: the site, the page title, a short description and its picture. The server fetches each page once (from public internet addresses only, 6 seconds and 1 MB at most), keeps what it found, and serves the picture itself, so the page never loads anything from the linked site. The linked site sees your server fetch the page. A page with nothing to show is tried again after a day. `CHUCK_LINK_PREVIEWS=0` turns previews off.
- **HTML in notes:** HTML written or pasted into a note renders, as in an email client: headings, bold and other formatting, lists, tables, links and collapsible sections. Everything else is dropped: scripts, styles, frames, forms, event handlers and pictures (a picture would load from another site and can tell it who read the note). The page also sends a Content-Security-Policy that refuses inline scripts, so a gap in the allowlist still could not run anything.
- **Audio:** drop or attach WebM, Ogg, M4A, MP3 or WAV files, or record a voice note: **Record** in the composer, `#voice` while typing, or **Record** on any card. Each clip gets a small player (play, seek, time, speed 1x/1.5x/2x); only one plays at a time. Recording works on localhost or HTTPS and releases the microphone as soon as it stops.
- **Tag suggestions:** while you type, Chuck suggests tags you already use, each with a calibrated confidence ("about this often right") learned from your own tagged notes. Accept or dismiss a suggestion to tune it. `chuck eval-tags` measures accuracy and calibration on your notes. Local only, no external calls. See [docs/TAGGING.md](docs/TAGGING.md).
- **Auto-tag rules:** "if a note contains `jira` or `PR-`, add `#work`". Applied on save, and to existing notes on demand. See the sidebar panel.
- **Export:** the **Export .md** button downloads one Markdown file, oldest first, with tags, due dates and reminders as metadata. It follows the active tag, search and date filters. API: `GET /api/export` (same filter parameters as `/api/notes`; paging is ignored).

- **Accounts:** every signed-in user id gets a separate account; nobody can read another's cards, files or rules, administrators included. List administrators in `CHUCK_ADMINS` (the `local` user is one when auth is local-only). The sidebar **Account** panel exports your data as a ZIP (notes as JSON and Markdown, rules, feedback, original files, up to 1 GB), deletes your account, and, for administrators, lists accounts (counts and sizes only) with Disable, Enable and Delete. See [docs/AUTH.md](docs/AUTH.md) and [docs/specs/multi-user.md](docs/specs/multi-user.md).

- **API contract:** the API is described by a Smithy model with one service per plane (data, control, admin) and a generated OpenAPI document for each. See [docs/API.md](docs/API.md).

## Extension points

- `store::NoteStore`: storage trait. Add Postgres/DynamoDB by implementing it and choosing it in `main.rs`.
- `auth::Authenticator`: returns the owner id per request. Built in: `local`, `token`, `header` (trusted proxy header), `jwt` (OIDC/ALB/Cognito). Your own provider (a company SSO, a CDN signer, anything) plugs in from your repo without forking: see [docs/AUTH.md](docs/AUTH.md) and `examples/custom_auth.rs`. Every store call is scoped by owner.
- `api.rs`: thin JSON API (`/api/notes`, `/api/tags`, `/healthz`). Capture clients (CLI, browser extension, hotkey) only need these endpoints.

## Layout

A Cargo workspace; the top-level `chuck` package is the binary and re-exports the old module paths.

| Crate | What it is |
| --- | --- |
| `crates/chuck-core` | Shared types and the pure rules (cards, tags, ordering, search terms, validation), tag-learning maths |
| `crates/chuck-data` | Data plane: card, tag, rule, file and suggestion services over thin storage traits |
| `crates/chuck-control` | Control plane: accounts, `Principal`, the account cache, deletion as a command |
| `crates/chuck-mgmt` | Management plane: administration and the unused-file sweeper |
| `crates/chuck-store-sqlite` | The SQLite backend, with numbered schema migrations |
| `crates/chuck-store-dynamodb` | The DynamoDB backend: one table, one partition per owner (see `docs/specs/dynamodb.md`) |
| `crates/chuck-http` | The HTTP edge: routers per plane, authentication providers, the page (`static/`: `index.html`, one stylesheet, ES modules loaded from `app.js`; browser tests in `e2e/`) |
| `crates/chuck-webpush` | Browser push as a reminder delivery channel (message encryption, signing key, public-address-only connections) |
| `crates/chuck-lambda` | Spike: the data plane behind API Gateway and Lambda (see `docs/specs/lambda-spike.md`) |
| `crates/chuck-unfurl` | Fetches link previews (Open Graph tags, title, picture) from public addresses only |
| `crates/chuck-testkit` | Conformance suite and in-memory backend, for tests |

`cargo test` runs every crate's tests.

## Design notes

- [docs/ARCHITECTURE-REVIEW.md](docs/ARCHITECTURE-REVIEW.md): review findings and how the store depends on SQLite.
- [docs/specs/service-layer.md](docs/specs/service-layer.md): plan to split into data, control and management planes.
- [docs/BACKENDS.md](docs/BACKENDS.md): how to add a database (`CHUCK_STORE` picks the backend; SQLite is the default).

## Hosting later on AWS

See [docs/AWS.md](docs/AWS.md). A `Dockerfile` is included. Configure `CHUCK_AUTH` before exposing it; Chuck refuses to listen on a non-loopback address without authentication.

## License

MIT. See [LICENSE](LICENSE).
