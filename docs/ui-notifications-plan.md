# Notification settings — the client build plan

A read-only plan for putting the server's per-space and per-channel
notification settings on screen. Studied at `7d9a908` on `ui-night`. Every
`crates/...rs:LINE` below was opened and read, and every idea-ui prop is cited
from its source file under
`~/.cargo/registry/src/crates.idealyst.io-4c6be194391d230b/idea-ui-24.8.0/src/components/`.
No code was changed.

The anchor map's four "NO MATCH" notes are half right for this checkout: the
server verbs exist at the cited lines (`crates/chat-api/src/notifications.rs:29`
and `:43`, `Level` at `crates/chat-model/src/domain.rs:444`, the menus in
`crates/chat/src/nav.rs` around `:632`), but the client never calls them —
`grep -rn "notif" crates/chat/src` matches exactly one line, a doc comment
about memos (`crates/chat/src/store.rs:10`), and `crates/chat/Cargo.toml`
depends on `chat-api` (`crates/chat/Cargo.toml:23`) without ever calling
`chat_api::notifications`. What is missing is the screen, not the server.

## What exists

### The model (`chat-model/src/domain.rs`)

- `Scope` — `Space` or `Channel`, the row's `scope` column
  (`crates/chat-model/src/domain.rs:422`).
- `Level` — `All`, `Mentions`, `Nothing`; `db_str`/`from_db` carry the
  storage values `crates/chat-model/src/domain.rs:444`.
- `MUTED_UNTIL_TURNED_OFF = -1` — a mute with no end
  (`crates/chat-model/src/domain.rs:468`).
- `NotificationSetting { scope, target, level, muted_until }` — one row per
  person per target; `level: None` inherits, `muted_until: None` is not muted
  (`crates/chat-model/src/domain.rs:471`).
- `is_muted(muted_until, now_ms)` and `mute_end_ok(muted_until)` — the expiry
  rule and what the verb will store
  (`crates/chat-model/src/domain.rs:480`, `:490`).

### The rule (`chat-model/src/live.rs`)

`State::notification_shows(target, now_ms) -> (unread dot, mention badge)` is
the one place the level and the mute fold together
(`crates/chat-model/src/live.rs:470`); `unread` and `mentions` count through
it (`crates/chat-model/src/live.rs:487`, `:501`). The clock is an argument, so
the rule is pure and tested.

### Storage (`chat-db`)

- Migration `crates/chat-db/migrations/0009_notification_settings.sql` —
  `notification_settings(user_id, scope, target_id, level, muted_until)`,
  primary key `(user_id, target_id)`, cascade on user delete.
- `Db::notification_settings(user, space)` — all rows, or one space's own and
  its channels' rows (`crates/chat-db/src/people.rs:182`).
- `Db::set_notification_setting(user, setting)` — insert-or-replace; a setting
  with no level and no mute deletes the row
  (`crates/chat-db/src/people.rs:213`).
- The snapshot fills `state.settings` whole for the viewer
  (`crates/chat-db/src/snapshot.rs:62`), so a fresh connection starts with
  every setting already in hand.
- The plain `mutes` table beside it (`crates/chat-db/migrations/0001_init.sql`,
  `Db::set_muted` at `crates/chat-db/src/people.rs:160`).

### The verbs (`chat-api`)

- `notification_settings(space: Option<Id>, user)` — the caller's own settings,
  all or one space's; reading a space's needs membership
  (`crates/chat-api/src/notifications.rs:29`, gated at `:33-35`).
- `set_notification_setting(setting, user)` — change one of the caller's own;
  refuses a `muted_until` that is neither the marker nor a positive deadline
  (`crates/chat-api/src/notifications.rs:43`, check at `:47-49`); the target
  must be readable — space membership or channel `can_read()`
  (`crates/chat-api/src/notifications.rs:50-60`); on success it restates the
  whole set to the person (`crates/chat-api/src/notifications.rs:62`, via
  `body::restate` at `:20`).
- `set_muted(target, muted)` — the older plain mute, unchanged
  (`crates/chat-api/src/spaces.rs:702`).

### The live events

- `Event::NotificationSettingsChanged { settings }` — the whole set restated
  (`crates/chat-model/src/live.rs:135`, folded at `:354`), published to the
  person's own topic (`crates/chat-api/src/srv.rs:286`, `:135`), so their other
  sessions follow.
