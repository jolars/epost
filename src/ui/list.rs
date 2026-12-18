use crate::store::index::MessageRow;
use crate::store::thread::ThreadedRow;
use crate::ui::app::{InboxScreen, Pane, ScanState};
use crate::ui::search::SearchKind;
use crate::ui::style::{pane_block, pane_scrollbar};
use crate::ui::width::{disp_w, truncate_pad, truncate_to};
use jiff::{Timestamp, ZonedDateTime};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState};

/// Cells of margin to keep visible above / below the selected row.
/// Vim's `scrolloff` semantic: walking the cursor *inside* the viewport
/// doesn't move the viewport, but once the cursor lands within this band
/// of the edge the viewport scrolls to maintain the margin.
const SCROLL_PADDING: usize = 2;

/// Selected-row marker. The `List` widget reserves this glyph's display
/// width as a left gutter on *every* row (blank-padded on the unselected
/// ones), so row layout must budget against `inner_width - its width` or the
/// right-flushed date gets clipped.
const LIST_HIGHLIGHT_SYMBOL: &str = "▌ ";

pub fn draw(f: &mut Frame, area: Rect, inbox: &mut InboxScreen) {
    let focused = inbox.focus == Pane::List;
    let block = pane_block("Messages", focused);

    // Record the inner height so Ctrl-d/u/f/b can size their page step.
    inbox.last_list_inner_height = area.height.saturating_sub(2);

    // Search results take over the list pane when active. Flat, no
    // threading — fzf-style. Each row prefixed with the folder (and
    // account when the scope crosses accounts) so cross-folder mixes
    // stay readable.
    if inbox.search.is_some() {
        draw_search(f, area, inbox, block, focused);
        return;
    }

    let initial_offset = inbox.list_offset;
    let selected_in = inbox.selected;
    let mut new_offset = initial_offset;

    match &inbox.scan {
        ScanState::Scanning => {
            let widget = List::new(vec![ListItem::new(Line::from(Span::styled(
                "Scanning maildir…",
                Style::default().fg(Color::DarkGray),
            )))])
            .block(block);
            f.render_widget(widget, area);
        }
        ScanState::Failed(err) => {
            let widget = List::new(vec![ListItem::new(Line::from(Span::styled(
                format!("scan failed: {err}"),
                Style::default().fg(Color::Red),
            )))])
            .block(block);
            f.render_widget(widget, area);
        }
        ScanState::Ready(rows) if rows.is_empty() => {
            let widget = List::new(vec![ListItem::new(Line::from(Span::styled(
                format!(
                    "{} is empty.",
                    crate::store::views::display_name(&inbox.current_folder)
                ),
                Style::default().fg(Color::DarkGray),
            )))])
            .block(block);
            f.render_widget(widget, area);
        }
        ScanState::Ready(_) => {
            // Only the visible window is turned into `ListItem`s. Building one
            // per folder row every frame (render_row does date formatting,
            // unicode-width math, truncation, span allocs) was O(folder) per
            // draw even though ratatui only paints the viewport. We own the
            // scroll math now (clamp_offset), so the slice is all we render.
            let height = (area.height.saturating_sub(2) as usize).max(1);
            let row_width = (area.width.saturating_sub(2) as usize)
                .saturating_sub(disp_w(LIST_HIGHLIGHT_SYMBOL));
            let now = ZonedDateTime::now();
            let len = inbox.list_len();
            let selected = selected_in.min(len - 1);
            let offset = clamp_offset(initial_offset, selected, height, len);
            let end = (offset + height).min(len);
            let items: Vec<ListItem> = (offset..end)
                .filter_map(|i| {
                    inbox.visible_threaded_row(i).map(|t| {
                        ListItem::new(render_row(t, row_width, &now, inbox.collapsed_summary(i)))
                    })
                })
                .collect();
            // Both fg and bg are set so the highlight uniformly overrides the
            // per-Span colors used in `render_row` (date=DarkGray, from=Cyan,
            // bold-unread); otherwise those bleed through and the selected
            // row reads as a multicolor stripe rather than a single block.
            let highlight = if focused {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(Color::DarkGray).fg(Color::Gray)
            };
            // No `.scroll_padding` here: items is already the windowed slice
            // rendered from the top, so the selection is window-relative and
            // ratatui must not re-scroll inside it.
            let widget = List::new(items)
                .block(block)
                .highlight_style(highlight)
                .highlight_symbol(LIST_HIGHLIGHT_SYMBOL);
            let mut state = ListState::default();
            state.select(Some(selected - offset));
            f.render_stateful_widget(widget, area, &mut state);
            new_offset = offset;
            pane_scrollbar(f, area, selected, len, focused);
            paint_list_visual(f, area, inbox, offset, selected, len);
        }
    }

    inbox.list_offset = new_offset;
}

