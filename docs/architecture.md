# Idea Chat: architecture

This is the map of the backend and the shared crates. It describes how the pieces fit
and where to look. The detail for each topic lives in the crate docs and in the focused
documents linked at the end. The client (the app people use) is documented in the
cassette repo's `ARCHITECTURE.md`.

Everything below was read from the crate-level documentation and the module layout. If
the code and this page disagree, the code wins; please fix the page.

## The shape of it

```text
 app (crates/chat, and the cassette client)          one idealyst tree: web, desktop, phones
        │  HTTP: /_srv/<function>      WebSocket: /_srv/_ws/live      QUIC datagrams: calls
        ▼
 chat-server  ── one process ─────────────────────────────────────────────────────────
   ├─ chat-api       every #[server] function, plus the live socket
   │    └─ chat-db   Postgres through sqlx; migrations 0001–0013
   ├─ uploads        S3-compatible storage (Garage in prod); files served at /f/<key>
   ├─ mail           SMTP (lettre), or printed to the log with no config
   ├─ web app        the built dist/web, served at /
   └─ call-relay     QUIC relay for calls; forwards media it cannot read (UDP, own port)
```

One process serves the API, the live connections, uploaded files, the web app and the
call relay. With no environment at all it runs against the services in
`deploy/chat/docker-compose.yml` on localhost and prints emails instead of sending them.

## Crates

| Group | Crate | What it is |
|---|---|---|
| App | `chat` | The client app: one idealyst tree for web, desktop and phones. |
| API | `chat-api` | Every function a client calls. Built without the `server` feature (as the app builds it) each is an HTTP stub with the same signature; with it (as `chat-server` builds it) each is the real body over `chat-db`. |
| | `chat-model` | The shared vocabulary: domain types, permissions (`perms.rs`), timelines, text rules, emoji and stickers, and the live-socket state and events (`live.rs`). Client and server both depend on it. |
| | `chat-db` | The data layer: accounts, people, spaces, channels, messages, calls, and the snapshot a new live connection starts from. |
| | `chat-server` | The binary: configuration from the environment and the wiring of everything above. |
| | `chat-keys` | Device keys, and how a call's room key moves between devices. |
| | `idea-state` | A small client/server reducer: `Up`, `Down`, a per-connection sequence cursor. |
| Calls | `quic-call`, `call-relay`, `call-session`, `call-proto`, `call-auth`, `call-e2ee`, `call-audio`, `call-video`, `call-rate` | A call over QUIC datagrams: the relay, the client session, the packet format, who may send what, media encryption, audio, video and send-rate control. |
| | `audio-codec`, `audio-io`, `av-sync`, `jitter`, `datagram` | Opus, device audio, lip sync, the jitter buffer, and the datagram link. |
| Sigil | `sigil`, `sigil-api`, `sigil-server`, `sigil-host`, `sigil-relay`, `sigil-media`, `sigil-demo` | Group end-to-end encryption and the services built on it. Separate from the chat path: chat messages are stored as plaintext on the server by decision (see "What is not encrypted"). |
| Earlier generation | `hearth`, `hearth-db`, `voice-*` | An earlier client and the voice-node fleet, per their crate docs. Still in the tree; the chat path described on this page is `chat-*` and `call-*`. |

## Requests

Every client call is a `#[server]` function in one `chat-api` module:

| Module | Covers |
|---|---|
| `auth` | Sign up, email verification, sign in and out, password reset, profile, status, devices. |
| `spaces` | Spaces, members, roles, bans, invites, emoji and stickers, baselines. The largest module. |
| `channels` | Channels, categories, overwrites, pins, read state. |
| `messages` | Send, edit, delete, history, reactions, replies. |
| `people` | Friends, blocks, direct conversations, profiles. |
| `files` | Uploads and downloads (below). |
| `notifications` | Per-space and per-channel notification settings. |
| `calls` | Joining and leaving calls, tickets for the relay. |
| `gifs` | GIF search, through a server-side key (below). |
| `live` | `live_ticket` and the live socket. |

Every function returns `Result<T, Failure>`; transport trouble and API errors arrive in
the same `Result`, and `describe` turns either into a sentence for the person.

**Who is calling.** Signed-in functions take `Auth<Principal>`, supplied by the session
(a cookie on the web, a bearer token on native). The principal carries the account's
sign-out epoch and each body checks it, so a password change or "sign out everywhere"
takes effect on the next request.

**Sign-in flows.** Codes are six digits, live fifteen minutes and survive five wrong
guesses. Resending is throttled to once a minute per account. Sign-in takes as long for
an unknown email as for a wrong password and answers both with `BadCredentials`.

**Permissions.** Roles carry a permission set; the space has an "everyone" baseline;
channels can overwrite per role or member; hierarchy by role position limits who may act
on whom. The owner is above all of it. See `docs/permissions.md`.

## The live connection

One WebSocket per open client carries the `idea_state` protocol over `chat_model::live`.

```text
client                                   server
  live_ticket() ─────────────────────▶   (a session-authenticated call)
  live(ticket) ── open ──────────────▶   check ticket, register topics
                ◀── Snapshot { seq: 0, state }
                ◀── Event { seq: n, event } …     (seq per connection)
  Up::Action(Typing { channel }) ────▶   fan out to who can see it
  Up::Ping ──────────────────────────▶
                ◀── Pong
```