- `Event::MutedChanged { target, muted }` — the plain mute
  (`crates/chat-model/src/live.rs:132`, folded at `:347`).

### What the client already does with it

Nothing displays a setting, but the counters consume the fold:
`ChannelLine` reads `st.muted` (`crates/chat/src/nav.rs:740`) and the
unread/mention counts go through `notification_shows`. The only mute control on
screen is the space menu's "Mute space" item (`crates/chat/src/nav.rs:642`,
handler at `:630`), which writes the plain `mutes` table via `set_muted`.

## State in the client

How other per-space data arrives is the whole answer: it arrives in the
snapshot and rides the live connection; no per-screen fetch exists for it, and
none is needed here.

| What | Where | How it reaches a view |
| --- | --- | --- |
| The settings themselves | `State::settings: BTreeMap<Id, NotificationSetting>`, keyed by target (`crates/chat-model/src/live.rs:59`) | Whole in the snapshot (`crates/chat-db/src/snapshot.rs:62`), restated by `NotificationSettingsChanged` (`crates/chat-model/src/live.rs:354`) |
| The plain mutes | `State::muted: BTreeSet<Id>` (`crates/chat-model/src/live.rs:57`) | Snapshot + `MutedChanged` (`crates/chat-model/src/live.rs:347`) |
| The transport | `crates/chat/src/live.rs` | `Socket` (`crates/chat/src/live.rs:85`) feeds `store().receive(down)` (`crates/chat/src/live.rs:98`); `Store::receive` (`crates/chat/src/store.rs:314`) folds through `Store::apply` (`crates/chat/src/store.rs:339`) and bumps `rev` (`crates/chat/src/store.rs:136`, bumped at `:372`) |
| The clock | `Store::now` (`crates/chat/src/store.rs:254`) | Ticked every 2 s by `tick_forever` (`crates/chat/src/live.rs:69-74`); `is_muted` (`crates/chat-model/src/domain.rs:480`) is evaluated against it inside `notification_shows` |

Reading it: `Store::read` subscribes and re-renders on `rev`
(`crates/chat/src/store.rs:229`); `Store::peek` is for handlers
(`crates/chat/src/store.rs:235`). The same two calls every other screen uses.

So the screen needs **no new store field and no new live event**. The only new
client state is which screen is open: `Ui.settings: Signal<Option<Settings>>`
(`crates/chat/src/store.rs:117`) over the `Settings` and `SpacePage` enums
(`crates/chat/src/store.rs:72`, `:82`) — add `SpacePage::Notifications`. An
expired timed mute drops off the screen on the next tick with no server event,
because the rule re-evaluates `muted_until` against `Store::now` at read time.

Writing it: `chat_api::notifications::set_notification_setting(setting)` (the
module is `pub` at `crates/chat-api/src/lib.rs:34`; the client build strips the
extractors) through `crate::forms::fire` (`crates/chat/src/forms.rs:142`) or
`crate::forms::session` (`crates/chat/src/forms.rs:137`). The server restates
(`crates/chat-api/src/notifications.rs:62`), so the client never writes
`State.settings` itself — the same discipline `posted` follows for messages
(`crates/chat/src/store.rs:526`).

## Where the controls go

### Entry points (`crates/chat/src/nav.rs`)

- **Space menu.** `SpaceMenu` (`crates/chat/src/nav.rs:601`), its `Menu` at
  `crates/chat/src/nav.rs:632`, opened by the header `Tap` in `SpaceNav`
  (`crates/chat/src/nav.rs:577`, signal at `:573`, menu call at `:582`). The
  existing "Mute space" item (`crates/chat/src/nav.rs:642`, handler at `:630`)
  is the neighbour: add "Notification settings…" beside it, opening
  `Settings::Space(sp, SpacePage::Notifications)`.
- **Channel rows.** `ChannelLine` (`crates/chat/src/nav.rs:728`) and
  `ConversationRow` (`crates/chat/src/nav.rs:464`) have no menu today. A
  trailing bell `Action` (icons_lucide::BELL_OFF, already imported at
  `crates/chat/src/nav.rs:11`; `Action` at `crates/chat/src/bits.rs:216`)
  opens the channel's notifications.