/// Vim `scrolloff`-style offset clamp. Slides `offset` the minimum amount so
/// the `selected` row keeps at least `SCROLL_PADDING` rows of margin from each
/// visible edge, then pins it within `0 ..= len - height` so the window never
/// runs past the end of the list. Replaces ratatui's `List::scroll_padding`,
/// which we can no longer lean on now that we render only the visible slice
/// (its math assumes the item vec is the whole folder). Returns `0` for an
/// empty list or zero-height viewport.
fn clamp_offset(offset: usize, selected: usize, height: usize, len: usize) -> usize {
    if height == 0 || len == 0 {
        return 0;
    }
    // Bound the margin so the top and bottom bands can't overlap on a short
    // viewport (otherwise the two adjustments below fight each other).
    let pad = SCROLL_PADDING.min(height.saturating_sub(1) / 2);
    let max_offset = len.saturating_sub(height);
    let mut offset = offset.min(max_offset);
    if selected < offset + pad {
        offset = selected.saturating_sub(pad);
    } else if selected + pad + 1 > offset + height {
        offset = (selected + pad + 1).saturating_sub(height);
    }
    offset.min(max_offset)
}

/// Reverse-video band over the rows in the active list-visual selection.
/// The cursor row keeps the `List` widget's own highlight so the active
/// end stays distinct; every other row in the range gets
/// `Modifier::REVERSED`, mirroring the reader's visual-mode paint. No-op
/// when no multi-select is active. `offset` is the list's resolved top
/// row, `selected` the cursor row, `len` the row count.
fn paint_list_visual(
    f: &mut Frame,
    area: Rect,
    inbox: &InboxScreen,
    offset: usize,
    selected: usize,
    len: usize,
) {
    let Some(anchor) = inbox.list_visual else {
        return;
    };
    // Need room for the 1-cell border on every side.
    if len == 0 || area.width < 3 || area.height < 3 {
        return;
    }
    let sel = selected.min(len - 1);
    let a = anchor.min(len - 1);
    let (lo, hi) = (a.min(sel), a.max(sel));
    let x0 = area.x + 1;
    let x1 = area.x + area.width - 1; // exclusive: last col is the border
    let top = area.y + 1;
    let bottom = area.y + area.height - 1; // exclusive: bottom border row
    let buf = f.buffer_mut();
    for i in lo..=hi {
        if i == sel || i < offset {
            continue;
        }
        let y = top + (i - offset) as u16;
        if y >= bottom {
            break;
        }
        for x in x0..x1 {
            if let Some(cell) = buf.cell_mut((x, y)) {
                let style = cell.style().add_modifier(Modifier::REVERSED);
                cell.set_style(style);
            }
        }
    }
}

