// Copyright (c) 2025-2026 Mikko Tanner. All rights reserved.
// Licensed under the MIT License or the Apache License, Version 2.0.
// SPDX-License-Identifier: MIT OR Apache-2.0

/*!
The add target dialog: two text fields (addresses, exclusions), a "start
paused" checkbox and Submit / Cancel buttons, on minitui's [Form] (which
was generalized from this dialog among others). The form does the editing,
the focus ring, the layout and the rendering; what stays here is what the
keys *mean* for this dialog ([AddTargetDialog::on_key]) and the feedback
shown below the fields: a validation error, "working", or the summary of
the last submission ([format_add_summary]).
*/

use crate::{pinger::AddOutcome, strings::*};
use crossterm::event::KeyEvent;
use miniutils::templater;
use minitui::{Field, Focus, Form, FormAction};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style, Stylize},
    text::{Line, Span, Text},
    widgets::Widget,
};
use std::net::IpAddr;

/// Per-section cap for the post-submit summary in the dialog feedback area.
const SUMMARY_SECTION_CAP: usize = 12;

// Field indices of the form, in focus order (the buttons follow them).
const FIELD_ADDRS: usize = 0;
const FIELD_EXCLS: usize = 1;
const FIELD_PAUSED: usize = 2;

#[derive(Debug, Clone)]
pub(crate) enum DialogAction {
    None,
    Cancel,
    Redraw,
    #[rustfmt::skip]
    Submit { addrs: String, excls: String, paused: bool },
}

/**
The add target dialog: the form, and whether a submission is in flight.

The dialog stays open across submissions. Below the fields it shows, one at
a time: a validation error (in place of the key hint, until the next edit),
"working" while a submission is parsed / DNS-resolved off-thread, then its
summary, which stays until the next submission replaces it.
*/
#[derive(Debug, Clone)]
pub(crate) struct AddTargetDialog {
    form: Form,
    /// A submission is being resolved; its task reports back via [Self::finish].
    working: bool,
}

impl Default for AddTargetDialog {
    fn default() -> Self {
        let form = Form::new(
            INPUT_TITLE,
            vec![
                Field::text(INPUT_ADDRS, ""),
                Field::text(INPUT_EXCLS, ""),
                Field::checkbox(INPUT_PAUSED, false),
            ],
        )
        .buttons(INPUT_SUBMIT, INPUT_CANCEL)
        .hint(Line::from(INPUT_HINT).dark_gray());
        Self {
            form,
            working: false,
        }
    }
}

impl AddTargetDialog {
    /**
    Prepare the state for (re)opening the dialog: start fresh, unless a
    submission is still in flight. Its task writes the summary back into
    this state when done, and a reset would both unblock a second submit
    and let the first batch's summary show up as the second's result.
    */
    pub fn reopen(&mut self) {
        if !self.working {
            *self = Self::default();
        }
    }

    /// Is a submission currently in flight? Used to block re-submits.
    #[inline]
    pub fn is_working(&self) -> bool {
        self.working
    }

    /**
    Feed a key to the form and say what it means for the dialog.

    The form reports Enter as a submit from wherever the focus is; here that
    is narrowed down on purpose:
    - on the Submit button it submits (unless a submission is in flight),
    - on the checkbox it toggles it, as Space does,
    - in a text field it does nothing: no submitting by accident mid-typing,
      one has to move to Submit first.
    */
    pub fn on_key(&mut self, key: KeyEvent) -> DialogAction {
        match self.form.handle_key(key) {
            FormAction::Cancel => DialogAction::Cancel,
            FormAction::Changed | FormAction::Handled => DialogAction::Redraw,
            FormAction::Ignored => DialogAction::None,
            FormAction::Submit => match self.form.focus() {
                // Block re-submit while a previous one is still resolving.
                Focus::Submit if self.working => DialogAction::None,
                Focus::Submit => DialogAction::Submit {
                    addrs: self.form.text(FIELD_ADDRS).to_string(),
                    excls: self.form.text(FIELD_EXCLS).to_string(),
                    paused: self.form.checked(FIELD_PAUSED),
                },
                Focus::Field(FIELD_PAUSED) => {
                    let paused: bool = self.form.checked(FIELD_PAUSED);
                    self.form.set_checked(FIELD_PAUSED, !paused);
                    DialogAction::Redraw
                }
                _ => DialogAction::None,
            },
        }
    }