- **Channel header.** The `HeaderActions` view in `Header`
  (`crates/chat/src/channel.rs:303`) is the same bell's second home.
- **Settings modal.** `SettingsBody`'s side list
  (`crates/chat/src/settings.rs:183-197`) and page match
  (`crates/chat/src/settings.rs:203-211`). Note the gate at
  `crates/chat/src/settings.rs:187`: the space's sections only show for
  admins, and notifications are per-user — the link must sit outside that
  gate, for every member of the space. The modal itself needs no change: it
  holds its content through `held` (`crates/chat/src/overlays.rs:30`, mounted
  at `crates/chat/src/overlays.rs:92`).
- **Channel page.** `ChannelPage` (`crates/chat/src/settings.rs:660`) already
  renders `Select`s (`crates/chat/src/settings.rs:720-724`); a NOTIFICATIONS
  section goes there so a bell on a channel row lands somewhere. The space's
  page lists that space's channels from `State::sidebar`
  (`crates/chat-model/src/live.rs:544`), each with its own control.

### The controls (idea-ui 24.8.0, real props)

- **Level choice: `SegmentedControl`.** Three mutually exclusive values (four
  with "Default") are exactly its shape. Props: `value: Reactive<String>`
  (`segmented_control.rs:391`), `on_change: Rc<dyn Fn(String)>` (`:395`),
  `options: Vec<SegmentOption>` (`:402`, built with `SegmentOption::new(id,
  label)` at `:346`), `size` (`:408`), `block` (`:412`). The app already uses
  this pattern for the theme (`crates/chat/src/settings.rs:380`, value derived
  with `rx!`). `Select` is the alternative when a row needs a second line —
  "Inherits from #general" fits `SelectOption::with_description`
  (`select.rs:500`); its props are `value: Signal<String>` (`select.rs:595`),
  `on_change: Rc<dyn Fn(String)>` (`:597`), `options` (`:608`, rows built with
  `SelectOption::new` at `:482`).
- **Mute on/off: `Switch`.** `value: Signal<bool>` (`switch.rs:219`),
  `on_change: Rc<dyn Fn(bool)>` (`:221`), `label: Reactive<Option<String>>`
  (`:217`), `accessibility_label` when the visible label sits outside
  (`switch.rs:249`). On writes `MUTED_UNTIL_TURNED_OFF`
  (`crates/chat-model/src/domain.rs:468`); off clears `muted_until`. The
  component has zero call sites in `crates/chat` today, so this is its first.
- **Mute duration: no ready-made control; a `Select` of presets.** idea-ui has
  no duration widget. Offer 15 minutes / 1 hour / 8 hours / 24 hours / 1 week;
  the pick writes `store().now() + ms` (`crates/chat/src/platform.rs:8` is the
  client clock) as `muted_until`. The server only requires a positive deadline
  or the marker (`crates/chat-model/src/domain.rs:490`, enforced at
  `crates/chat-api/src/notifications.rs:47-49`). The active mute's label comes
  from `bits::stamp` (`crates/chat/src/bits.rs:455`). A `DatePicker`
  (`date_picker.rs:192`, value `Signal<Option<CivilDate>>` at `:195`,
  `on_change` at `:197`) picks a day, not a deadline — wrong shape here.
- **If the controls live in a menu instead of a page:** `MenuItem` gives
  `label` / `on_select` / `leading` / `trailing` / `active`
  (`menu.rs:552-561`), the same shape as the items at
  `crates/chat/src/nav.rs:633-643`; `Menu` anchors with `target`
  (`menu.rs:339`), as `crates/chat/src/nav.rs:632` already does. `ListItem`
  (`list.rs:154`, props at `:157-166`) is the row for a settings page's
  channel list, as `crates/chat/src/settings.rs:648-653` shows.

## Build order

Six steps. Two commands prove each; both run from `/root/idea-chat` and both
pass on this checkout today:

- `cargo check --target wasm32-unknown-unknown -p chat -q` — the crate ships
  wasm-only; this is the check `tools/check-all.sh:39` runs.
- `cargo test -p chat --lib` — the host unit tests (7 pass today).