fn draw_search(
    f: &mut Frame,
    area: Rect,
    inbox: &mut InboxScreen,
    block: ratatui::widgets::Block<'static>,
    focused: bool,
) {
    let initial_offset = inbox.list_offset;
    let selected_in = inbox.selected;
    let mut new_offset = initial_offset;
    {
        let s = inbox
            .search
            .as_ref()
            .expect("draw_search called without an active search");
        if s.results.is_empty() {
            let msg = if s.query.is_empty() {
                "no messages in scope"
            } else {
                "no matches"
            };
            let widget = List::new(vec![ListItem::new(Line::from(Span::styled(
                msg,
                Style::default().fg(Color::DarkGray),
            )))])
            .block(block);
            f.render_widget(widget, area);
        } else {
            // Account prefix only when the haystack spans accounts (`g/` from
            // `[all]`, or local `/` from `[all]`). Otherwise account is
            // redundant — the badge already names it.
            let show_account = match &s.kind {
                SearchKind::Local { account, .. } | SearchKind::Global { account, .. } => {
                    account.is_none()
                }
            };
            let row_width = (area.width.saturating_sub(2) as usize)
                .saturating_sub(disp_w(LIST_HIGHLIGHT_SYMBOL));
            let now = ZonedDateTime::now();
            let items: Vec<ListItem> = s
                .results
                .iter()
                .filter_map(|(i, _)| s.haystack.get(*i))
                .map(|row| ListItem::new(render_search_row(row, show_account, row_width, &now)))
                .collect();
            let highlight = if focused {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(Color::DarkGray).fg(Color::Gray)
            };
            let widget = List::new(items)
                .block(block)
                .highlight_style(highlight)
                .highlight_symbol(LIST_HIGHLIGHT_SYMBOL)
                .scroll_padding(SCROLL_PADDING);
            let mut state = ListState::default();
            *state.offset_mut() = initial_offset;
            let selected = selected_in.min(s.results.len().saturating_sub(1));
            state.select(Some(selected));
            f.render_stateful_widget(widget, area, &mut state);
            new_offset = state.offset();
            pane_scrollbar(f, area, selected, s.results.len(), focused);
            paint_list_visual(f, area, inbox, new_offset, selected, s.results.len());
        }
    }
    inbox.list_offset = new_offset;
}

/// Flat search-result row with adaptive sender and folder columns. Narrow
/// panes omit the date and, when needed, the folder to prioritize the subject.
/// Account is omitted when the haystack is already scoped to one account.
pub(crate) fn render_search_row(
    row: &MessageRow,
    show_account: bool,
    width: usize,
    now: &ZonedDateTime,
) -> Line<'static> {
    let MessageRow {
        date,
        from_addr,
        subject,
        flags,
        account,
        folder,
        ..
    } = row;
    let date_label = if width >= 64 {
        format_date(*date, now)
    } else {
        String::new()
    };
    let date_w = disp_w(&date_label);
    let from = from_addr.as_deref().unwrap_or("(unknown)");
    let subject_text = subject.as_deref().unwrap_or("(no subject)");
    let unread = !flags.contains('S');
    let flagged = flags.contains('F');
    let trashed = flags.contains('T');
    let replied = flags.contains('R');

    let (flag_span, replied_span) = flag_spans(flagged, replied);
    let flag_cells: usize = 2;

    let mut subj_mods = Modifier::empty();
    if unread {
        subj_mods |= Modifier::BOLD;
    }
    if trashed {
        subj_mods |= Modifier::CROSSED_OUT;
    }
    let subj_color = if trashed {
        Color::DarkGray
    } else {
        Color::Reset
    };
    let subj_style = Style::default().fg(subj_color).add_modifier(subj_mods);

    let from_col_width = (width / 4).min(14);
    let from_truncated = truncate_pad(from, from_col_width);
    let from_span = format!("{from_truncated}  ");
    let folder_col_width = if width >= 36 { (width / 4).min(14) } else { 0 };
    let folder_label = if show_account {
        format!("{account}/{folder}")
    } else {
        folder.clone()
    };
    let folder_truncated = truncate_pad(&folder_label, folder_col_width);
    let folder_span = if folder_col_width == 0 {
        String::new()
    } else {
        format!("{folder_truncated}  ")
    };

    // Budget the subject from what's left after the date (plus a 2-cell gap)
    // is reserved on the right, so the date is always visible.
    let gap = if date_w > 0 { 2 } else { 0 };
    let used = disp_w(&from_span) + disp_w(&folder_span) + flag_cells;
    let avail_subject = width.saturating_sub(used + date_w + gap);
    let subject_truncated = truncate_to(subject_text, avail_subject);

    let left_w = used + disp_w(&subject_truncated);
    let filler = " ".repeat(width.saturating_sub(left_w + date_w));

    Line::from(vec![
        Span::styled(from_span, Style::default().fg(Color::Cyan)),
        Span::styled(folder_span, Style::default().fg(Color::Magenta)),
        flag_span,
        replied_span,
        Span::styled(subject_truncated, subj_style),
        Span::raw(filler),
        Span::styled(date_label, Style::default().fg(Color::DarkGray)),
    ])
}