    /// A submission refused before anything was started: show why (until the
    /// next edit) and put the focus back on the addresses.
    pub fn refuse(&mut self, error: impl Into<String>) {
        self.form.fail(FIELD_ADDRS, error);
    }

    /**
    A submission was handed off: mark the dialog as working, clear the text
    fields so the next batch can be typed right away, and refocus the
    addresses. The paused checkbox is intentionally left as it is.
    */
    pub fn submitted(&mut self) {
        self.working = true;
        self.form.editor_mut(FIELD_ADDRS).clear();
        self.form.editor_mut(FIELD_EXCLS).clear();
        self.form.set_focus(Focus::Field(FIELD_ADDRS));
        let working = Line::from(INPUT_WORKING).style(Style::new().yellow().italic());
        self.form.set_note(Some(Text::from(working)));
    }

    /// The submission in flight is done: show its summary, allow the next one.
    pub fn finish(&mut self, summary: Text<'static>) {
        self.working = false;
        self.form.set_note(Some(summary));
    }
}

/// The form, centered in `area` and sized to its fields and feedback.
impl Widget for &AddTargetDialog {
    fn render(self, area: Rect, buf: &mut Buffer) {
        (&self.form).render(area, buf);
    }
}

/* -------------------------------------------------------------------------- */

/**
Build the dialog's post-submit feedback text from a completed [AddOutcome].

Output: one status header line, an optional `(start paused)` annotation
when applicable, then up to four single-line per-category breakdowns
(added, skipped, resolved-names, unresolved), a blank line, and the
"press Esc to close..." hint. Each per-category list is truncated to
[SUMMARY_SECTION_CAP] entries with a "…and N more" tail.
*/
pub(crate) fn format_add_summary(outcome: &AddOutcome, paused: bool) -> Text<'static> {
    let added = outcome.added.len();
    let skipped = outcome.skipped;
    let resolved = outcome.collected.resolved.len();
    let unresolved = outcome.collected.unresolved.len();
    let excluded = outcome.collected.excluded.len();
    let no_client = outcome.unsupported.len();

    let mut lines: Vec<Line<'static>> = Vec::new();

    // Header line: a comma-joined run of "<label>: <count>" segments,
    // each segment coloured by category.
    let mut header: Vec<Span<'static>> = Vec::new();
    push_count(&mut header, SUMMARY_ADDED, added, Color::Green);
    push_count(&mut header, SUMMARY_SKIPPED, skipped, Color::Yellow);
    push_count(&mut header, SUMMARY_RESOLVED, resolved, Color::Cyan);
    push_count(&mut header, SUMMARY_UNRESOLVED, unresolved, Color::LightRed);
    push_count(&mut header, SUMMARY_EXCLUDED, excluded, Color::DarkGray);
    push_count(&mut header, SUMMARY_UNSUPPORTED, no_client, Color::LightRed);
    if header.is_empty() {
        lines.push(Line::from(Span::styled(
            INPUT_NOTHING,
            Style::new().yellow().italic(),
        )));
    } else {
        lines.push(Line::from(header));
        if paused && added > 0 {
            lines.push(Line::from(Span::styled(
                "  (started paused)",
                Style::new().dim().italic(),
            )));
        }
    }

    // Per-category one-liners. Only emit when the category is non-empty.
    if added > 0 {
        let entries: Vec<String> = outcome
            .added
            .iter()
            .map(|tgt| match tgt.name() {
                Some(n) => format!("{} ({n})", tgt.addr),
                None => tgt.addr.to_string(),
            })
            .collect();
        lines.push(section_line(SUMMARY_ADDED, &entries, Color::Green));
    }
    if skipped > 0 {
        // Reconstruct the duplicates list from collected.addrs minus added/unsupported.
        let added_set: std::collections::HashSet<IpAddr> =
            outcome.added.iter().map(|t| t.addr).collect();
        let dupes: Vec<String> = outcome
            .collected
            .addrs
            .iter()
            .filter(|ip| !added_set.contains(*ip) && !outcome.unsupported.contains(*ip))
            .map(IpAddr::to_string)
            .collect();
        if !dupes.is_empty() {
            lines.push(section_line(SUMMARY_SKIPPED, &dupes, Color::Yellow));
        }
    }
    if resolved > 0 {
        let entries: Vec<String> = outcome
            .collected
            .resolved
            .iter()
            .map(|(name, ips)| format!("{name} → {} addr", ips.len()))
            .collect();
        lines.push(section_line(SUMMARY_RESOLVED, &entries, Color::Cyan));
    }
    if unresolved > 0 {
        let entries: Vec<String> = outcome.collected.unresolved.iter().cloned().collect();
        lines.push(section_line(SUMMARY_UNRESOLVED, &entries, Color::LightRed));
    }
    if no_client > 0 {
        let entries: Vec<String> = outcome.unsupported.iter().map(IpAddr::to_string).collect();
        lines.push(section_line(SUMMARY_UNSUPPORTED, &entries, Color::LightRed));
    }

    // Trailing blank + close hint.
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        INPUT_HINT_CLOSE,
        Style::new().dim(),
    )));

    Text::from(lines)
}

