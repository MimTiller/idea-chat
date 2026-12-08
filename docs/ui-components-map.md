# idea-ui component map

A read-only study: which hand-built widgets in `crates/chat` an idea-ui 24.8.0
component could replace, and which idea-ui components the app does not use yet.
Checked out at `ba15260` on `ui-night`. Every `crates/...rs:LINE` below was
opened and read; every prop name comes from the idea-ui source file named in the
row (`idea-ui-24.8.0/src/components/<file>.rs`). Fit is `good`, `partial` or
`no` — and where a component does NOT fit, the missing prop is named plainly.

## Hand-built widgets we could replace

| Component | What it replaces or helps with | Where | Props we would set | Fit |
| --- | --- | --- | --- | --- |
| `Alert` | The composer's `Banner` (a reply-in-progress strip: a `Typography` label plus a cancel `Action`). `Alert` has a `action` slot for the trailing button and a `close` affordance (`AlertClose::Custom`) where the strip's `Action(icon = X)` lives. | crates/chat/src/composer.rs:119 (style), used at crates/chat/src/composer.rs:451 | `title = rx!(...)`, `action = Some(ui! { Action(icon = X, ...) })`, `variant = variant::Ghost`, `tone = tone::Neutral` | partial — `Alert` is a tinted message box, not a flat row with a bottom border; its surface treatment and padding differ from the strip, and there is no prop for a 1px bottom rule. |
| `Alert` | The overlays `Banner` (the floating "Reconnecting…" strip). It already draws an `Alert`-shaped `Tag` with a `Spinner` leading, inside an absolutely positioned wrapper. | crates/chat/src/overlays.rs:73 (style), used at crates/chat/src/overlays.rs:95 | `title = "Reconnecting… messages will catch up".to_string()`, `tone = tone::Warning`, `variant = variant::Soft`, `icon = AlertIcon::Custom(...)` | partial — `Alert` renders in normal flow, not `Position::Absolute` at `top: 10.0` spanning the window; there is no position or `top` prop, so the floating placement stays hand-built around it. |
| `Divider` | The `Pill` marker on a space tile: an absolutely positioned 4px-wide bar whose height animates between unread (8px) and selected (36px). A `Divider` with `axis = DividerAxis::Vertical` is a 1px-wide rule, so the width is already wrong. | crates/chat/src/nav.rs:257 (style), used at crates/chat/src/nav.rs:357 | `axis = DividerAxis::Vertical` | no — `Divider` has exactly one prop (`axis`, divider.rs:52): no width, no height, no background override and no animated height variant, so the 4px bar and its 8→36px transition cannot be expressed. |
| `Card` | `Empty` / `EmptyBox`: a centred column with a disc icon, a title, a body line and an optional action. `Card` supplies the surface and padding, but not the centring or the icon disc. | crates/chat/src/bits.rs:273 (`EmptyBox`), crates/chat/src/bits.rs:317 (`Empty`) | `padding = CardPadding::Md`, children = the `EmptyMark` disc + `Typography` + `Button` | partial — `Card` has no centring prop (`align`/`justify` live on `Stack`, not `Card`), and no icon-disc slot; the hand-built `EmptyMark` stylesheet stays either way. |
| `Autocomplete` | `MentionPicks`: the people list floating over the composer, filtered by what follows `@`. `Autocomplete` is a text input with a filtered menu — a different shape from a list overlaid on an existing text area. | crates/chat/src/composer.rs:486 | `options`, `on_query`, `filter = false`, `max_width` | no — `Autocomplete` owns its own `text_input` (autocomplete.rs:398 has no prop for an external input), and the mention list must leave the caret in the composer's text area while arrow keys drive the highlight; the code comment at crates/chat/src/composer.rs:481 says exactly why it is not a `Menu`. |
| `Collapsible` | The category fold lines in the space nav: a `Tap` row toggling a chevron and a `BTreeSet<Id>` of folded categories, with a folded category still showing the channel you are in. | crates/chat/src/nav.rs:534 (the fold logic), crates/chat/src/nav.rs:666 (`CategoryLine`) | `title = rx!(name.get())`, `value = <open signal>`, `on_change`, `chevron_side = CollapsibleChevronSide::Start`, `trailing = Some(ui! { Action(icon = PLUS, ...) })` | partial — `Collapsible` owns one boolean `value` per instance (collapsible.rs:347), while the nav folds many categories through one shared `Signal<BTreeSet<Id>>` (crates/chat/src/nav.rs:533); its header is also a full-width overline row, not the 12px chevron + uppercase caption at crates/chat/src/nav.rs:693. |
| `Progress` | The `Spinner` placeholders while a channel's older messages load. `Progress` has `ProgressMode::Indeterminate` (an endless sweep) and `Simulated` (a loader that creeps toward full) for unknown-duration work. | crates/chat/src/channel.rs:148 (`Older` style), crates/chat/src/channel.rs:472 (the `Spinner`) | `mode = ProgressMode::Indeterminate`, `size = ProgressSize::Sm`, `cap = ProgressCap::Rounded` | no — `OlderPager` swaps a `Spinner` for a `Button` on completion (crates/chat/src/channel.rs:471-475); a 1px-tall bar in a row that is about to become a button is a worse fit than the spinner already there, and `Progress` has no spinner mode. |

