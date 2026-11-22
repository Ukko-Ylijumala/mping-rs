# Add-target input dialog

The `a` key opens a modal dialog for adding targets at runtime. It collects
addresses, exclusions, and a "start paused?" flag, then hands the strings
to `pinger::collect_and_spawn` to be parsed, resolved, and pinged — all
without blocking the keyboard or render loops.

## Pieces

| Type | Where | Role |
|---|---|---|
| `AddTargetDialog` | `src/ui/input.rs` | The dialog: a `minitui::Form` (two text fields, a checkbox, Submit / Cancel buttons) plus a `working` flag; renders as a `Widget` |
| `DialogAction` | `src/ui/input.rs` | `None` / `Redraw` / `Cancel` / `Submit { addrs, excls, paused }` — what the keyboard branch reacts to |
| `format_add_summary` | `src/ui/input.rs` | Turns an `AddOutcome` into the styled summary text |

The form is minitui's, which was generalized from this dialog (among
others): it owns the fields (each text field a `LineEditor` with readline
keys that scrolls to keep the cursor in view), the focus ring, the layout
and the rendering. What stays in `input.rs` is what the keys *mean* here
and the feedback below the fields.

## Routing & focus

When `tui.layout.read().input_visible` is true, `key_event_poll` routes
every key to `handle_input_dialog` except the global keys (Ctrl-C quits,
F1 toggles help, F12 toggles the log popup), PageUp/PageDown while a
text popup is open over the dialog (they page it), and the list keys
while the help popup is open and doesn't fit (they scroll it). That
helper calls `AddTargetDialog::on_key(key) -> DialogAction` and acts on
the result:

- `None` — no state change, don't even notify the render loop.
- `Redraw` — state changed (focus moved, character typed, paused
  toggled). Notify the loop.
- `Cancel` — Esc pressed (or Enter / Space on Cancel) → `close_top_overlay`,
  which closes help or the log popup first if one is on top of the
  dialog, and the dialog itself otherwise.
- `Submit { addrs, excls, paused }` — Enter (or Space) on the Submit
  button → parse the input, start the async work, keep the dialog open
  showing "working" until the summary arrives.

The focus order is a simple cycle: Addresses → Exclusions → Paused →
Submit → Cancel → Addresses. Tab / ↓ move forward, Shift-Tab / ↑
backward. Space toggles the Paused checkbox when focus is on it.

The form itself reports Enter as a submit from *any* field. `on_key`
narrows that down on purpose, by where the focus is:

- on the Submit button it submits,
- on the checkbox it toggles it, as Space does,
- in a text field it is a no-op — you can't accidentally submit by
  hitting Enter mid-typing; you have to move to Submit first.

The form's key hint is replaced accordingly (`INPUT_HINT`).

## Submit path — async, non-blocking

The Submit branch of `handle_input_dialog` (`keyboard.rs`):

```text
1. Split addrs/excls on whitespace/commas → Vec<String>.
2. If addrs is empty → dialog.refuse(..), redraw, nothing submitted.
3. Otherwise:
     dialog.submitted();   // working; clear both fields; focus Addresses
     app.spawn(async move {
         let outcome = pinger::collect_and_spawn(&app, &addrs, excl_opt, paused).await;
         dialog.finish(format_add_summary(&outcome, paused));
         key_event.notify_one();   // redraw
     });
```

The dialog stays open across submissions. DNS resolution and target
spawning happen in the background on the Tokio runtime, with per-target
progress messages written to the log (visible via F12, also from inside
the dialog), so a slow DNS lookup never freezes the UI. While a
submission is `working`, Enter on Submit is ignored (`on_key`), so only one
batch is in flight at a time; the user can already type the next batch.

`collect_and_spawn` (`src/pinger.rs`) does the full pipeline: parse the
strings via `collect_targets`, fold new name↔IP mappings into
`AppState::resolved`, build `PingTarget`s with current `TargetDefaults`,
add them (deduplicating against existing targets), and spawn a
`ping_loop` for each survivor. The returned `AddOutcome` is rendered into
the dialog's feedback area by `format_add_summary`.

### Feedback below the fields

One thing at a time, in the form's own slots:

- a refused submission (`refuse`): the reason in place of the key hint,
  the focus back on the addresses; gone with the next edit,
- "working" (`submitted`) and then the summary (`finish`): the form's
  note, between the fields and the buttons, word-wrapped. It stays until
  the next submission replaces it.

### Closing and reopening mid-submission

Esc only hides the dialog; the spawned task still writes its summary
into `TuiState::input_state`. `add_tgt_dialog_open` therefore calls
`AddTargetDialog::reopen`, which resets the dialog to default *unless* a
submission is still working. Resetting it would unblock a second submit
while the first is resolving, and the first batch's summary would then
land on the dialog as if it were the second's result.

## Size, place and cursor

The form sizes itself to its fields and feedback and centers itself in the
area it is rendered into: `AppLayout::input`, the frame at 75% width, so a
long summary wraps instead of stretching the dialog across the screen. On
a terminal too short for all of it, the fields show a page at a time
around the focus.

The focused text field shows its cursor as a highlighted cell; the
terminal's own cursor stays hidden, so nothing has to be positioned (or
kept from blinking through a popup drawn over the dialog).

## Overlays over the dialog

F1 (help) and F12 (log) can be opened on top of the input dialog: the
render order is dialog, then text popup, then help, so both draw above
it. The Cancel branch in `handle_input_dialog` goes through
`close_top_overlay`, which closes help, then the text popup, then the
dialog — Esc always dismisses the topmost overlay first. Opening the
dialog with `a` closes a text popup left open from before, since it would
otherwise cover the dialog.

## File map

- `src/ui/input.rs` — `AddTargetDialog`, `DialogAction`,
  `format_add_summary`.
- `src/ui/keyboard.rs` — routing (`key_event_poll`) and submit handling
  (`handle_input_dialog`).
- `src/ui/tui.rs` — `add_tgt_dialog_open` / `close` helpers and the
  `input` rect inside `AppLayout`.
- `src/pinger.rs` — the async pipeline the dialog submits to.
- `src/main.rs` (`render_popups`) — rendering.
- minitui: `form.rs` (`Form`, `Field`, `Focus`, `FormAction`), `editor.rs`.
