// Copyright (c) 2025-2026 Mikko Tanner. All rights reserved.
// Licensed under the MIT License or the Apache License, Version 2.0.
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::AddTargetDialog;
use crate::{
    args::MpConfig,
    logging::LogBuffer,
    macros::{delegate_read, delegate_write},
    pingdata::{PingTarget, TargetEvent},
    strings::*,
};
use miniutils::templater;
use minitui::{Column, GridState, HelpPopup, LogScroll, Scroll, Width};
use parking_lot::RwLock;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
};
use std::{fmt, ops::Range, sync::Arc, time::Duration};

const TBL_WASTED_ROWS: u16 = 3; // borders + header
const TBL_COLSPACING: u16 = 2; // cells between two table columns

/*
Which table columns give way first when the terminal is narrower than the
table: the debug-only sequence column, then the statistics from the right.
The address is the last one left.
*/
const PRIO_ADDRESS: u8 = 9;
const PRIO_STATUS: u8 = 8;
const PRIO_STATS: u8 = 5;
const PRIO_DEBUG: u8 = 0;

// Define static constraints here for convenience
static CON_FILL: Constraint = Constraint::Fill(1);
static CON_LEN_1: Constraint = Constraint::Length(1);
static CON_MIN_1: Constraint = Constraint::Min(1);

static CON_75_P: Constraint = Constraint::Ratio(3, 4);
static CON_PROC_W: Constraint = Constraint::Min(43);
static CON_FULL: Constraint = Constraint::Percentage(100);

static CON_NFO_L: Constraint = Constraint::Length(7);
static CON_NFO_T: Constraint = Constraint::Length(12);
static CON_NFO_G: Constraint = Constraint::Length(20);
static CON_NFO_H: Constraint = Constraint::Length(11);

/// Style of the key column in the help popup (as the table headers).
const ST_HELP_KEY: Style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);

/**
Layout structure for Ratatui frames.

Create the initial layout with [AppLayout::default], then call
[AppLayout::update] on each frame render to adjust to terminal
size changes etc. Update is a no-op if the size hasn't changed.

Current layout:

```text
+-------------------------+
|        > title <        | (1 line)
+-------------------------+
|                         |
| middle                  |
|                         |
+-------------------------+
|> status    |  procinfo <| (1 line)
+-------------------------+

Middle is further divided into sections (table has priority):
+-----------------+-------+
|                 | info  |
|                 | upper |
|                 |       |
|  table          |       |
|                 |-------|
|                 | info  |
|                 | lower |
+-----------------+-------+

And finally the info upper section is divided into:
+-----------+
|           |
|   text    |
|           |
|-----------|
|           |
|   graph   |
|           |
|-----------|
|           |
| histogram |
|           |
+-----------+
```
We also define the following modal areas:
- `popup`: centered text box (for multiline text)
- `input`: the area the add target dialog centers itself in

The help popup needs none: it sizes and centers itself in the frame.
*/
#[derive(Debug, Default)]
pub(crate) struct AppLayout {
    /// Full frame area
    pub frame: Rect,
    /// Title bar - top line
    pub title: Rect,
    /// Main table area
    pub table: Rect,
    /// Info area (right side) - upper part
    pub info_upper: Rect,
    /// Info area (right side) - upper part - text lines
    pub i_upper_text: Rect,
    /// Info area (right side) - upper part - graph
    pub i_upper_graph: Rect,
    /// Info area (right side) - upper part - histogram
    pub i_upper_histo: Rect,
    /// Info area (right side) - lower part
    pub info_lower: Rect,
    /// Status bar area - bottom line - left side
    pub status_l: Rect,
    /// Status bar area - bottom line - right side (process info)
    pub status_r: Rect,
    /// Popup area for multiline text etc
    pub popup: Rect,
    /// Area the add target dialog centers itself in (it is sized to its contents)
    pub input: Rect,
    /// Spacing between table columns
    pub tbl_colspacing: u16,
    /**
    The target table's state, kept across frames: the selected row and the
    scroll offset (`grid.cursor`), the selected column (the one
    Shift+Up/Down sorts by) and how wide each column has grown.
    */
    pub grid: GridState,
    /// Active table sort: `(column index, descending)`. `None` = original order.
    pub sort_state: Option<(usize, bool)>,
    /// Scroll position of the text popup.
    pub popup_scroll: Scroll,
    /// Scroll position of the log popup: follows the newest line until paged up.
    pub log_scroll: LogScroll,
    /// Scroll position of the help popup, for terminals too small for all of it.
    pub help_scroll: Scroll,
    pub help_visible: bool,
    pub popup_visible: bool,
    pub input_visible: bool,
    /// Middle area - not directly accessible, split into table and info
    middle: Rect,
    /// Info area - not directly accessible, split into upper and lower
    info: Rect,
    /// Status line area - not directly accessible, split into left and right
    status: Rect,
    /// Number of table columns
    tbl_columns: usize,
    /// Current total table width (column spacing and borders included)
    tbl_width: u16,
}