1. **Pure mapping module.** New `crates/chat/src/notifications.rs`: level and
   mute-deadline to option ids and back, the preset table, the deadline label,
   and a "what does this row show" summary — all pure, all unit-tested. Touches
   `crates/chat/src/lib.rs` (add `mod notifications;` to the module list at
   `crates/chat/src/lib.rs:10-31`).
   Proof: `cargo test -p chat --lib notifications`, then
   `cargo check --target wasm32-unknown-unknown -p chat -q`.
2. **Store: the page id.** Add `Notifications` to `SpacePage`
   (`crates/chat/src/store.rs:82`). Nothing else — no new signal, no fetch, no
   event.
   Proof: `cargo check --target wasm32-unknown-unknown -p chat -q`.
3. **The space's page.** `NotificationsPage(space)` in
   `crates/chat/src/settings.rs`: a `SegmentedControl` for the level (plus a
   Default option that writes no row), a `Switch` for the until-turned-off
   mute, a `Select` for the preset deadline; each change fires
   `set_notification_setting` through `crate::forms::fire`
   (`crates/chat/src/forms.rs:142`); reads come from
   `s.read(|st| st.settings.get(&target))` (`crates/chat/src/store.rs:229`).
   Wire the sidebar link outside the admin gate
   (`crates/chat/src/settings.rs:187`) and the match arm
   (`crates/chat/src/settings.rs:203-211`). Files:
   `crates/chat/src/settings.rs`.
   Proof: `cargo check --target wasm32-unknown-unknown -p chat -q`, then
   `cargo test -p chat --lib`.
4. **The channel rows.** In the same page, one row per channel of the space
   (`State::sidebar`, `crates/chat-model/src/live.rs:544`) with its own
   `SegmentedControl` including an Inherit option (level `None`), writing
   `Scope::Channel` rows; and the same section on `ChannelPage`
   (`crates/chat/src/settings.rs:660`) so a bell on a channel row lands
   somewhere. Files: `crates/chat/src/settings.rs`.
   Proof: `cargo check --target wasm32-unknown-unknown -p chat -q`, then
   `cargo test -p chat --lib`.
5. **Entry points.** Replace the bare mute item in `SpaceMenu`
   (`crates/chat/src/nav.rs:630-642`) with "Notification settings…" opening
   the page, and add the bell `Action` to `ChannelLine`
   (`crates/chat/src/nav.rs:728`) and the channel `Header`
   (`crates/chat/src/channel.rs:303`). Files: `crates/chat/src/nav.rs`,
   `crates/chat/src/channel.rs`.
   Proof: `cargo check --target wasm32-unknown-unknown -p chat -q`.
6. **One mute store.** The menu's mute today writes the plain `mutes` table
   (`crates/chat/src/nav.rs:630` → `crates/chat-api/src/spaces.rs:702`) while
   the new page writes `notification_settings`; point the quick-mute control at
   `set_notification_setting` with `MUTED_UNTIL_TURNED_OFF` so one store
   answers. The rule folds both today
   (`crates/chat-model/src/live.rs:476-477`), so this is a consistency change,
   not a fix. Files: `crates/chat/src/nav.rs` (and `crates/chat/src/settings.rs`
   if the quick mute moves into the page).
   Proof: `cargo test -p chat --lib`, then
   `cargo check --target wasm32-unknown-unknown -p chat -q`.

After the six steps nothing in `chat-model`, `chat-api` or `chat-db` changes:
the verbs, the storage, the snapshot and the restatement all exist.

## What the UI needs that the server does not have

Nothing, strictly. Read (`crates/chat-api/src/notifications.rs:29`), write and
clear (`:43`), the restatement (`:62`) and the plain mute
(`crates/chat-api/src/spaces.rs:702`) cover the screen, and the channel list
comes from the snapshot (`crates/chat-model/src/live.rs:544`).

One gap worth naming: there is no server clock verb. `srv::now_ms`
(`crates/chat-api/src/srv.rs:419`) is server-internal, so a timed mute's
deadline is computed from the device clock (`crates/chat/src/platform.rs:8`)
and the server only checks it is positive or the marker
(`crates/chat-model/src/domain.rs:490`). A skewed device clock mutes for the
wrong window. A `server_time` verb would close that; until then the plan keeps
the client clock and says so.