- **Ticket, not session.** A native WebSocket open carries no headers, so the ticket rides
  the URL, is good for a minute, and opens only this one connection.
- **Subscribe, then snapshot.** The connection subscribes to its topics before taking the
  snapshot, so an event in between is delivered after it instead of lost; `apply` is
  idempotent, so a repeat folds in harmlessly. A `Resync` event re-takes both.
- **Sequence.** `seq` restarts at 0 on each connection. The client's cursor classifies each
  event as `Apply`, `Duplicate` or `Gap`. The server never re-sends mid-connection, so a gap
  means the client's world is untrustworthy and it must reconnect for a new snapshot.
- **Presence.** The first connection of an account brings it online; the last one closing
  takes it offline; a call the connection joined ends with it.
- **What the state holds.** Spaces, channels, members, roles, emoji, stickers, voice rosters.
  It does not hold messages: clients fetch history over HTTP and receive new messages as
  `MessageCreated`, `MessageEdited` and similar events.

## Uploads

```text
begin_upload(name, size, type) ──▶ Slot { id, put_url }
PUT the bytes to put_url                                  straight to the bucket
finish_upload(id, dims) ──▶ Attachment                    then send(…, attachments: [id])
                        or set_avatar(id) / set_banner_picture(id) / set_space_icon(space, id)
```

Files are fetched at `/f/<key>`, which redirects to a short-lived signed URL. The key is
random and is the file's capability, since an image fetch cannot send credentials.
Purposes are message, avatar, banner, icon, emoji and sticker; there is an upload sweep for
unfinished slots.

## Calls

The relay runs inside `chat-server` on its own UDP port. Clients get a room ticket from
the API (`voice-auth`/`call-auth` rules decide who may join and send), connect over QUIC,
and exchange Opus audio and VP8 video as datagrams. Media is end-to-end encrypted
(`call-e2ee`), with the room key moved between a person's devices by `chat-keys`, so the
relay forwards what it cannot read. `docs/quic-migration.md` records why calls left TCP,
how playout is clocked and the known gaps.

## Storage and migrations

Postgres through `sqlx` (rustls). Migrations live in `crates/chat-db/migrations`:

| 0001 | init | 0008 | expressions (emoji, stickers) |
|---|---|---|---|
| 0002 | roles | 0009 | notification settings |
| 0003 | everyone baseline | 0010 | pins |
| 0004 | bans | 0011 | profile cosmetics |
| 0005 | channel overwrites | 0012 | role colour fix |
| 0006 | role colour | 0013 | role hoist |
| 0007 | role mentions | | |

Passwords are hashed with argon2. Uploads live in an S3-compatible bucket (`aws-sdk-s3`).

## Configuration

All from the environment (see `Config` in `chat-server`): `CHAT_BIND`, `CHAT_PUBLIC_URL`,
`CHAT_INSTANCE`, `CHAT_WEB_DIST`, `CHAT_TRUST_PROXY`, `CHAT_MAILER`, `CHAT_MAIL_FROM`,
`CHAT_SMTP_HOST`, `CHAT_SMTP_PORT`, `CHAT_SMTP_USER`, `CHAT_SMTP_PASSWORD_FILE`, and for GIF
search `CHAT_GIPHY_KEY` or `CHAT_GIPHY_KEY_FILE` (with `CHAT_GIPHY_BASE` for tests). With no
Giphy key set, GIF search answers "not configured". `CHAT_TEST_DATABASE_URL` is for tests.

## Deployment

- `deploy/ship.sh` builds in a `rust:1-bookworm` container (this machine's glibc is newer
  than the target's) and copies the binaries to the box; nothing compiles on the server.
- `deploy/terraform` provisions the cloud box; `deploy/systemd` holds the unit files for the
  earlier generation's services; `deploy/chat/docker-compose.yml` is the local dev stack.
- The production instance in this house (192.168.0.32) runs `chat-server` under the user
  systemd unit `idea-chat-prod`, with Postgres and a Garage bucket on the same machine. Calls
  go through a standalone `call-relay` process listening on UDP 4433 rather than the relay
  built into `chat-server`. Production deploys go through the owner's `deploy-prod-chat.sh`
  script, which also has a `--rollback`.

## What is not encrypted

Chat messages are stored as plaintext on the server, by decision: the operator can read
them. Calls are end to end encrypted. Sigil is built and tested but not wired into the chat
path, and is a separate project. Do not describe chat as end-to-end encrypted.

## Tests

Unit tests sit beside the code in each crate. Database tests need `CHAT_TEST_DATABASE_URL`.
The client's end-to-end robot suite lives in the cassette repo (`discord-clone/tests`).

## Where to read more

`docs/data-model.md` (entities and authentication), `docs/permissions.md`,
`docs/notifications.md`, `docs/expressions.md`, `docs/gifs.md`, `docs/smtp.md`,
`docs/quic-migration.md` (calls), `docs/e2ee-protocol.md` (Sigil), `docs/audio-io.md`,
`docs/noise-suppression.md`, `docs/framework-gap-analysis.md`.