fn render_row(
    t: &ThreadedRow,
    width: usize,
    now: &ZonedDateTime,
    folded: Option<(usize, usize)>,
) -> Line<'static> {
    let MessageRow {
        date,
        from_addr,
        subject,
        flags,
        ..
    } = &t.row;

    let date_label = format_date(*date, now);
    let date_w = disp_w(&date_label);
    let indent = "  ".repeat(t.depth as usize);
    let mut arrow = match folded {
        Some((count, 0)) => format!("▸ {count} "),
        Some((count, unread)) => format!("▸ {count} ({unread} unread) "),
        None if t.depth > 0 => "↳ ".into(),
        None => String::new(),
    };
    if t.row.folder == "Sent" {
        arrow.push_str("↗ ");
    }
    let from = from_addr.as_deref().unwrap_or("(unknown)");
    let subject_text = subject.as_deref().unwrap_or("(no subject)");
    let unread = folded.map_or(!flags.contains('S'), |(_, unread)| unread > 0);
    let flagged = flags.contains('F');
    let trashed = flags.contains('T');
    let replied = flags.contains('R');

    // Fixed 2-cell flag column: a ★ cell (yellow) when Flagged and a ↩ cell
    // (green) when Replied, each a space otherwise. Budgeted as 2 cells below;
    // the glyphs are multi-byte so a `.len()` would mis-budget.
    let (flag_span, replied_span) = flag_spans(flagged, replied);
    let flag_cells: usize = 2;

    let mut subj_mods = Modifier::empty();
    if unread {
        subj_mods |= Modifier::BOLD;
    }
    if trashed {
        subj_mods |= Modifier::CROSSED_OUT;
    }
    let subj_color = if trashed {
        Color::DarkGray
    } else {
        Color::Reset
    };
    let subj_style = Style::default().fg(subj_color).add_modifier(subj_mods);

    let from_col_width: usize = 16;
    let from_truncated = truncate_pad(from, from_col_width);
    let from_span = format!("{from_truncated}  ");

    // Budget the subject from what's left after the date (plus a 2-cell gap)
    // is reserved on the right, so the date is always visible.
    let gap = 2;
    let base_width = disp_w(&from_span) + flag_cells + disp_w(&indent);
    let arrow = truncate_to(&arrow, width.saturating_sub(base_width + date_w + gap));
    let used = base_width + disp_w(&arrow);
    let avail_subject = width.saturating_sub(used + date_w + gap);
    let subject_truncated = truncate_to(subject_text, avail_subject);

    let left_w = used + disp_w(&subject_truncated);
    let filler = " ".repeat(width.saturating_sub(left_w + date_w));

    Line::from(vec![
        Span::styled(from_span, Style::default().fg(Color::Cyan)),
        flag_span,
        replied_span,
        Span::raw(indent),
        Span::styled(arrow, Style::default().fg(Color::DarkGray)),
        Span::styled(subject_truncated, subj_style),
        Span::raw(filler),
        Span::styled(date_label, Style::default().fg(Color::DarkGray)),
    ])
}

/// The two single-cell spans of the fixed-width flag column: a yellow ★ when
/// the message is Flagged (`F`) and a green ↩ when it has been Replied to
/// (`R`), each a blank cell otherwise. Kept to a 2-cell total so the subject
/// budget math is unchanged. Shared by the threaded and search row renderers.
fn flag_spans(flagged: bool, replied: bool) -> (Span<'static>, Span<'static>) {
    let flag = if flagged { "★" } else { " " };
    let reply = if replied { "↩" } else { " " };
    (
        Span::styled(flag, Style::default().fg(Color::Yellow)),
        Span::styled(reply, Style::default().fg(Color::Green)),
    )
}