impl AppLayout {
    /// Set table column spacing.
    #[must_use = "builder pattern"]
    pub fn spacing(self, spacing: u16) -> Self {
        Self {
            tbl_colspacing: spacing,
            ..self
        }
    }

    /// Set the number of table columns.
    #[must_use = "builder pattern"]
    pub fn columns(self, columns: usize) -> Self {
        Self {
            tbl_columns: columns,
            ..self
        }
    }

    /// Select the next table column (rightwards), stopping at the last one.
    pub fn select_next_column(&mut self) {
        self.grid.next_column(self.tbl_columns);
    }

    /// Select the previous table column (leftwards), stopping at the first one.
    pub fn select_previous_column(&mut self) {
        self.grid.previous_column(self.tbl_columns);
    }

    /// Reset the table widths to initial state (based on header widths):
    /// the next frame's rows decide them anew, and the table area follows.
    pub fn reset_table_widths(&mut self) {
        self.grid.reset_widths();
        self.tbl_width = 0;
    }

    /**
    Update the layout based on the full frame area (if it has changed),
    and the table size (if needed).

    `tbl_width` is the width the table wants this frame, column spacing and
    borders included (`GridTable::measure`). The columns only ever grow, so
    it does too, until [Self::reset_table_widths].
    */
    pub fn maybe_update(&mut self, frame: Rect, tbl_width: u16) {
        if frame != self.frame {
            // must recalculate all if frame size has changed
            self.tbl_width = tbl_width;
            self.update(frame);
        } else if tbl_width != self.tbl_width {
            // Ensure the table area does not shrink from its previous size.
            // Constant resizes are annoying and distracting.
            self.tbl_width = self.tbl_width.max(tbl_width);

            // update table and info areas since table width changed
            self.update_middle();
            self.update_info_areas();
        }
    }

    /// Update top-level areas (title line, middle area, status line).
    fn update_main_areas(&mut self, frame: Rect) {
        // Create vertical layout - title (1 line), middle (the rest), status (1 line)
        (self.title, self.middle, self.status) = {
            let full = Layout::vertical([CON_LEN_1, CON_MIN_1, CON_LEN_1]).split(frame);
            (full[0], full[1], full[2])
        };

        // Store the current frame for future comparisons
        self.frame = frame;
    }

    /// Split status line between left and right parts.
    fn update_status_line(&mut self) {
        // split status into left (app status) and right (procinfo, fixed) sides
        (self.status_l, self.status_r) = {
            let status = Layout::horizontal([CON_FILL, CON_PROC_W]).split(self.status);
            (status[0], status[1])
        };
    }

    /// Update middle area (contains table + info areas).
    #[inline]
    fn update_middle(&mut self) {
        // split middle into table (fixed, with borders) and info (dynamic) areas
        (self.table, self.info) = {
            let middle =
                Layout::horizontal([Constraint::Max(self.tbl_width), CON_FILL]).split(self.middle);
            (middle[0], middle[1])
        };
    }

