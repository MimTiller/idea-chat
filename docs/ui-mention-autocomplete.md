# Mention picker: idea-ui `Autocomplete` vs the composer's `MentionPicks`

A read-only study: could idea-ui 24.8.0's `Autocomplete` replace the composer's
hand-built mention picker, or wrap it? Checked out at `06d848b` on `ui-night`.
Every `crates/...rs:LINE` below was opened and read; every `idea-ui` line refers
to `idea-ui-24.8.0/src/components/<file>.rs` in the cargo registry source.
The sibling study, `docs/ui-components-map.md`, reached the same conclusion for
`Autocomplete` in one row; this document answers the five questions in full.

## What the composer does today

The composer's message box is a raw `text_area` primitive, not idea-ui's
`Textarea`: idea-ui's `Textarea` takes no key handler (`TextareaProps` in
textarea.rs:90-189 has none — it forwards `value`, `on_change`, `field_ref`,
adornments and focus, nothing else), and Enter-to-send needs one. So
crates/chat/src/composer.rs:374-392 builds the primitive directly, with
`.on_change` (composer.rs:380), `.on_key_down` (composer.rs:381) and the
1-to-10-row growth (composer.rs:383-384).

How a mention opens, filters and closes:

- The query is NOT caret-based. `chat_model::text::mention_query`
  (crates/chat-model/src/text.rs:600-605) takes the LAST `@` anywhere in the
  draft (`rfind('@')`, text.rs:601), requires a whitespace-or-start before it
  (text.rs:602), and takes the rest as the word if every char is a handle char
  and it fits `HANDLE_MAX` = 32 (text.rs:30, 604). The caret position is never
  consulted — the `text_area` handle cannot read it anyway: `TextAreaHandle`
  exposes only `focus`, `blur`, `select_all` and `insert_text`
  (runtime-shared-6.12.0/src/primitives/text_area.rs:40-61, the version pinned
  in Cargo.lock), with no caret or selection-offset getter.
- The candidate list is a memo over the channel's member list (audience,
  crates/chat/src/composer.rs:211-224), filtered by handle prefix OR display
  name substring, sorted by handle-prefix-first then length, truncated to 6
  (crates/chat/src/composer.rs:225-238). It is pure local store data; nothing
  is fetched.
- Rows render through `MentionPicks` (crates/chat/src/composer.rs:486-503),
  shown only while the list is non-empty (composer.rs:446-448), floating over
  the box via the `PickerSlot` stylesheet (composer.rs:158-168, absolute,
  `bottom: 100.0`). The doc comment at composer.rs:479-484 states why it is
  not an idea-ui `Menu`: a Menu lays a dismiss catcher over the page and its
  rows take focus, while this list must leave the caret in the text area.
- Each row is a `MenuItem` (crates/chat/src/composer.rs:519-525) with
  `leading = PersonAvatar` (composer.rs:523; `PersonAvatar` at
  crates/chat/src/bits.rs:94-128), `label` = display name, and
  `trailing = @handle` (composer.rs:524). `MenuItem` accepts arbitrary
  `leading`/`trailing` Elements and a reactive `active`
  (menu.rs:548-561), which is how the avatar and the keyboard highlight ride
  along. Rows carry no role colour today — role colours exist in the model
  (chat-model/src/domain.rs:97, 0xRRGGBB) but are not drawn in mention rows
  or anywhere in `crates/chat/src` today.
- Keys live in the composer's `on_key` (crates/chat/src/composer.rs:336-373),
  and only while the list is non-empty: ArrowDown/ArrowUp move the highlight
  with wraparound (composer.rs:343-350), Enter or Tab completes (composer.rs:351-355).
  Escape does NOT close the picker — it only cancels a reply
  (composer.rs:363-370); the picker closes on its own when the query stops
  matching, and every keystroke re-seeds the highlight to 0 (composer.rs:331).
  With no matches, Enter sends and Shift+Enter newlines (composer.rs:359-362).