/// Relative date label. `now` is the local-zoned wall clock for this frame;
/// the message timestamp is converted into the same zone before comparison.
///
/// - today → 24h clock (`14:15`)
/// - earlier this year → abbreviated month + day (`May 2`)
/// - a previous year → year + full month + day (`2025 April 9`)
fn format_date(unix: i64, now: &ZonedDateTime) -> String {
    if unix <= 0 {
        return "·".to_string(); // placeholder; right-flushed, so width-agnostic
    }
    let Ok(ts) = Timestamp::from_second(unix) else {
        return "·".to_string();
    };
    let z = ts.to_zoned_datetime(now.time_zone().clone());
    if z.date() == now.date() {
        format!("{:02}:{:02}", z.hour(), z.minute())
    } else if z.year() == now.year() {
        format!("{} {}", MONTH_ABBR[(z.month() - 1) as usize], z.day())
    } else {
        format!(
            "{} {} {}",
            z.year(),
            MONTH_FULL[(z.month() - 1) as usize],
            z.day()
        )
    }
}

const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz::TimeZone;

    fn utc_now(unix: i64) -> ZonedDateTime {
        Timestamp::from_second(unix)
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC)
    }

    #[test]
    fn date_label_relative_to_now() {
        // "now" = 2026-05-26 12:00 UTC.
        let now = utc_now(1_779_796_800);

        // Missing/zero date → placeholder.
        assert_eq!(format_date(0, &now), "·");

        // Same calendar day → 24h clock (zero-padded). 2026-05-26 01:15 UTC.
        assert_eq!(format_date(1_779_758_100, &now), "01:15");
        // 2026-05-26 14:15 UTC.
        assert_eq!(format_date(1_779_804_900, &now), "14:15");

        // Earlier this year → abbrev month + day, no leading zero.
        // 2026-05-02 00:00 UTC = 1777680000.
        assert_eq!(format_date(1_777_680_000, &now), "May 2");
        // 2026-04-08 00:00 UTC = 1775606400.
        assert_eq!(format_date(1_775_606_400, &now), "Apr 8");

        // A previous year → year + full month + day.
        // 2025-04-09 00:00 UTC = 1744156800.
        assert_eq!(format_date(1_744_156_800, &now), "2025 April 9");
    }

    #[test]
    fn flag_spans_reflect_flagged_and_replied() {
        let cells = |flagged, replied| {
            let (f, r) = flag_spans(flagged, replied);
            (f.content.to_string(), r.content.to_string())
        };
        // Neither flag: both cells blank, column stays 2 wide.
        assert_eq!(cells(false, false), (" ".into(), " ".into()));
        // Flagged only: ★ in the first cell, replied cell blank.
        assert_eq!(cells(true, false), ("★".into(), " ".into()));
        // Replied only: ↩ in the second cell, flag cell blank.
        assert_eq!(cells(false, true), (" ".into(), "↩".into()));
        // Both: ★ and ↩ side by side.
        assert_eq!(cells(true, true), ("★".into(), "↩".into()));
    }

    fn row(from: &str, subject: &str) -> ThreadedRow {
        ThreadedRow {
            row: MessageRow {
                msgid: "<m@example.com>".into(),
                account: "acct".into(),
                folder: "INBOX".into(),
                path: std::path::PathBuf::new(),
                date: 1_779_796_800,
                from_addr: Some(from.to_string()),
                subject: Some(subject.to_string()),
                in_reply: None,
                refs: vec![],
                flags: "S".into(),
            },
            depth: 0,
        }
    }

    /// A CJK display name must occupy exactly the 16-cell `From` column,
    /// not 16 *chars* (~32 cells). Over-wide, the subject was pushed right
    /// and the right-flushed date fell off the pane.
    #[test]
    fn wide_from_stays_inside_its_column() {
        let now = utc_now(1_779_796_800);
        let width = 80;
        let ascii = render_row(&row("Bob Smith", "Hello there"), width, &now, None);
        let cjk = render_row(
            &row("王小明王小明王小明王小明", "Hello there"),
            width,
            &now,
            None,
        );
        // Both rows are the same total width...
        assert_eq!(line_cells(&ascii), line_cells(&cjk));
        assert!(line_cells(&cjk) <= width, "{}", line_cells(&cjk));
        // ...and the subject starts at the same column in both.
        assert_eq!(subject_col(&ascii), subject_col(&cjk));
    }

    /// The date is right-flushed off the *cell* width, so a wide subject
    /// must not push it past the pane edge either.
    #[test]
    fn wide_subject_keeps_the_date_visible() {
        let now = utc_now(1_779_796_800);
        let width = 60;
        let subject = "会議の議事録について確認をお願いします".repeat(3);
        let line = render_row(&row("Bob", &subject), width, &now, None);
        assert!(line_cells(&line) <= width, "{}", line_cells(&line));
        let last = line.spans.last().unwrap().content.to_string();
        assert_eq!(last, format_date(1_779_796_800, &now));
    }

    #[test]
    fn collapsed_row_shows_count_and_unread_even_when_root_is_seen() {
        let now = utc_now(1_779_796_800);
        let mut root = row("Bob", "Thread subject");
        root.row.flags = "S".into();
        let line = render_row(&root, 80, &now, Some((4, 2)));
        assert_eq!(line.spans[4].content, "▸ 4 (2 unread) ");
        assert!(line.spans[5].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(line_cells(&line), 80);
        let read = render_row(&root, 80, &now, Some((4, 0)));
        assert_eq!(read.spans[4].content, "▸ 4 ");
        assert!(!read.spans[5].style.add_modifier.contains(Modifier::BOLD));
    }

    fn line_cells(line: &Line<'static>) -> usize {
        line.spans.iter().map(|s| disp_w(&s.content)).sum()
    }

    /// Cell column at which the subject span starts (spans before it are
    /// from / flags / indent / arrow).
    fn subject_col(line: &Line<'static>) -> usize {
        line.spans.iter().take(5).map(|s| disp_w(&s.content)).sum()
    }

    #[test]
    fn clamp_offset_keeps_window_inside_list() {
        // 100 rows, 10-row viewport.
        let len = 100;
        let h = 10;
        // Top of list: offset pinned to 0, no negative underflow.
        assert_eq!(clamp_offset(0, 0, h, len), 0);
        assert_eq!(clamp_offset(5, 1, h, len), 0);
        // Bottom of list: window never runs past the end (max = len - h).
        assert_eq!(clamp_offset(0, 99, h, len), len - h);
        // A stale offset far below the cursor scrolls up to bring the
        // cursor into view with the top padding margin (selected - pad).
        assert_eq!(clamp_offset(500, 50, h, len), 48);
    }

    #[test]
    fn clamp_offset_respects_scroll_padding() {
        let len = 100;
        let h = 20;
        let pad = SCROLL_PADDING; // 2
        // Cursor sitting inside the viewport (with margin) doesn't move it.
        let off = clamp_offset(40, 50, h, len);
        assert!(off <= 50 - pad, "top margin: {off}");
        assert!(50 < off + h - pad, "bottom margin honored");
        // Walking the cursor up to the top padding band scrolls up by 1.
        assert_eq!(clamp_offset(40, 41, h, len), 39);
        // Walking down into the bottom band scrolls down by 1.
        assert_eq!(clamp_offset(40, 58, h, len), 41);
    }

    #[test]
    fn clamp_offset_degenerate_inputs() {
        // Empty list / zero viewport → offset 0, no panic.
        assert_eq!(clamp_offset(7, 3, 0, 10), 0);
        assert_eq!(clamp_offset(7, 3, 10, 0), 0);
        // List shorter than the viewport → everything fits at offset 0.
        assert_eq!(clamp_offset(3, 4, 20, 5), 0);
    }
}
