# Expressions — the client build plan

A read-only plan for putting the server's per-space custom emoji and stickers
on screen: a picker in the composer, `:name:` pictures in message bodies,
sticker messages, and a manage page in settings. Studied at `d961524` on
`ui-night`. Every `crates/...rs:LINE` below was opened and read, and every
idea-ui prop is cited from its source file under
`~/.cargo/registry/src/crates.idealyst.io-4c6be194391d230b/idea-ui-24.8.0/src/components/`.
No code was changed.

The anchor map's four "NO MATCH" notes are wrong for this checkout: the
verbs exist (`crates/chat-api/src/spaces.rs:376`–`:528`), the per-space maps
and `Message.sticker` exist (`crates/chat-model/src/domain.rs:154`, `:156`,
`:371`), `messages::send` takes an optional sticker
(`crates/chat-api/src/messages.rs:98`–`:103`), and `message.rs` renders
bodies (`crates/chat/src/message.rs:365`). What is missing is the client:
`grep -rn "emoji\|sticker" crates/chat/src` finds no call to any expression
verb, no picker, and no picture of one — `MessageRow`
(`crates/chat/src/message.rs:402`) never reads `msg.sticker`. The server
half is documented in `docs/expressions.md`; this plan is the client.

## What exists

### The server half

- Migration `crates/chat-db/migrations/0008_expressions.sql`: the
  `space_emoji` and `space_stickers` tables (name unique per space,
  `upload_id` FK to `attachments` with `ON DELETE CASCADE`), the
  `attachments_purpose` check widened to `'emoji'` and `'sticker'`, and
  `messages.sticker uuid NULL … ON DELETE SET NULL`.
- The permission bit: `Permission::ManageExpressions`
  (`crates/chat-model/src/perms.rs:96`), bit 24 (`crates/chat-model/src/perms.rs:132`).
  The seeded Admin carries it; `@everyone` does not
  (`crates/chat-api/tests/expression_verbs.rs:61`–`:81`).
- The records: `Emoji { id, name, upload, created_by, created_at }`
  (`crates/chat-model/src/expressions.rs:12`) and
  `Sticker { id, name, description, upload, created_by, created_at }`
  (`crates/chat-model/src/expressions.rs:25`). Limits: `EMOJI_MAX` = 50 and
  `EMOJI_MAX_BYTES` = 256 KiB (`crates/chat-model/src/expressions.rs:37`,
  `:39`), `STICKER_MAX` = 30 and `STICKER_MAX_BYTES` = 512 KiB
  (`crates/chat-model/src/expressions.rs:41`, `:43`); the name rules are
  `emoji_name_ok` / `sticker_name_ok` / `sticker_description_ok`
  (`crates/chat-model/src/expressions.rs:49`, `:56`, `:65`).
- The space carries both sets in the snapshot: `Space.emoji` and
  `Space.stickers`, each `#[serde(default)]`
  (`crates/chat-model/src/domain.rs:154`, `:156`), and a message carries
  `Message.sticker: Option<Id>` (`crates/chat-model/src/domain.rs:371`).
- The verbs (`crates/chat-api/src/spaces.rs`), each `#[server]`:

  | Verb | Line | Checks |
  | --- | --- | --- |
  | `list_emoji(space)` | `:376` | membership |
  | `list_stickers(space)` | `:385` | membership |
  | `create_emoji(space, name, upload)` | `:394` | `ManageExpressions` at `:400`, name form, `upload_image_ok`, `EMOJI_MAX` |
  | `rename_emoji(space, emoji, name)` | `:421` | `ManageExpressions` at `:427` |
  | `delete_emoji(space, emoji)` | `:443` | `ManageExpressions` at `:448` |
  | `create_sticker(space, name, description, upload)` | `:463` | `ManageExpressions` at `:469`, name/description form, `upload_image_ok`, `STICKER_MAX` |
  | `rename_sticker(space, sticker, name)` | `:493` | `ManageExpressions` at `:499` |
  | `delete_sticker(space, sticker)` | `:516` | `ManageExpressions` at `:521` |

  Each write republishes the whole set through `publish_emoji` /
  `publish_stickers` (`crates/chat-api/src/spaces.rs:30`, `:37`).