Note on the last row: the `MessageSkeleton` rows at crates/chat/src/bits.rs:388
(used at crates/chat/src/channel.rs:248 and crates/chat/src/channel.rs:432) are
NOT hand-built — each row is three idea-ui `Skeleton` components (a disc and
two text lines) inside a hand-built `SkeletonRow`/`SkeletonLines` stylesheet.
The `Spinner` placeholder the study was asked about is the `OlderPager`'s, in
channel.rs.

## idea-ui components we do not use yet

None of the eight below appears anywhere in `crates/chat/src` today
(`Popover`, `HoverCard`, `Tabs`, `Switch`, `Checkbox`, `Collapsible`, `Table`,
`Progress` each have zero call sites).

| Component | What it replaces or helps with | Where it would go | Props we would set | Fit |
| --- | --- | --- | --- | --- |
| `Popover` | The profile card, which today is a full `Modal` (360px) over whatever is on screen, opened from a message's avatar or name. A popover anchors to the trigger instead and has no scrim. | crates/chat/src/overlays.rs:527 (`ProfileCard`), trigger at crates/chat/src/message.rs:459 | `target = Some(AnchorTarget::from(anchor))`, `side`, `align = ElementAlign::Start`, `on_dismiss = Some(cb(move \|\| ui.profile.set(None)))`, `min_width = 320.0` | good — `AnchorTarget::from(anchor)` is the same wiring the space menu already uses at crates/chat/src/nav.rs:632, and `target: Option<AnchorTarget>` (popover.rs:231) tolerates the trigger mounting a frame late. The gap: `Popover` has no width prop beyond `min_width` (popover.rs:245), so a fixed 360px card becomes a minimum. |
| `HoverCard` | Message hover: the row's tools and the "open profile" tap target. A hover card would show the author's details on hover instead of behind a tap. | crates/chat/src/message.rs:419 (`hovered` signal), tools row at crates/chat/src/message.rs:498 | `content = move \|\| ui! { ProfilePanel(user = ...) }`, `open_delay_ms`, `close_delay_ms`, `side = ElementSide::End` | partial — `HoverCard` wraps its own trigger as `children` (hover_card.rs:202) and opens on hover/long-press, but the row's tools are already driven by a `on_hover` signal (crates/chat/src/message.rs:443) and must not steal the row's own presses; `HoverCardProps` has no prop to hand the hover back to the host. |
| `Tabs` | The settings sidebar: `PageLink` rows driving a `Signal<Settings>` page, with the active one highlighted. | crates/chat/src/settings.rs:221 (`PageLink`), list at crates/chat/src/settings.rs:183 | `tabs = signal(vec![Tab::new("profile", "Profile"), ...])`, `active = rx!(page.get()...)`, `on_change = move \|id\| page.set(...)` | no — `Tabs` renders a horizontal strip that "must sit in a HORIZONTAL scroll_view" (tabs.rs:975) and its `active` is a `Reactive<String>` tab id (tabs.rs:474); the settings sidebar is a vertical list of `ListItem`s keyed on a `Settings` enum, and `TabsProps` has no vertical or list-mode prop. |
| `Switch` | The theme choice, today a two-option `SegmentedControl` (Light/Dark) over `Signal<bool>`. A switch is the same boolean with less chrome. | crates/chat/src/settings.rs:374 (`AppearancePage`), control at crates/chat/src/settings.rs:380 | `label = Some("Dark".to_string())`, `value = rx!(ui.dark.get())`, `on_change = move \|v: bool\| ui.dark.set(v)`, `accessibility_label = Some("Dark theme".to_string())` | good — `Switch` is a controlled `Signal<bool>` (switch.rs:219) and `ui.dark` is already `Signal<bool>`; `accessibility_label` (switch.rs:249) names it when the visible label sits outside. The trade is honest: a switch hides the "light" half, so the pair reading is lost. |
| `Checkbox` | Selecting several members at once in the members list, to remove or change roles in one go. | crates/chat/src/settings.rs:478 (`SpaceMembers`), row at crates/chat/src/settings.rs:563 | `value = <per-user signal>`, `on_change`, `accessibility_label = Some(format!("Select {name}"))`, `size = CheckboxSize::Sm` | partial — the list renders one `ListItem` per user with its own `Select` and remove `Action` (crates/chat/src/settings.rs:563-582); `Checkbox` has no group/parent binding, so the tri-state "select all" header that `Table` gets from `selection` (table/mod.rs:955) would have to be hand-built. |
| `Collapsible` | Long settings pages (the members list, the devices list) that could fold away. | crates/chat/src/settings.rs:478 (`SpaceMembers`), crates/chat/src/settings.rs:390 (`DevicesPage`) | `title`, `value = signal(open)`, `on_change`, `transition = CollapsibleTransition::Snap` | partial — the settings pages are flat lists inside one scrolling body (crates/chat/src/settings.rs:200); folding them adds a click before the content and the pages are already short. `Collapsible` also has no prop for a section count in its header beyond a custom `header` element (collapsible.rs:336). |
| `Table` | The members list as columns (name, role, actions) instead of stacked `ListItem` rows, with a selection column and a pager. | crates/chat/src/settings.rs:496 (the `for user in members` loop) | `columns = vec![TableColumn::new("name").label("Name"), TableColumn::new("role").label("Role"), TableColumn::actions("menu")]`, `selection = Some(selected)`, `empty = Some("Nobody yet".to_string())`, `variant = TableVariant::Plain` | partial — the data is a `Vec<Id>` of members read out of the store (crates/chat/src/settings.rs:484), not a row model, so each cell's content is hand-built anyway; and `Table` is a wide-screen component with `TableCards` as its phone form, where `ListItem` already reflows. |
| `Progress` | Upload progress for attachments in the composer. | crates/chat/src/composer.rs:530 (`PendingUpload`), the `Sending` arm at crates/chat/src/composer.rs:538 | `mode = ProgressMode::Indeterminate`, `size = ProgressSize::Sm`, `tone = tone::Primary` | no — the upload path never reports a fraction: `crate::uploads::upload` (crates/chat/src/uploads.rs:23) awaits `begin_upload` then `finish_upload` with no progress callback, so only `Indeterminate` or `Simulated` are available and there is no `value` to drive. `ProgressMode::Value` needs a `Reactive<f32>` the app cannot supply. |