- Completing splices `@handle ` into the draft at the `@`'s position, rewrites
  the kept draft, resets the highlight and refocuses the text area
  (composer.rs:252-266).

## What idea-ui Autocomplete offers

`Autocomplete` (autocomplete.rs:715) is a self-contained combobox: its own
`text_input` (autocomplete.rs:995), a chevron (autocomplete.rs:1103-1128),
an anchored dropdown panel (autocomplete.rs:1248-1258, `AnchorTarget::from`
the component's OWN wrapper, `ElementSide::Below`) or a phone sheet, and
single- or multi-select commit modes. Answers to the five questions:

1. Can it open from an `@` typed in the middle of a multi-line Textarea, at
   the caret? No. Two hard facts. First, `AutocompleteProps`
   (autocomplete.rs:398-520) has no prop for an external input, no prop for a
   host-side query, and no anchor prop — the input is built inside
   (autocomplete.rs:995 `text_input(query, ...)`) and the dropdown anchors to
   that input's wrapper (autocomplete.rs:1248). There is nothing to attach to
   someone else's text area. Second, the open trigger is focus or a keystroke
   inside its OWN input (autocomplete.rs:1012-1040 opens on focus,
   autocomplete.rs:985-993 opens on typing); an `@` typed elsewhere is invisible
   to it. Even the "query" it filters is its own input's text
   (autocomplete.rs:787, 985-993). And the caret question is moot on our side
   too: neither the raw primitive's handle (text_area.rs:40-61) nor idea-ui's
   `Textarea` (`field_ref` binds the same handle, textarea.rs:147-152) can
   read a caret offset, so "at the caret" is not expressible with today's
   toolkit either — which is exactly why the composer scans the whole draft
   for the last `@` (composer.rs → text.rs:600-605 above).

2. Can each suggestion row be custom (avatar, name, role colour)? No.
   `SelectOption` carries only `id`, `label`, `description`, `group` and
   `test_id` (select.rs:429-449) — no leading/trailing element slots. Rows are
   drawn by the private `row()` (autocomplete.rs:1324-1366): a label plus an
   optional muted description line (autocomplete.rs:1349), styled by
   `SelectStyles::option()` (autocomplete.rs:1356). There is no prop, slot or
   hook for an avatar or a coloured name; `header`/`footer` slots
   (autocomplete.rs:456-465) are pinned strips above/below the rows, not per
   row. The composer's rows today are richer than what `Autocomplete` can
   render: `MenuItem` takes arbitrary `leading`/`trailing` Elements
   (menu.rs:556-558), which is how `PersonAvatar` and the `@handle` caption
   get in (composer.rs:519-525).

3. Does it handle arrow keys, Enter and Escape the way MentionPicks does?
   It has all three, but with different semantics. ArrowDown/ArrowUp move the
   keyboard cursor (autocomplete.rs:1044-1064) — same idea as
   composer.rs:343-350, except Autocomplete clamps at the ends
   (autocomplete.rs:1056 `.min(len - 1)`, autocomplete.rs:1062
   `saturating_sub`) instead of wrapping. Enter commits the cursor row by
   firing `on_change` with the option's id, setting the input text to the
   option's label and closing (autocomplete.rs:1065-1083, commit at
   autocomplete.rs:850-870) — the composer instead splices `@handle ` into
   the multi-line draft at the `@` (composer.rs:252-266) and keeps typing;
   Autocomplete has no notion of a splice point, and its `value` is a single
   `Signal<String>` (autocomplete.rs:404). Escape closes and REVERTS the text
   to the committed selection's label (autocomplete.rs:1084-1092, revert at
   autocomplete.rs:894-905) — the composer has no committed selection to
   revert to, and that revert would clobber a draft being typed. Tab does not
   commit in Autocomplete (its key match has no `"Tab"` arm,
   autocomplete.rs:1043-1094); the composer completes on Tab
   (composer.rs:351). And the close-on-blur rule (autocomplete.rs:1003-1040)
   has no counterpart: any blur — tapping away, the phone keyboard going up —
   dismisses and reverts.