/// Push `"<label>: <count>"` to `out` when `count > 0`, comma-separating
/// from any previous entry.
fn push_count(out: &mut Vec<Span<'static>>, label: &'static str, count: usize, colour: Color) {
    if count == 0 {
        return;
    }
    if !out.is_empty() {
        out.push(Span::raw(", "));
    }
    out.push(Span::styled(
        format!("{label}: {count}"),
        Style::new().fg(colour).bold(),
    ));
}

/// Build one summary section line: `"  <label>: a, b, c, …and N more"`.
fn section_line(label: &'static str, entries: &[String], colour: Color) -> Line<'static> {
    let visible: usize = entries.len().min(SUMMARY_SECTION_CAP);
    let mut body = entries[..visible].join(", ");
    let remainder: usize = entries.len().saturating_sub(visible);
    if remainder > 0 {
        body.push_str(", ");
        body.push_str(&templater!(SUMMARY_AND_MORE, remainder));
    }
    Line::from(vec![
        Span::styled(format!("  {label}: "), Style::new().fg(colour)),
        Span::raw(body),
    ])
}

/* ===== tests ===== */

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(dialog: &mut AddTargetDialog, code: KeyCode) -> DialogAction {
        dialog.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// A dialog with an address typed in and the focus on `focus`.
    fn dialog_at(focus: Focus) -> AddTargetDialog {
        let mut dialog = AddTargetDialog::default();
        dialog.form.editor_mut(FIELD_ADDRS).set_text("10.0.0.1");
        dialog.form.set_focus(focus);
        dialog
    }

    #[test]
    fn enter_submits_only_from_the_submit_button() {
        let mut dialog = dialog_at(Focus::Field(FIELD_ADDRS));
        assert!(matches!(key(&mut dialog, KeyCode::Enter), DialogAction::None));
        dialog.form.set_focus(Focus::Field(FIELD_PAUSED));
        assert!(matches!(key(&mut dialog, KeyCode::Enter), DialogAction::Redraw));
        assert!(dialog.form.checked(FIELD_PAUSED), "Enter toggles the checkbox");
        dialog.form.set_focus(Focus::Submit);
        match key(&mut dialog, KeyCode::Enter) {
            DialogAction::Submit { addrs, excls, paused } => {
                assert_eq!((addrs.as_str(), excls.as_str(), paused), ("10.0.0.1", "", true));
            }
            other => panic!("expected a submit, got {other:?}"),
        }
        dialog.form.set_focus(Focus::Cancel);
        assert!(matches!(key(&mut dialog, KeyCode::Enter), DialogAction::Cancel));
        assert!(matches!(key(&mut dialog, KeyCode::Esc), DialogAction::Cancel));
    }

    #[test]
    fn focus_cycles_fields_then_buttons() {
        let mut dialog = AddTargetDialog::default();
        let mut seen: Vec<Focus> = vec![dialog.form.focus()];
        for _ in 0..5 {
            assert!(matches!(key(&mut dialog, KeyCode::Tab), DialogAction::Redraw));
            seen.push(dialog.form.focus());
        }
        assert_eq!(
            seen,
            [
                Focus::Field(FIELD_ADDRS),
                Focus::Field(FIELD_EXCLS),
                Focus::Field(FIELD_PAUSED),
                Focus::Submit,
                Focus::Cancel,
                Focus::Field(FIELD_ADDRS),
            ]
        );
    }

    #[test]
    fn submitted_clears_the_fields_but_keeps_paused() {
        let mut dialog = dialog_at(Focus::Field(FIELD_PAUSED));
        key(&mut dialog, KeyCode::Char(' '));
        dialog.form.set_focus(Focus::Submit);
        dialog.submitted();
        assert!(dialog.is_working());
        assert!(dialog.form.text(FIELD_ADDRS).is_empty());
        assert!(dialog.form.checked(FIELD_PAUSED));
        assert_eq!(dialog.form.focus(), Focus::Field(FIELD_ADDRS));
        dialog.finish(Text::from("done"));
        assert!(!dialog.is_working());
    }

    #[test]
    fn reopen_keeps_in_flight_submission() {
        let mut dialog = dialog_at(Focus::Submit);
        dialog.submitted();
        dialog.reopen();
        // working survives close + reopen, re-submit stays blocked
        assert!(dialog.is_working());
        dialog.form.set_focus(Focus::Submit);
        assert!(matches!(key(&mut dialog, KeyCode::Enter), DialogAction::None));
    }

    #[test]
    fn reopen_resets_idle_dialog() {
        let mut dialog = dialog_at(Focus::Submit);
        dialog.submitted();
        dialog.finish(Text::from("done"));
        dialog.form.editor_mut(FIELD_ADDRS).set_text("10.0.0.2");
        dialog.reopen();
        assert!(!dialog.is_working());
        assert_eq!(dialog.form.focus(), Focus::Field(FIELD_ADDRS));
        assert!(dialog.form.text(FIELD_ADDRS).is_empty());
    }

    #[test]
    fn a_refused_submission_shows_why_until_the_next_edit() {
        let mut dialog = AddTargetDialog::default();
        dialog.form.set_focus(Focus::Submit);
        dialog.refuse("nothing to add");
        assert_eq!(dialog.form.error(), Some("nothing to add"));
        assert_eq!(dialog.form.focus(), Focus::Field(FIELD_ADDRS));
        key(&mut dialog, KeyCode::Char('1'));
        assert_eq!(dialog.form.error(), None);
    }

    fn to_lines(text: &Text) -> Vec<String> {
        text.lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn summary_reports_unsupported_not_as_duplicates() {
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        let mut outcome = AddOutcome::default();
        outcome.collected.addrs = vec![v6];
        outcome.unsupported = vec![v6];
        let lines = to_lines(&format_add_summary(&outcome, false));
        assert_eq!(lines[0], format!("{SUMMARY_UNSUPPORTED}: 1"));
        assert_eq!(lines[1], format!("  {SUMMARY_UNSUPPORTED}: {v6}"));
        assert!(!lines.iter().any(|l| l.contains(SUMMARY_SKIPPED)));
    }
}