    /// Update info areas (nested in `self.info`).
    #[inline]
    fn update_info_areas(&mut self) {
        // split info into upper and lower parts (lower is fixed size)
        (self.info_upper, self.info_lower) = {
            let info = Layout::vertical([CON_FILL, CON_NFO_L]).split(self.info);
            (info[0], info[1])
        };

        // Split info_upper into [text, graph, hist] areas
        (self.i_upper_text, self.i_upper_graph, self.i_upper_histo) = {
            let info_split =
                Layout::vertical([CON_NFO_T, CON_NFO_G, CON_NFO_H]).split(self.info_upper);
            (info_split[0], info_split[1], info_split[2])
        };
    }

    /// Update popup and input areas (based on current full frame size).
    fn update_popup_areas(&mut self) {
        // centered popup area (75% width/height)
        self.popup = self.frame.centered(CON_75_P, CON_75_P);

        // the dialog sizes itself; this caps its width so a long summary wraps
        self.input = self.frame.centered(CON_75_P, CON_FULL);
    }

    /// Recalculate the layout areas regardless of if it's needed or not.
    pub fn update(&mut self, frame: Rect) {
        // update main areas first
        self.update_main_areas(frame);
        self.update_status_line();
        self.update_middle();
        self.update_info_areas();
        self.update_popup_areas();
    }

    /// Get the number of usable rows in the table area (excluding borders and header).
    pub fn tbl_usable_rows(&self) -> usize {
        self.table.height.saturating_sub(TBL_WASTED_ROWS) as usize
    }
}

/* -------------------------------------------------------------------------- */

/// Mutable convenience line wrapper for Ratatui [Line]s. It allows
/// in-place modification of the line content and styling.
#[derive(Debug, Default)]
pub(crate) struct MutableLine<'a>(RwLock<Line<'a>>);

impl<'a> MutableLine<'a> {
    pub fn new() -> Self {
        Self(Line::default().into())
    }

    pub fn new_from<T: Into<Line<'a>>>(s: T) -> Self {
        Self(s.into().into())
    }

    /// Apply a [Style] to a (new) MutableLine using a (consuming) builder pattern.
    pub fn with_style(self, s: Style) -> Self {
        {
            // Take the Line out of the lock, apply the consuming style(...) which
            // returns a new Line, and put it back to avoid moving out of the guard.
            let mut lock = self.0.write();
            let updated = std::mem::take(&mut *lock).style(s);
            *lock = updated;
        }
        self
    }

    /// Read access to the inner Line via a closure.
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&Line<'a>) -> R) -> R {
        f(&self.0.read())
    }

    /// Write access to the inner Line via a closure.
    #[inline]
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut Line<'a>) -> R) -> R {
        f(&mut self.0.write())
    }

    /// Try read access to the inner Line via a closure that may fail.
    #[inline]
    pub fn try_with<R>(&self, f: impl FnOnce(&Line<'a>) -> Option<R>) -> Option<R> {
        f(&self.0.read())
    }

    /// Replace the entire line
    pub fn replace<T: Into<Line<'a>>>(&self, l: T) {
        *self.0.write() = l.into();
    }

    /// Clear the line content.
    pub fn clear(&self) {
        *self.0.write() = Line::default();
    }

    /// Get a clone of the current inner [Line] (for rendering)
    #[inline]
    pub fn as_line(&self) -> Line<'a> {
        self.with(|l| l.clone())
    }

    // Pass-through methods to Line via macros
    delegate_read!(width -> usize);
    delegate_read!(to_string -> String);
    delegate_write!(bold);
    delegate_write!(italic);
    delegate_write!(underlined);
    delegate_write!(reset_style);
    delegate_write!(style, style: Style);
    delegate_write!(push_span, <T: Into<Span<'a>>>, span: T);
}

impl Clone for MutableLine<'_> {
    fn clone(&self) -> Self {
        Self(RwLock::new(self.0.read().clone()))
    }
}

