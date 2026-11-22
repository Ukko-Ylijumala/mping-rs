# TUI rendering pipeline & layout

The TUI is built on Ratatui + Crossterm. Rendering is driven by the main
async loop in `src/main.rs` and laid out by `AppLayout` in `src/ui/tui.rs`.
Two things make this not-completely-naive: a viewport-only data gathering
pass and a "columns can grow but never shrink" sizing policy. The table
itself is minitui's `GridTable`, which was generalised from this app's
table and keeps both; the plumbing around it (terminal guard, popups, log
view, the dialog's form) comes from the same shared `minitui` crate.

## The main loop

```text
loop {
    tokio::select! {
        biased;
        _   = app.shutdown.cancelled()       => break,
        true = app.is_quitting_async()       => break,  // flag-only fallback
        true = tui.ui_refresh_elapsed_async() => render,
        _   = app.key_event.notified()       => immediate render,
        _   = tick.tick()                    => no-op
    }
}
```

Found at `src/main.rs:488-507`. The `biased` ordering is important: we
always check quit first, then the next scheduled refresh, then the
"keyboard nudged us, redraw now" path. The 5 ms sleep after the
keyboard-driven branch (`main.rs:503`) prevents busy-looping on a stream
of key events.

The `key_event.notified()` branch does **not** call
`ui_schedule_next_refresh()` — it draws immediately without resetting the
refresh ticker. That way a burst of keystrokes doesn't push the natural
refresh schedule out into the future.

## `gather_target_data` — viewport-only formatting

The TUI table can contain thousands of rows, but only a few dozen are
ever visible. `gather_target_data(state, tui, all)` (`main.rs:126-150`)
exploits this: when `all == false` (the live render path), it formats
only the rows currently inside the viewport, and the table is then
rendered from exactly those rows.

Which rows those are is decided *before* anything is formatted or drawn,
by the table's state, a `minitui::GridState` (`AppLayout::grid`). Its
`cursor` (a `ListCursor`) keeps the selected row and the scroll offset
across frames. `TuiState::window(len)` calls `grid.cursor.window(len, rows)`:
the selection is clamped to the list (targets may have been removed), the
offset moved just enough to keep it in view, the last page kept full, and
the range of rows to show returned. (Ratatui's own `TableState` only
settles its offset *during* render, i.e. after the rows were gathered; this
app used to predict that offset by mirroring Ratatui's arithmetic, and to
pad the list with empty rows so the indices lined up.) `render_frame` hands
those rows to the `GridTable` as `.windowed(num_tgts)`: it draws them as
they are, finds the selected row by its place among them, and leaves the
cursor alone. The state also holds the selected column (`grid.column()`,
which Shift+↑/↓ sorts by).

A row is a `minitui::TableRow`: a `Line` per column and one style for the
whole row (dim for a paused target, red for an unreachable one). The style
covers the gaps between the columns too.

`all == true` formats every row. Nothing uses it at the moment: the final
stdout dump after teardown prints only the rows that were visible in the
TUI, which is exactly what the window path gathers.

Formatting itself happens in `format_row` (`main.rs:77`), which takes
`StatsSnapshot::new_from(&tgt, timeout)` first (one short read lock) and
then does all the string work outside the lock — see the lock-discipline
note in [shared-state](shared-state.md).

## The RTT graph and its jitter overlay

The selected-target chart plots two datasets: the recent RTT samples
(cyan) and a |ΔRTT| jitter band (yellow). The y-axis usually starts at
the rounded-down minimum RTT, where raw millisecond-scale deltas would
sit off-scale below the floor — and the RTT line itself wanders near its
minimum, so the bottom is crowded too. The jitter band is therefore
**inverted and hung from the chart ceiling**: each point is
`max_axis − |ΔRTT|` (clamped to the floor). Calm links draw a flat line
along the top edge; jitter events drip downward from it at true ms
scale. The band is raw per-sample deltas, deliberately unsmoothed — the
smoothed RFC 3550 jitter *number* lives in the info text above (see
[latency-window](latency-window.md)).

## `AppLayout` and `maybe_update`

`AppLayout` (`src/ui/tui.rs:106-294`) owns every `Rect` the renderer
needs. The layout looks like:

```text
┌─────────────────────────────────────────────┐
│              > title (1 line) <             │
├──────────────────────────┬──────────────────┤
│                          │ info_upper       │
│                          │   ├ text (7)     │
│                          │   ├ graph (20)   │
│  table                   │   └ histo (11)   │
│                          ├──────────────────┤
│                          │ info_lower (7)   │
├──────────────────────────┴──────────────────┤
│ status_l         |           status_r (≥43) │
└─────────────────────────────────────────────┘
```

Plus three modal areas (`help`, `popup`, `input`) that overlay everything
else.

The table comes first: `render_frame` builds the `GridTable` from the
gathered rows and asks it how wide it wants to be (`measure`, column
spacing and borders included), and the info panes take what that leaves.
`maybe_update(frame_rect, tbl_width)` (`tui.rs:206`) is then called with
that width, once per render. It is a no-op when neither the frame area nor
the table's width has changed. When something does change:

- A frame-size change forces a full `update()` and recomputes every area.
- A table-width change recomputes the middle and info areas only.

`maybe_update` runs inside `draw`, i.e. *after* the row data has been
gathered against the layout's table height. So the layout is also sized
ahead of time wherever the size is known before a draw: `main` calls
`update()` with the terminal size right after creating the
`TerminalGuard` (otherwise the first frame would gather a window of zero
rows and render a blank table until the next refresh), and the keyboard thread
calls it on crossterm's `Event::Resize` and requests an immediate redraw
(otherwise a resize would sit unrendered until the next scheduled refresh,
and that frame would format the old viewport).

### Non-shrinking columns

Every column is a `Width::CONTENT` one (`table_column`, `tui.rs:462`): as
wide as its header and the widest cell it has ever been given, measured in
display columns. The `GridState` remembers those widths, so columns can
grow but never contract, and a momentarily long value (e.g. an error
message) doesn't cause the whole layout to twitch back to small the next
frame. The user can clear it by removing the offending target, and
`Delete` / `Ctrl-Delete` paths call `reset_table_widths()` explicitly
(`keyboard.rs:219, 236`) so the table can recompress after bulk
removals.

On a terminal narrower than the table, columns are left out rather than
squeezed, and the bottom border says how many: the debug-only `Seq` column
first, then the statistics from the right, the status, and the address
last (the `PRIO_*` constants in `tui.rs`). The selected column keeps its
index, so sorting by a hidden column still works.

## Statics with `LazyLock`

Ratatui widgets are cheap but not free — `Block`, `Paragraph`, and
`Dataset` allocate. The renderer caches the ones it reuses every frame as
`static LazyLock<Block>` / `static Paragraph` constants
(`main.rs:155-197`). Each frame clones the lazy template and customises
title / data, which avoids rebuilding immutable parts from scratch.

The render path also caches `tui.title` and `tui.columns` (the table's
column definitions, a header each) on `TuiState`, so they're built once at
startup.

## The selected-target detail pane

When a row is selected, the right-hand `info_upper` area shows the target
summary, an RTT line graph, and an RTT histogram (`main.rs:217-302`). The
graph and histogram pull from `get_recent_rtts_and_span(GRAPH_SAMPLES)` —
`GRAPH_SAMPLES = 180` (`pingdata.rs`), so at the default 1 s interval and
no loss the graph spans the last 3 minutes. Only answered probes produce
samples, so under loss the plotted samples cover more time than
samples × interval; `PingTargetInner` therefore keeps the send times of the
last `GRAPH_SAMPLES` answered probes (a small ring pushed in lockstep with
the latency window) and the x-axis label shows the real age of the oldest
plotted sample (`human_duration`, e.g. `-3m12s`). samples × interval is
only the fallback if no send time is available. The y-axis is rounded to one decimal place; values below
0.5 ms snap the lower bound to 0 for a cleaner baseline.

The `targets` read lock is dropped (`main.rs:236, 304`) before the chart
widgets are built, so the heavy widget construction doesn't keep the lock
held longer than necessary.

## Popups, dialogs, and z-ordering

The render order at the bottom of `render_frame` is intentional: title,
procinfo, info_upper, info_lower, status_line, then the popups. Later
draws overwrite earlier ones, so the help popup, the log popup, and the
add-target input dialog all land on top of the rest of the frame.
`render_popups` handles each modal in priority order; each clears the
cells beneath it so the layer below doesn't bleed through. All three are
minitui widgets:

- the add-target dialog is a `Form`, sized to its contents and centered in
  `AppLayout::input` (see [add-target-dialog](add-target-dialog.md));
- the text popup (event timeline, live traceroute) is a `TextView` and the
  log popup a `LogView` (see [logging](logging.md)), both in
  `AppLayout::popup`. They scroll by PageUp / PageDown through a `Scroll` /
  `LogScroll` kept in the layout, a page less a line at a time with the
  last page kept full, and say `lines a–b of N` in the bottom border when
  not everything is in view;
- help is a `HelpPopup` built once from `HELP_KEYS` (`TuiState::help`): it
  sizes itself to its text and centers itself in the frame. On a terminal
  too small for all of it, the list keys scroll it (`AppLayout::help_scroll`).

The scrollbar is the `GridTable`'s own: when the targets don't all fit,
it is drawn directly over the right border of the table area, gaining one
extra column of usable width, at the selected row's place in the list.

## `TerminalGuard` and signal interplay

Terminal entry / exit is handled by `TerminalGuard` (RAII) and the signal
handler, and a frame that fails to draw is logged rather than fatal — see
[signal-and-terminal](signal-and-terminal.md).

## File map

- `src/main.rs:69-150` — `make_targets`, `format_row`, `gather_target_data`.
- `src/main.rs:152-202` — `LazyLock` static widgets.
- `src/main.rs:213-500` — `render_frame` and `render_popups`.
- `src/main.rs:461-526` — the main loop.
- `src/ui/tui.rs:106-294` — `AppLayout` and `maybe_update`.
- `src/ui/tui.rs` (rest) — `TuiState`, `MutableLine`, the table's columns,
  popup contents. See related design docs for guard / dialog details.