## Recommended order

1. `Switch` for the theme control (crates/chat/src/settings.rs:380). One
   boolean, one signal that already exists, and `accessibility_label` covers
   the label sitting outside the control. The smallest complete change here.
2. `Popover` for the profile card (crates/chat/src/overlays.rs:527). The
   anchor wiring is already proven by the space menu at
   crates/chat/src/nav.rs:632, and it removes a full-screen scrim from a
   two-line card. Accept that `min_width` replaces the fixed 360px.
3. `Alert` for the composer's reply strip (crates/chat/src/composer.rs:451).
   Its `action` slot takes the cancel button verbatim. Do the overlays
   `Banner` (crates/chat/src/overlays.rs:95) second only if the floating
   placement can live outside `Alert`; it cannot go inside.
4. `Checkbox` per member in the members list
   (crates/chat/src/settings.rs:496), with `Table` only if bulk selection
   becomes a real feature — the selection column and phone card form come
   with it, but so does a row model the store does not have.
5. `Collapsible` for category folds (crates/chat/src/nav.rs:666) last among
   the replacements: the shared `BTreeSet<Id>` fold state and the
   "still show the channel you are in" rule at crates/chat/src/nav.rs:544
   are behaviours `Collapsible` has no prop for, so it would wrap the
   existing logic rather than replace it.

Not worth doing: `Tabs` (vertical list, enum-keyed state), `HoverCard` (the
row already owns its hover signal), `Progress` for the older-messages pager
(a spinner is the right control for a swap-to-button row), and `Autocomplete`
for mentions (it owns its input; the mention list must not).