// Implement From for arbitrary text types for MutableLine
impl<'a, T: Into<Line<'a>>> From<T> for MutableLine<'a> {
    fn from(item: T) -> Self {
        MutableLine::new_from(item)
    }
}

impl fmt::Display for MutableLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for span in &self.0.read().spans {
            write!(f, "{span}")?;
        }
        Ok(())
    }
}

/* -------------------------------------------------------------------------- */

/// Contents for popup dialog in the UI.
#[derive(Debug, Default)]
pub(crate) enum PopupContents {
    Multiline(Vec<String>),
    Paragraph(String),
    Line(String),
    /// Pre-styled lines (e.g. the per-target event timeline).
    Lines(Vec<Line<'static>>),
    /// The target's traceroute, re-rendered from live data on every frame.
    Trace(Arc<PingTarget>),
    Buffer(Arc<LogBuffer>),
    #[default]
    None,
}

impl PopupContents {
    /**
    The contents as text, for a scrolling `TextView`. The log buffer has none
    here: it is rendered through its own view (`LogView`), which formats
    only the lines in view and follows the newest one.
    */
    pub fn to_text(&self) -> Text<'static> {
        match self {
            PopupContents::Paragraph(s) | PopupContents::Line(s) => Text::from(s.clone()),
            PopupContents::Multiline(s) => Text::from(s.join("\n")),
            PopupContents::Lines(lines) => Text::from(lines.clone()),
            PopupContents::Trace(tgt) => Text::from(tgt.trace_lines()),
            PopupContents::Buffer(_) | PopupContents::None => Text::default(),
        }
    }

    /// Number of content lines, where applicable (for scroll decisions).
    pub fn len(&self) -> usize {
        match self {
            PopupContents::Paragraph(s) => s.lines().count(),
            PopupContents::Line(_) => 1,
            PopupContents::Multiline(s) => s.len(),
            PopupContents::Lines(lines) => lines.len(),
            PopupContents::Trace(tgt) => tgt.trace_lines().len(),
            PopupContents::Buffer(buf) => buf.len(),
            PopupContents::None => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, PopupContents::None)
    }
}

/// Build the per-target event timeline popup contents.
pub(crate) fn events_popup(name: String, events: &[TargetEvent]) -> PopupContents {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(events.len() + 2);
    lines.push(Line::from(templater!(EVT_TITLE, name)).bold());
    lines.push(Line::default());
    if events.is_empty() {
        lines.push(Line::from(EVT_NONE).dim());
    } else {
        lines.extend(events.iter().map(|e| e.as_line()));
    }
    PopupContents::Lines(lines)
}

/* -------------------------------------------------------------------------- */