- The live restatement: `Event::EmojiChanged` / `Event::StickersChanged`
  (`crates/chat-model/src/live.rs:95`, `:98`), folded into the space's maps
  by `State::apply` (`crates/chat-model/src/live.rs:243`–`:252`). The client
  store already folds them (`crates/chat/src/store.rs:371`) and bumps `rev`,
  so a connected member's picker and messages update with no new store code.
- `messages::send` takes `sticker: Option<Id>`
  (`crates/chat-api/src/messages.rs:98`–`:103`), refuses one that isn't the
  channel's space's (`crates/chat-api/src/messages.rs:139`–`:147`), and lets
  a sticker carry an otherwise-empty body (`crates/chat-api/src/messages.rs:150`).
- The db: `emoji` / `stickers` list, `create_emoji` / `create_sticker`,
  `rename_emoji` / `rename_sticker`, `delete_emoji` / `delete_sticker`,
  `emoji_count` / `sticker_count` (`crates/chat-db/src/spaces.rs:382`, `:433`,
  `:395`, `:443`, `:411`, `:460`, `:423`, `:472`, `:482`, `:489`). Round trip
  proven in `crates/chat-db/tests/db.rs:594`–`:643` (create, rename, the
  sweep never takes a claimed upload, delete drops the message's sticker).
- The upload path: `Purpose::Emoji` / `Purpose::Sticker`
  (`crates/chat-api/src/files.rs:29`, `:30`), `begin_upload` applies the
  per-purpose byte limits and requires an `image/*` type for them
  (`crates/chat-api/src/files.rs:44`, `:60`–`:61`, `:71`), and
  `finish_upload` returns the `Attachment` with its url
  (`crates/chat-api/src/files.rs:86`, `:104`). The client helper already
  takes a purpose: `crate::uploads::upload(file, purpose)`
  (`crates/chat/src/uploads.rs:23`), used today with `Purpose::Message`
  (`crates/chat/src/composer.rs:407`), `Avatar` and `Icon`
  (`crates/chat/src/settings.rs:277`, `:437`).

### What the client has, and what it lacks

- The sets are already in the client's state — `Space.emoji` /
  `Space.stickers` arrive in the snapshot and stay live through the
  restatement events. A picker needs no fetch; `list_emoji` / `list_stickers`
  exist for an explicit refresh but the snapshot is enough.
- Nothing calls the verbs: no picker exists, the composer's send passes
  `None` for the sticker (`crates/chat/src/composer.rs:291`), and
  `MessageRow` never reads `msg.sticker`.
- **The picture has no url.** `Emoji` and `Sticker` carry `upload: Id` only
  (`crates/chat-model/src/expressions.rs:12`–`:34`). No snapshot field,
  event or verb turns that id into an image url: `db.upload(id, uploader)`
  is uploader-scoped (`crates/chat-db/src/messages.rs:605`–`:607`, the
  `WHERE uploader_id = $2`), so even the creator cannot fetch another
  viewer's url through it, and the `/f/<key>` route
  (`crates/chat-server/src/main.rs:401`) needs the object key, which only
  the server has. Message attachments carry their url because the db joins
  `attachments` when reading messages
  (`crates/chat-db/src/messages.rs:116`); the expression records get no such
  join. Until that is closed, nothing can draw a picture — the upload half
  works, the display half has no address.

## Picker

The composer already anchors a floating panel over the box for mention
picks (`MentionPicks`, `crates/chat/src/composer.rs:486`, in the
`PickerSlot` stylesheet at `crates/chat/src/composer.rs:160`), and the row's
tools already anchor a `Menu` to an `IconButton` with `bind_to`
(`crates/chat/src/message.rs:664`, `:709`–`:718`, `:736`). The picker is the
same shape one level up:

- **Trigger.** A `SMILE` `IconButton` beside the paperclip in the input row
  (`crates/chat/src/composer.rs:466`), with `bind_to = Some(anchor)` where
  `anchor: Ref<PressableHandle> = Ref::new()` — `IconButton`'s `bind_to`
  prop (`idea-ui …/components/icon_button.rs:274`). Note `crate::bits::Action`
  takes no bind (`crates/chat/src/bits.rs:216`–`:241`; the comment at
  `crates/chat/src/message.rs:707`–`:708` says so), so the trigger is an
  `IconButton` directly. `SMILE` is already imported in `message.rs:10`;
  the composer adds it to its `icons_lucide` import
  (`crates/chat/src/composer.rs:11`). Hide the button in a conversation:
  the space is `st.channels.get(&channel).and_then(|c| c.space)` (the
  composer's audience memo reads exactly that, `crates/chat/src/composer.rs:217`–`:218`).
- **Surface.** `idea_ui::Popover` (re-exported at
  `idea-ui …/src/lib.rs:252`; `PopoverProps` at
  `…/components/popover.rs:226`): `target = Some(AnchorTarget::from(anchor))`
  (`popover.rs:231`; the `AnchorTarget::from` precedent is
  `crates/chat/src/message.rs:736`), `side = ElementSide::Above`
  (`popover.rs:234`; the composer sits at the bottom of the screen, and
  `crates/chat/src/nav.rs:930` anchors upward the same way),
  `align = ElementAlign::Start` (`popover.rs:236`), `on_dismiss = Some(cb(close))`
  (`popover.rs:250` — Escape and the outside tap both land here), and the
  default `sheet_on_phone = true` (`popover.rs:258`), which turns the panel
  into a bottom sheet below `Sm` — the right phone behaviour for a picker.
  With `target = None` it renders empty rather than panicking
  (`popover.rs:295`–`:297`), so gating on the open signal is safe.
- **Tabs.** Inside the popover, `idea_ui::Tabs`
  (`idea-ui …/src/lib.rs:306`; `TabsProps` at `…/components/tabs.rs:458`):
  `tabs = signal(vec![Tab::new("emoji", "Emoji"), Tab::new("sticker", "Stickers")])`
  (`Tab::new` at `tabs.rs:423`, the prop at `:468`),
  `active = signal("emoji")` (`tabs.rs:474`),
  `on_change = move |id| …` (`tabs.rs:477`), the default
  `TabIndicator::Underline` (`tabs.rs:481`), and `fill = true`
  (`tabs.rs:487`) so the strip spans the popover. Tabs is pure chrome: the
  caller owns the active state and renders the matching content itself
  (`tabs.rs:545`–`:548`).
- **Content.** Each tab is a wrapping grid (`FlexWrap`, already imported at
  `crates/chat/src/composer.rs:17`) of `idea_ui::Image` cells
  (`ImageProps`: `src`, `alt`, `width`, `height` —
  `…/components/image.rs:53`–`:70`), read from the store:
  `s.read(|st| st.spaces.get(&space).map(|sp| sp.emoji.clone()))` — the
  snapshot maps, no verb call. A cell shows the picture at its `url` (once
  the build order's step 1 puts it on the record) with the `:name:` under it.
- **Emoji pick.** Insert `:name: ` into the draft the way the mention
  completion writes into it (`crates/chat/src/composer.rs:255`–`:265`), then
  refocus through the stored handle (`BOXES` at `crates/chat/src/composer.rs:31`,
  `focus` at `:45`). On send, `:name:` is converted to the stored
  `<:name:id>` token through the space's name→id map — the token form is
  what the server preserves verbatim (`crates/chat-model/src/text.rs:787`–`:795`:
  `token_at` knows only `<@`, `<#`, `<%`, so a colon token is never a
  mention and survives whole). An unknown name is left as typed text.
- **Sticker pick.** Sends at once, like a sticker button in any chat app:
  `crate::forms::session(chat_api::messages::send(channel, String::new(), None, vec![], Some(id)), …)`
  (`crates/chat/src/composer.rs:291` is the call to extend; the empty body
  is allowed because of `crates/chat-api/src/messages.rs:150`), errors
  through `crate::forms::toast` (`crates/chat/src/forms.rs:127`).

## Rendering

- **Today.** `MessageRow` (`crates/chat/src/message.rs:402`) draws the body
  through `Body` (`crates/chat/src/message.rs:365`): `text::parse`
  (`crates/chat-model/src/text.rs:360`) into blocks, `runs()`
  (`crates/chat/src/message.rs:290`) into `TextRun`s, and `paragraph()`
  (`crates/chat/src/message.rs:342`) into one styled-text node. A
  `:name:`/`<:name:id>` in a body renders as literal text today, and a
  message's `sticker` id is never read.
- **`:name:` pictures.** `TextRunStyle` is text-only — font, size, colour,
  background, underline
  (`runtime-shared-6.12.0/src/styled_text.rs:64`–`:72`, the version the
  workspace pins) — so an inline image
  cannot live inside a styled-text node. The paragraph becomes a row:
  split each paragraph's runs on `<:name:id>` (the pure splitter is build
  step 2) and lay out a `FlexWrap` row of styled-text segments interleaved
  with `Image` cells about 22 px tall, `src = platform::absolute(&url)`
  (`crates/chat/src/platform.rs:53`; the `Image` precedent in a message is
  `FileView`, `crates/chat/src/message.rs:533`, `:550`). A name the space no
  longer has — the emoji was deleted, which leaves old messages as plain
  text (`docs/expressions.md`, Decisions) — renders the token's literal
  text, never a broken picture.
- **Sticker messages.** `MessageRow` reads `msg.sticker`
  (`crates/chat-model/src/domain.rs:371`): `Some(id)` looks the sticker up
  in the space's map and draws its image (about 160 px, the picture keeps
  its shape as `FileView` does, `crates/chat/src/message.rs:540`–`:547`) in
  place of the body; the body may be empty alongside it
  (`crates/chat-api/src/messages.rs:150`). A deleted sticker's id is gone
  from the map (`crates/chat-model/src/live.rs:248`–`:252` restates the
  whole set), so the row draws nothing for it — the message stands with
  whatever body it has.

## Manage screen

- **The gate is a different bit.** The settings sidebar shows the space
  sections behind `manages_space`, which checks `ManageSpaceSettings`
  (`crates/chat/src/settings.rs:173`, `:187`–`:193`; `crates/chat/src/store.rs:245`–`:247`).
  Expressions are gated by `ManageExpressions` (`crates/chat-model/src/perms.rs:96`,
  `:132`) — the verbs each check it themselves
  (`crates/chat-api/src/spaces.rs:400`, `:427`, `:448`, `:469`, `:499`,
  `:521`). The new link is gated on
  `perms::has(st.my_permissions(space), Permission::ManageExpressions)`
  (`State::my_permissions`, `crates/chat-model/src/live.rs:425`), next to
  the existing space links (`crates/chat/src/settings.rs:187`–`:193`).
- **The page.** A new `SpacePage::Expressions`
  (`crates/chat/src/store.rs:82`–`:87`), its link in the space section and
  its match arm in `SettingsBody` (`crates/chat/src/settings.rs:203`–`:211`).
  The page is the same `Tabs` strip as the picker — Emoji and Stickers —
  over one row per record: preview `Image` (the `url` from step 1), the
  name, and for a sticker its description
  (`crates/chat-model/src/expressions.rs:29`).
- **Add.** The upload pattern is already on the page family: `SpaceOverview`
  picks an image, uploads it and fires the verb
  (`crates/chat/src/settings.rs:430`–`:447`). Here: `crate::uploads::pick(true, false)`
  (`crates/chat/src/uploads.rs:9`), `crate::uploads::upload(file, Purpose::Emoji)`
  (`crates/chat/src/uploads.rs:23`; the purpose exists end to end —
  `crates/chat-api/src/files.rs:29`, `:60`), then
  `chat_api::spaces::create_emoji(space, name, a.id)`
  (`crates/chat-api/src/spaces.rs:394`) or `create_sticker` (`:463`) with a
  name field checked client-side by `emoji_name_ok` / `sticker_name_ok`
  (`crates/chat-model/src/expressions.rs:49`, `:56`) before the call. Show
  the count against `EMOJI_MAX` / `STICKER_MAX` (`:37`, `:41`) and disable
  the add button at the limit.
- **Rename and delete.** `rename_emoji` / `rename_sticker`
  (`crates/chat-api/src/spaces.rs:421`, `:493`) from an inline field, and
  `delete_emoji` / `delete_sticker` (`:443`, `:516`) behind a confirm.
  Server refusals are user-facing sentences
  (`crates/chat-api/src/spaces.rs:401`, `:449`, …), shown through
  `crate::forms::toast` (`crates/chat/src/forms.rs:127`) or the form error
  slot as the other pages do.
- **No refetch.** Every write republishes the set
  (`crates/chat-api/src/spaces.rs:30`, `:37`), the restatement folds into
  the store (`crates/chat-model/src/live.rs:243`–`:252`,
  `crates/chat/src/store.rs:371`), and the page and the picker read the
  same maps — they update themselves.

## Build order

Six steps, each one or two files (step 1 carries three mechanical test
literals), each proven from `/root/idea-chat`. The two client proofs are
the ones the repo already uses (`tools/check-all.sh`):

- `env RUSTFLAGS=--cfg=web_sys_unstable_apis cargo check --target wasm32-unknown-unknown -p chat -q`
- `cargo test -p chat --lib`

1. **Put the image url on the wire.** Add `url: String`
   (`#[serde(default)]`, the precedent of the space maps at
   `crates/chat-model/src/domain.rs:153`–`:156`) to `Emoji` and `Sticker`
   (`crates/chat-model/src/expressions.rs:12`, `:25`), and fill it in
   `crates/chat-db/src/spaces.rs`: `emoji()` (`:382`) and `stickers()`
   (`:433`) join `attachments` for the object key and run it through
   `chat_db::file_url` (`crates/chat-db/src/messages.rs:102`), as the
   message reader already does (`crates/chat-db/src/messages.rs:116`);
   `create_emoji` / `create_sticker` (`:395`, `:443`) return it too. The
   three `Emoji`/`Sticker` literals in `crates/chat-model/src/live.rs`'s
   tests (`:1150`, `:1158`, `:1167`) take the field.
   Proof: `cargo test -p chat-model --lib`, `cargo check -p chat-db`, and
   with a database set in `CHAT_TEST_DATABASE_URL` (the test skips without
   it, `crates/chat-db/tests/db.rs:12`–`:14`),
   `cargo test -p chat-db --test db`.
2. **The pure helpers.** New `crates/chat/src/expressions.rs`: convert
   `:name:` bodies to `<:name:id>` tokens against a name→id map (unknown
   names stay text), and split a rendered run into text and emoji-token
   parts for the message row — both pure, both unit-tested at the edges
   (unknown name, token inside code, adjacent tokens). Register
   `mod expressions;` in `crates/chat/src/lib.rs:10`–`:31`.
   Proof: `cargo test -p chat --lib expressions`.
3. **The picker opens.** `crates/chat/src/composer.rs`: the `SMILE`
   `IconButton` with `bind_to`, the `Popover` above the box with the real
   props (`target`, `side`, `align`, `on_dismiss`), the two-tab `Tabs`, and
   the emoji grid from the store's space maps.
   Proof: the wasm check.
4. **The send path.** `crates/chat/src/composer.rs`: convert `:name:` on
   send through step 2's helper against the space's emoji map; a sticker
   pick sends `messages::send(channel, "", None, vec![], Some(id))`
   (`crates/chat-api/src/messages.rs:98`–`:103`) through
   `crate::forms::session` (`crates/chat/src/forms.rs:137`) with errors
   toasted.
   Proof: the wasm check, then `cargo test -p chat --lib`.
5. **Rendering.** `crates/chat/src/message.rs`: `Body`/`paragraph` split on
   emoji tokens into a wrapping row of styled-text segments and `Image`
   cells (step 2's splitter); `MessageRow` draws `msg.sticker` as an image
   when the space has it.
   Proof: the wasm check, then `cargo test -p chat --lib`.
6. **The manage screen.** `crates/chat/src/store.rs` (the
   `SpacePage::Expressions` variant, `:82`) and
   `crates/chat/src/settings.rs` (the gated link at `:187`, the match arm
   at `:203`, and the page with add/rename/delete against the eight verbs).
   Proof: the wasm check, then `cargo test -p chat --lib`.

After the six steps, nothing in `chat-api` changes: the eight verbs, the
restatement events, the migration and the upload purposes all exist. The
whole change is one wire field (`chat-model`), the db join that fills it
(`chat-db`), and the client's picker, rendering and manage page.