4. Can suggestions be filled asynchronously? Yes — this is the one place
   `Autocomplete` is ahead of what we have. The documented remote-rows mode
   (autocomplete.rs:32-50): pass `options` as a signal (`#[prop(reactive)]`,
   autocomplete.rs:421-423), `filter = false` so rows draw as given
   (autocomplete.rs:427-428), `on_query` to hear each keystroke and debounce
   there (autocomplete.rs:429-433, 985-993), and `loading` for an in-flight
   row drawn under the matches (autocomplete.rs:434-440, 1218-1220). The
   input is never rebuilt, so focus and typed text survive every list swap
   (autocomplete.rs:35-36). Our mention list does not need any of it — the
   audience comes from the local store in a memo (composer.rs:211-238) — but
   if mentions ever became a server search, this is the shape to copy, and
   `MentionPicks` could adopt the same `on_query`/`loading` pattern without
   changing shape.

5. What would break on touch screens? The phone path is a bottom sheet, not
   the anchored menu: `sheet_on_phone` defaults to `true`
   (autocomplete.rs:515-519), and below the `Sm` breakpoint an open becomes a
   sheet (picker_sheet.rs:29-43, `SheetChoice::now`). In sheet mode the
   component's own input blurs itself and hands focus to a SECOND input at the
   top of the sheet (autocomplete.rs:1022-1028, sheet build at
   autocomplete.rs:1277-1296). Applied to a composer mention flow that means:
   on a phone, typing `@` would pop a separate search box away from the
   message you are writing, the message box goes inert while the sheet is up,
   and dismissing the sheet reverts its query (autocomplete.rs:1266-1275).
   The close-on-blur model (autocomplete.rs:1003-1040) is also brittle on
   touch: a blur from the soft keyboard, an app switch, or a tap on the sheet
   all dismiss-and-revert. Row presses themselves are fine on touch (rows are
   pressables, autocomplete.rs:1354) — the breakage is the focus hand-off and
   the revert, not the tap targets.

## Verdict

Keep `MentionPicks`. `Autocomplete` cannot take over this widget: it owns its
input (autocomplete.rs:995, props at autocomplete.rs:398-520 — no external
input, no host query, no anchor prop), so it can never open from an `@` typed
in the composer's multi-line `text_area`; its rows cannot carry the avatar or
the `@handle` caption the picker shows today (select.rs:429-449,
autocomplete.rs:1324-1366); and its commit/escape model replaces the input's
whole text with one committed label (autocomplete.rs:850-870, 894-905) instead
of splicing `@handle ` into a draft at the `@` (composer.rs:252-266). A wrap
does not help either: a wrapper would still face the same props struct, and
would add a second input or a focus-stealing sheet on phones
(autocomplete.rs:1022-1028, picker_sheet.rs:42-43) on top of the caret-less
text area the composer already runs (composer.rs:374-392).

What `MentionPicks` already does that a replacement would have to re-earn:
open purely from draft text with the caret left where it is
(text.rs:600-605, composer.rs:479-484), rich rows via `MenuItem`
(composer.rs:519-525), wrap-around arrow keys that only intercept while the
list is open (composer.rs:336-358), and a splice-complete that keeps the rest
of the message intact (composer.rs:252-266). If idea-ui ever grows an
`Autocomplete` with an external-input mode, per-row slots and a splice
commit, the decision is worth revisiting; until then the hand-built picker is
the smaller, more correct widget. The one idea worth borrowing regardless is
the async-rows contract (autocomplete.rs:32-50): `options` as a signal,
`on_query` for the fetch, `loading` for the in-flight row — it costs nothing
today and is the shape a server-side mention search would need.