/**
One column of the target table: as wide as its header and its contents
(growing, never shrinking). Not "sortable" in the table's sense: the sort
keys are our own, and the active sort is named in the table's border.
*/
fn table_column(header: &'static str, priority: u8) -> Column<'static> {
    Column::new(header, Width::CONTENT)
        .sortable(false)
        .priority(priority)
}

/// Text UI (TUI) state for when the application is running in console mode.
pub(crate) struct TuiState {
    pub layout: RwLock<AppLayout>,
    pub title: Line<'static>,
    /// Table columns: a header each, as wide as its contents have ever been
    pub columns: Vec<Column<'static>>,
    /// UI refresh interval
    pub ui_interval: Duration,
    /// Next scheduled UI refresh time
    pub ui_next_refresh: RwLock<tokio::time::Instant>,
    /// Status line is the last line at the bottom left-side of the UI.
    pub status_line: MutableLine<'static>,
    /// The help popup: a key / description table, sized to its text.
    pub help: HelpPopup<'static>,
    pub popup_contents: RwLock<PopupContents>,
    pub input_state: RwLock<AddTargetDialog>,
}

impl TuiState {
    /**
    Initialize TUI state from the commandline arguments. Sets up:
    - title, headers and styling
    - initial [AppLayout]
    - intervals: UI refresh
    - other default fields
    */
    #[must_use = "TuiState must be built using .build()"]
    pub fn from_conf(conf: &MpConfig) -> Self {
        // setup app title row with version and styling
        let mut title = Line::from(APP_TITLE).centered().bold().red().on_green();
        title.push_span(format!(" v{}", conf.ver));

        // setup table columns and add debug column if needed
        let mut columns: Vec<Column<'static>> = HEADERS
            .iter()
            .enumerate()
            .map(|(i, hdr)| table_column(hdr, match i {
                COL_ADDRESS => PRIO_ADDRESS,
                COL_STATUS => PRIO_STATUS,
                _ => PRIO_STATS,
            }))
            .collect();
        if conf.debug {
            columns.push(table_column(HDR_SEQ, PRIO_DEBUG));
        }

        // set up layout with the column count and column spacing
        let layout: AppLayout = AppLayout::default()
            .columns(columns.len())
            .spacing(TBL_COLSPACING);

        Self {
            layout: layout.into(),
            title,
            columns,
            ui_interval: Duration::from_millis(conf.refresh),
            ui_next_refresh: tokio::time::Instant::now().into(),
            status_line: MutableLine::new_from(""),
            help: HelpPopup::from_rows(&HELP_KEYS.map(|[key, action]| (key, action)), ST_HELP_KEY),
            popup_contents: PopupContents::None.into(),
            input_state: AddTargetDialog::default().into(),
        }
    }

    /// Build the final TUI state.
    pub fn build(self) -> Arc<Self> {
        self.into()
    }

    /**
    The rows of a table of `targets` to show this frame: the selection is
    clamped to the list and the table scrolled just enough to keep it in
    view (the last page stays full). Call it before gathering the row data,
    on every frame: the rows it returns are the only ones worth formatting,
    and the ones the table is then rendered from.

    NOTE: locks `layout` for writing.
    */
    pub fn window(&self, targets: usize) -> Range<usize> {
        let mut lo = self.layout.write();
        let rows: usize = lo.tbl_usable_rows();
        lo.grid.cursor.window(targets, rows)
    }

    /// Schedule the next UI refresh tick. Clamped to now so that a stall
    /// (blocked terminal, SIGSTOP, ...) doesn't build up a render backlog.
    pub fn ui_schedule_next_refresh(&self) {
        let mut next = self.ui_next_refresh.write();
        *next = (*next + self.ui_interval).max(tokio::time::Instant::now());
    }

    /// Whether it's time for the next UI refresh.
    pub async fn ui_refresh_elapsed_async(&self) -> bool {
        tokio::time::Instant::now() >= *self.ui_next_refresh.read()
    }

    /**
    Show `contents` in the text popup, scrolled to the top.

    NOTE: lock-order - caller holds `layout`, `popup_contents` is taken after it.
    */
    pub fn popup_show(&self, lo: &mut AppLayout, contents: PopupContents) {
        *self.popup_contents.write() = contents;
        lo.popup_visible = true;
        lo.popup_scroll = Scroll::new();
        lo.log_scroll = LogScroll::new();
    }

    /// Hide the text popup. Same lock-order as [Self::popup_show].
    pub fn popup_hide(&self, lo: &mut AppLayout) {
        *self.popup_contents.write() = PopupContents::None;
        lo.popup_visible = false;
        lo.popup_scroll = Scroll::new();
        lo.log_scroll = LogScroll::new();
    }

    /// Open the add target dialog in the UI.
    pub fn add_tgt_dialog_open(&self) {
        // statement-scoped guards: never hold `input_state` while taking `layout`
        // (render takes them in the opposite order)
        self.input_state.write().reopen();
        let mut lo = self.layout.write();
        lo.input_visible = true;
        // the text popup is drawn above the dialog (so F12 from it is readable),
        // so one left open from before would hide the dialog
        if lo.popup_visible {
            self.popup_hide(&mut lo);
        }
    }

    /// Close the add target dialog.
    pub fn add_tgt_dialog_close(&self) {
        self.layout.write().input_visible = false;
    }
}
