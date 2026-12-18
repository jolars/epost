//! Modal fuzzy message picker. Matching and preview parsing run independently
//! on workers, with at most one in-flight request of each kind per picker.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::mail::{html, parse};
use crate::store::index::{Index, MessageRow};
use crate::store::views;
use crate::ui::app::{MsgRef, ParsedBody};
use crate::ui::events::AppEvent;
use crate::ui::reader;
use crate::ui::search::{SearchKind, SearchState};
use crate::ui::style::{pane_block, pane_scrollbar};
use crate::ui::text_input::TextInput;
use crate::ui::width::disp_w;

const SIDE_BY_SIDE_WIDTH: u16 = 100;

type MatchResult = Result<SearchState, String>;
type PreviewResult = (MsgRef, Result<(ParsedBody, MessageRow), String>);

pub struct SearchPicker {
    kind: SearchKind,
    pub query: TextInput,
    pub filter_query: TextInput,
    filtering: bool,
    pub selected: usize,
    offset: usize,
    results: Vec<MessageRow>,
    has_published_results: bool,
    state: Option<SearchState>,
    match_rx: Option<Receiver<MatchResult>>,
    match_error: Option<String>,
    filter_error: Option<String>,
    accept_pending: bool,
    preview_target: Option<MsgRef>,
    preview_rx: Option<Receiver<PreviewResult>>,
    preview: Option<Result<(ParsedBody, MessageRow), String>>,
    preview_lines: Option<(u16, Vec<Line<'static>>)>,
    preview_scroll: usize,
    preview_limit: usize,
    results_inner: Rect,
    preview_area: Rect,
    cache_path: PathBuf,
    wake: Option<Sender<AppEvent>>,
}

impl SearchPicker {
    pub fn new(
        kind: SearchKind,
        cache_path: PathBuf,
        prior_msgid: Option<String>,
        wake: Option<Sender<AppEvent>>,
    ) -> Self {
        let worker_kind = kind.clone();
        let path = cache_path.clone();
        let match_rx = spawn_match(wake.clone(), move || {
            let index = Index::open(&path).map_err(|e| format!("open index: {e:#}"))?;
            let (rows, waiting, sent) = match &worker_kind {
                SearchKind::Local { account, folder } => {
                    let projection = views::load(&index, account.as_deref(), folder)
                        .map_err(|e| format!("list scope: {e:#}"))?;
                    let mut rows: Vec<_> = projection.rows.into_iter().map(|t| t.row).collect();
                    rows.sort_by_key(|row| std::cmp::Reverse(row.date));
                    (rows, projection.waiting, projection.sent)
                }
                SearchKind::Global { account, folders } => {
                    let rows = index
                        .list_scope(
                            account.as_deref(),
                            (!folders.is_empty()).then_some(folders.as_slice()),
                        )
                        .map_err(|e| format!("list scope: {e:#}"))?;
                    let metadata = views::metadata(&index, account.as_deref())
                        .map_err(|e| format!("waiting conversations: {e:#}"))?;
                    (rows, metadata.waiting, metadata.sent)
                }
            };
            Ok(SearchState::new(
                worker_kind,
                rows,
                prior_msgid,
                waiting,
                sent,
            ))
        });
        Self {
            kind,
            query: TextInput::new(),
            filter_query: TextInput::new(),
            filtering: false,
            selected: 0,
            offset: 0,
            results: Vec::new(),
            has_published_results: false,
            state: None,
            match_rx: Some(match_rx),
            match_error: None,
            filter_error: None,
            accept_pending: false,
            preview_target: None,
            preview_rx: None,
            preview: None,
            preview_lines: None,
            preview_scroll: 0,
            preview_limit: 0,
            results_inner: Rect::default(),
            preview_area: Rect::default(),
            cache_path,
            wake,
        }
    }

    pub fn filtering(&self) -> bool {
        self.filtering
    }

    pub fn toggle_filter_mode(&mut self) {
        self.query.paste_prefix = Default::default();
        self.filter_query.paste_prefix = Default::default();
        self.filtering = !self.filtering;
    }

    pub fn active_input_mut(&mut self) -> &mut TextInput {
        if self.filtering {
            &mut self.filter_query
        } else {
            &mut self.query
        }
    }

    fn current_match(&self, state: &SearchState) -> bool {
        state.query.as_str() == self.query.as_str()
            && state.filter_query.as_str() == self.filter_query.as_str()
    }

    pub fn query_changed(&mut self) {
        self.accept_pending = false;
        self.refresh();
    }

    /// The latest query is queued implicitly while a match job owns the haystack.
    /// Moving the state into that worker avoids cloning the entire mailbox.
    fn refresh(&mut self) {
        if self.match_rx.is_some()
            || self
                .state
                .as_ref()
                .is_none_or(|state| self.current_match(state))
        {
            return;
        }
        let mut state = self.state.take().expect("checked state");
        state.query = self.query.clone();
        state.filter_query = self.filter_query.clone();
        self.match_rx = Some(spawn_match(self.wake.clone(), move || {
            state.refresh();
            Ok(state)
        }));
    }

    pub fn poll(&mut self) -> bool {
        if let Some(rx) = &self.match_rx {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err("search worker disconnected".into())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.match_rx = None;
                match result {
                    Ok(state) => {
                        if self.current_match(&state) {
                            self.filter_error = state.filter_error.clone();
                            // Partial filter tokens are common while typing.
                            // Keep the last valid result pane instead of
                            // clearing it and changing the count on each letter.
                            if self.filter_error.is_none() {
                                self.has_published_results = true;
                                self.results = state
                                    .results
                                    .iter()
                                    .filter_map(|(i, _)| state.haystack.get(*i))
                                    .cloned()
                                    .collect();
                                self.selected = 0;
                                self.offset = 0;
                            }
                        }
                        self.state = Some(state);
                        self.refresh();
                    }
                    Err(error) => {
                        self.match_error = Some(error);
                        self.results.clear();
                    }
                }
            }
        }
        if self.accept_pending && self.match_rx.is_none() {
            self.accept_pending = false;
            if !self.results.is_empty() && self.filter_error.is_none() {
                return true;
            }
        }
        self.poll_preview();
        false
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.results.len().saturating_sub(1));
    }

    pub fn scroll_preview(&mut self, delta: isize) {
        self.preview_scroll = self
            .preview_scroll
            .saturating_add_signed(delta)
            .min(self.preview_limit);
    }

    pub fn preview_page(&mut self, down: bool) {
        let step = self.preview_area.height.saturating_sub(3).max(1) as isize;
        self.scroll_preview(if down { step } else { -step });
    }

    /// Enter opens only results corresponding to the current query, never a
    /// stale selection from a previous asynchronous match.
    pub fn accept(&mut self) -> Option<(SearchState, usize)> {
        if self.match_rx.is_some() {
            self.accept_pending = true;
            return None;
        }
        if self.results.is_empty() || self.filter_error.is_some() {
            return None;
        }
        let mut state = self.state.take()?;
        if let Some(Ok((_, row))) = &self.preview
            && self
                .results
                .get(self.selected)
                .is_some_and(|selected| MsgRef::of(row).matches(selected))
        {
            state.patch_msg(&MsgRef::of(row), &row.path, &row.flags);
        }
        state.query = self.query.clone();
        state.filter_query = self.filter_query.clone();
        Some((state, self.selected.min(self.results.len() - 1)))
    }

    fn poll_preview(&mut self) {
        let row = self.results.get(self.selected).cloned();
        let target = row.as_ref().map(MsgRef::of);
        if target != self.preview_target {
            self.preview_target = target.clone();
            self.preview = None;
            self.preview_lines = None;
            self.preview_scroll = 0;
            self.preview_limit = 0;
        }
        if let Some(rx) = &self.preview_rx {
            match rx.try_recv() {
                Ok((loaded, result)) => {
                    self.preview_rx = None;
                    if Some(&loaded) == target.as_ref() {
                        if let Ok((_, current)) = &result {
                            if let Some(state) = self.state.as_mut() {
                                state.patch_msg(&loaded, &current.path, &current.flags);
                            }
                            if let Some(row) = self.results.get_mut(self.selected) {
                                row.path = current.path.clone();
                                row.flags = current.flags.clone();
                            }
                        }
                        self.preview = Some(result);
                        self.preview_lines = None;
                    }
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.preview_rx = None;
                    self.preview = Some(Err("preview worker disconnected".into()));
                    self.preview_lines = None;
                }
            }
        }
        if self.preview.is_some() {
            return;
        }
        if let (Some(row), Some(target)) = (row, target) {
            let wake = self.wake.clone();
            let cache = self.cache_path.clone();
            let (tx, rx) = mpsc::channel();
            self.preview_rx = Some(rx);
            std::thread::spawn(move || {
                let result = load_preview(&row, &cache);
                let _ = tx.send((target, result));
                if let Some(wake) = wake {
                    let _ = wake.send(AppEvent::Wake);
                }
            });
        }
    }

    pub fn mouse(&mut self, event: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        let point = (event.column, event.row);
        let contains = |r: Rect| {
            point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
        };
        if contains(self.results_inner) {
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let row = self.offset + (event.row - self.results_inner.y) as usize;
                    if row < self.results.len() {
                        self.selected = row;
                    }
                }
                MouseEventKind::ScrollDown => self.move_selection(3),
                MouseEventKind::ScrollUp => self.move_selection(-3),
                _ => {}
            }
        } else if contains(self.preview_area) {
            match event.kind {
                MouseEventKind::ScrollDown => self.scroll_preview(3),
                MouseEventKind::ScrollUp => self.scroll_preview(-3),
                _ => {}
            }
        }
    }
}

fn spawn_match(
    wake: Option<Sender<AppEvent>>,
    work: impl FnOnce() -> MatchResult + Send + 'static,
) -> Receiver<MatchResult> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        if let Some(wake) = wake {
            let _ = wake.send(AppEvent::Wake);
        }
    });
    rx
}

fn load_preview(
    row: &MessageRow,
    cache: &std::path::Path,
) -> Result<(ParsedBody, MessageRow), String> {
    let mut current = row.clone();
    let body = parse::read_body(&current.path)
        .or_else(|_| {
            // Maildir flag flips may have renamed the file since the snapshot.
            let index = Index::open(cache)?;
            current = index
                .get(&row.msgid, &row.account, &row.folder)?
                .ok_or_else(|| anyhow::anyhow!("message no longer exists"))?;
            parse::read_body(&current.path)
        })
        .map_err(|e| format!("{e:#}"))?;
    Ok((
        ParsedBody {
            msgid: current.msgid.clone(),
            to: body.to,
            cc: body.cc,
            bcc: body.bcc,
            blocks: body.html.as_deref().map(html::parse).unwrap_or_default(),
            raw_html: None,
            plain_fallback: body.plain,
            cid_parts: Default::default(),
            attachments: body.attachments,
        },
        current,
    ))
}

/// The popup keeps a small margin around the normal inbox. A horizontal
/// split is used only when both columns can retain a readable text width.
fn popup_rect(area: Rect) -> Rect {
    let margin_x = area.width / 20;
    let margin_y = area.height / 12;
    Rect::new(
        area.x + margin_x,
        area.y + margin_y,
        area.width.saturating_sub(2 * margin_x),
        area.height.saturating_sub(2 * margin_y),
    )
}

fn content_areas(area: Rect) -> (Rect, Rect) {
    let panes = if area.width >= SIDE_BY_SIDE_WIDTH {
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).split(area)
    } else {
        Layout::vertical([Constraint::Percentage(42), Constraint::Percentage(58)]).split(area)
    };
    (panes[0], panes[1])
}

pub fn draw(f: &mut Frame, area: Rect, picker: &mut SearchPicker) {
    let popup = popup_rect(area);
    let title = match &picker.kind {
        SearchKind::Local { folder, .. } => format!(" Search · {} ", views::display_name(folder)),
        SearchKind::Global { .. } => " Search · global ".into(),
    };
    f.buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
    f.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(title);
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    let show_both = inner.height >= 8;
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(show_both)),
        Constraint::Min(0),
        Constraint::Length(u16::from(inner.height >= 8)),
    ])
    .split(inner);
    if show_both || !picker.filtering {
        draw_input(
            f,
            parts[0],
            "Query",
            "subject or sender",
            &picker.query,
            !picker.filtering,
        );
    }
    if show_both || picker.filtering {
        let area = if show_both { parts[1] } else { parts[0] };
        draw_input(
            f,
            area,
            "Filters",
            "e.g. is:waiting is:sent",
            &picker.filter_query,
            picker.filtering,
        );
    }
    let (results, preview) = content_areas(parts[2]);
    draw_results(f, results, picker);
    draw_preview(f, preview, picker);
    let (help, style) = if let Some(error) = &picker.filter_error {
        (
            format!(" {error}  ·  Ctrl-G Switch field "),
            Style::default().fg(Color::Yellow),
        )
    } else {
        let help = if inner.width >= 78 {
            " Ctrl-G Switch field  ·  ↑↓ Select  ·  Enter Open  ·  Esc Close  ·  PgUp/PgDn Preview "
        } else {
            " Ctrl-G Switch field  ·  Enter Open  ·  Esc Close "
        };
        (help.into(), Style::default().fg(Color::DarkGray))
    };
    f.render_widget(Paragraph::new(help).style(style), parts[3]);
}

fn draw_input(
    f: &mut Frame,
    area: Rect,
    label: &str,
    placeholder: &str,
    input: &TextInput,
    active: bool,
) {
    if area.height == 0 {
        return;
    }
    let prefix = format!("{} {:<7} ", if active { "❯" } else { " " }, label);
    let prefix_width = disp_w(&prefix);
    let prefix_style = Style::default().fg(if active {
        Color::Yellow
    } else {
        Color::DarkGray
    });
    if (area.width as usize) <= prefix_width {
        f.render_widget(Paragraph::new(Line::styled(prefix, prefix_style)), area);
        return;
    }
    let (before, after) = input.as_str().split_at(input.cursor());
    let available = (area.width as usize).saturating_sub(prefix_width + 1);
    let mut start = before.len();
    let mut used = 0;
    for (i, c) in before.char_indices().rev() {
        let width = disp_w(c.encode_utf8(&mut [0; 4]));
        if used + width > available {
            break;
        }
        used += width;
        start = i;
    }
    let mut spans = vec![Span::styled(prefix, prefix_style)];
    if input.is_empty() {
        spans.push(Span::styled(
            placeholder.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        spans.push(Span::raw(before[start..].to_string()));
        spans.push(Span::raw(after.to_string()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    if active {
        f.set_cursor_position((area.x + (prefix_width + used) as u16, area.y));
    }
}

fn draw_results(f: &mut Frame, area: Rect, picker: &mut SearchPicker) {
    // Keep the title and empty state tied to the last published results.
    // Most matches finish within a frame or two, so showing an in-flight
    // label on every keystroke makes the pane border visibly flicker.
    let title = if picker.has_published_results {
        format!(" Results ({}) ", picker.results.len())
    } else {
        " Results ".into()
    };
    let block = pane_block(&title, true);
    picker.results_inner = block.inner(area);
    let width = picker.results_inner.width.saturating_sub(2) as usize;
    let height = picker.results_inner.height as usize;
    if height == 0 {
        f.render_widget(block, area);
        return;
    }
    if picker.results.is_empty() {
        let message = picker
            .match_error
            .as_deref()
            .unwrap_or(if picker.has_published_results {
                "No matches"
            } else if picker.filter_error.is_some() {
                "Enter a valid filter"
            } else {
                "Searching…"
            });
        f.render_widget(Paragraph::new(message).block(block), area);
        return;
    }
    picker.selected = picker.selected.min(picker.results.len() - 1);
    picker.offset = picker
        .offset
        .min(picker.selected)
        .max((picker.selected + 1).saturating_sub(height));
    picker.offset = picker
        .offset
        .min(picker.results.len().saturating_sub(height));
    let end = (picker.offset + height).min(picker.results.len());
    let show_account = match &picker.kind {
        SearchKind::Local { account, .. } | SearchKind::Global { account, .. } => account.is_none(),
    };
    let now = jiff::ZonedDateTime::now();
    let items = picker.results[picker.offset..end]
        .iter()
        .map(|row| {
            ListItem::new(crate::ui::list::render_search_row(
                row,
                show_account,
                width,
                &now,
            ))
        })
        .collect::<Vec<_>>();
    let mut state = ListState::default();
    state.select(Some(picker.selected - picker.offset));
    f.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_symbol("▌ ")
            .highlight_style(Style::default().fg(Color::White).bg(Color::Blue)),
        area,
        &mut state,
    );
    pane_scrollbar(f, area, picker.selected, picker.results.len(), true);
}

fn draw_preview(f: &mut Frame, area: Rect, picker: &mut SearchPicker) {
    picker.preview_area = area;
    let block = pane_block(" Preview ", false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let Some(row) = picker.results.get(picker.selected) else {
        return;
    };
    if picker
        .preview_lines
        .as_ref()
        .is_none_or(|(width, _)| *width != inner.width)
    {
        let parsed = picker
            .preview
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|(body, _)| body);
        let mut lines = reader::message_headers(row, parsed, inner.width);
        lines.push(Line::raw(""));
        match &picker.preview {
            Some(Ok((body, _))) => lines.extend(
                reader::layout(
                    &body.blocks,
                    inner.width,
                    &body.attachments,
                    body.plain_fallback.as_deref(),
                    None,
                    None,
                )
                .lines,
            ),
            Some(Err(error)) => {
                lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)))
            }
            None => lines.push(Line::styled(
                "Loading preview…",
                Style::default().fg(Color::DarkGray),
            )),
        }
        picker.preview_lines = Some((inner.width, lines));
    }
    let (_, lines) = picker
        .preview_lines
        .as_ref()
        .expect("preview layout cached");
    let total = lines.len();
    picker.preview_limit = total.saturating_sub(inner.height as usize);
    picker.preview_scroll = picker.preview_scroll.min(picker.preview_limit);
    let end = (picker.preview_scroll + inner.height as usize).min(total);
    f.render_widget(
        Paragraph::new(lines[picker.preview_scroll..end].to_vec()),
        inner,
    );
    pane_scrollbar(f, area, picker.preview_scroll, total, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::{Duration, Instant};

    use crate::config::Config;
    use crate::store::thread::ThreadedRow;
    use crate::ui::app::{App, Mode, Pane, ScanState};
    use crate::ui::keys;

    fn fixture() -> (tempfile::TempDir, App, Config) {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("index.sqlite");
        let cfg = Config::default();
        let mut index = Index::open(&cache).unwrap();
        let mut rows = Vec::new();
        for (i, subject) in ["Alpha notice", "Beta report", "Gamma update"]
            .into_iter()
            .enumerate()
        {
            let path = dir.path().join(format!("message-{i}:2,"));
            let body = format!(
                "Message-ID: <{i}@example.test>\r\nFrom: a@example.test\r\nTo: b@example.test\r\nSubject: {subject}\r\nContent-Type: text/html\r\n\r\n<h1>Preview {subject}</h1><p>{}</p>",
                "Long body content. ".repeat(150)
            );
            std::fs::write(&path, body).unwrap();
            let row = MessageRow {
                msgid: format!("{i}@example.test"),
                account: "work".into(),
                folder: "INBOX".into(),
                path,
                date: (10 - i) as i64,
                from_addr: Some("a@example.test".into()),
                subject: Some(subject.into()),
                in_reply: None,
                refs: vec![],
                flags: String::new(),
            };
            index.upsert(&row).unwrap();
            rows.push(ThreadedRow { depth: 0, row });
        }
        let mut app = App::new(&cfg, cache, None, None);
        app.inbox_mut().scan = ScanState::Ready(rows);
        app.inbox_mut().focus = Pane::Reader;
        app.inbox_mut().selected = 2;
        (dir, app, cfg)
    }

    fn wait_until(app: &mut App, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(app) {
            app.poll_search_picker();
            assert!(Instant::now() < deadline, "picker worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn press(app: &mut App, cfg: &Config, code: KeyCode) {
        keys::handle(app, cfg, KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn picker_preview_resizes_and_cancel_preserves_inbox() {
        let (_dir, mut app, cfg) = fixture();
        press(&mut app, &cfg, KeyCode::Char('/'));
        assert_eq!(app.mode, Mode::Search);
        wait_until(&mut app, |app| {
            app.inbox()
                .search_picker
                .as_ref()
                .is_some_and(|p| p.preview.as_ref().is_some_and(Result::is_ok))
        });
        assert_eq!(app.inbox().selected, 2);
        assert!(app.inbox().search.is_none());
        assert_eq!(app.inbox().focus, Pane::Reader);
        press(&mut app, &cfg, KeyCode::Down);
        wait_until(&mut app, |app| {
            app.inbox().search_picker.as_ref().is_some_and(|p| {
                p.preview.as_ref().is_some_and(|result| {
                    result
                        .as_ref()
                        .is_ok_and(|(_, row)| row.msgid == "1@example.test")
                })
            })
        });
        for (width, height) in [(140, 38), (76, 35), (24, 10), (6, 4)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| crate::ui::app::draw(f, &mut app))
                .unwrap();
            let picker = app.inbox().search_picker.as_ref().unwrap();
            if width == 140 {
                assert!(picker.results_inner.right() <= picker.preview_area.x);
                assert_eq!(picker.results_inner.y - 1, picker.preview_area.y);
            } else if width == 76 {
                assert!(picker.results_inner.bottom() <= picker.preview_area.y);
                assert_eq!(picker.results_inner.x - 1, picker.preview_area.x);
                assert!(
                    picker
                        .preview_lines
                        .as_ref()
                        .unwrap()
                        .1
                        .iter()
                        .any(|line| line.to_string().contains("Preview Beta report"))
                );
                assert!(picker.preview_limit > 0);
                press(&mut app, &cfg, KeyCode::PageDown);
                assert!(app.inbox().search_picker.as_ref().unwrap().preview_scroll > 0);
            }
        }
        // The normal tick may load the original inbox selection, but must
        // never mark the independently previewed result as seen.
        app.ensure_body_for_selection();
        let index = Index::open(&app.cache_path).unwrap();
        assert!(
            !index
                .get("1@example.test", "work", "INBOX")
                .unwrap()
                .unwrap()
                .flags
                .contains('S')
        );
        press(&mut app, &cfg, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.inbox().selected, 2);
        assert_eq!(app.inbox().focus, Pane::Reader);
        assert!(app.inbox().search_picker.is_none());
    }

    #[test]
    fn result_pane_keeps_its_last_frame_while_matching() {
        let (_dir, mut app, cfg) = fixture();
        press(&mut app, &cfg, KeyCode::Char('/'));
        let mut terminal = Terminal::new(TestBackend::new(72, 10)).unwrap();
        let render = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            let picker = app.inbox_mut().search_picker.as_mut().unwrap();
            terminal
                .draw(|f| draw_results(f, f.area(), picker))
                .unwrap();
            terminal.backend().buffer().clone()
        };
        let text = |buffer: &ratatui::buffer::Buffer| {
            buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let set_query = |app: &mut App, query: &str| {
            let picker = app.inbox_mut().search_picker.as_mut().unwrap();
            picker.query = TextInput::from_string(query);
            picker.query_changed();
        };
        let settled = |app: &App| {
            app.inbox()
                .search_picker
                .as_ref()
                .is_some_and(|p| p.match_rx.is_none())
        };

        let initial = render(&mut app, &mut terminal);
        assert!(text(&initial).contains("Searching…"));
        set_query(&mut app, "zzzzzzzzzzzz");
        wait_until(&mut app, settled);
        let empty = render(&mut app, &mut terminal);
        assert!(text(&empty).contains("Results (0)"));
        assert!(text(&empty).contains("No matches"));

        set_query(&mut app, "beta");
        // Draw before draining the worker response, even if it already ran.
        assert_eq!(render(&mut app, &mut terminal), empty);
        wait_until(&mut app, settled);
        let matching = render(&mut app, &mut terminal);
        assert!(text(&matching).contains("Results (1)"));
        assert!(text(&matching).contains("Beta report"));

        set_query(&mut app, "zzzzzzzzzzzz");
        assert_eq!(render(&mut app, &mut terminal), matching);
        wait_until(&mut app, settled);
        assert_eq!(render(&mut app, &mut terminal), empty);
    }

    #[test]
    fn ctrl_g_switches_fields_and_accepts_the_combination() {
        let (_dir, mut app, cfg) = fixture();
        press(&mut app, &cfg, KeyCode::Char('/'));
        let control = |app: &mut App, c| {
            keys::handle(
                app,
                &cfg,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
            )
        };
        let paste = |app: &mut App, text| {
            crate::ui::paste::insert(app, &cfg, text, crate::ui::paste::Placement::Cursor)
        };
        let settled = |app: &App| {
            app.inbox()
                .search_picker
                .as_ref()
                .is_some_and(|p| p.match_rx.is_none())
        };
        paste(&mut app, "a");
        wait_until(&mut app, settled);
        let prior_count = app.inbox().search_picker.as_ref().unwrap().results.len();
        assert!(prior_count > 1);

        control(&mut app, 'g');
        paste(&mut app, "is:unr");
        wait_until(&mut app, settled);
        let picker = app.inbox().search_picker.as_ref().unwrap();
        assert!(picker.filtering());
        assert_eq!(picker.query.as_str(), "a");
        assert_eq!(
            picker.results.len(),
            prior_count,
            "incomplete filter should not clear results"
        );
        assert!(picker.filter_error.is_some());
        press(&mut app, &cfg, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Search);

        control(&mut app, 'u');
        paste(&mut app, "unread subject:report");
        wait_until(&mut app, settled);
        let picker = app.inbox().search_picker.as_ref().unwrap();
        assert_eq!(picker.results.len(), 1);
        assert_eq!(picker.results[0].msgid, "1@example.test");
        assert!(picker.filter_error.is_none());

        // Both inputs remain visible, and editing one does not overwrite the other.
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal
            .draw(|f| crate::ui::app::draw(f, &mut app))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("Query"));
        assert!(text.contains("Filters"));
        assert!(text.contains("unread subject:report"));
        control(&mut app, 'g');
        control(&mut app, 'u');
        paste(&mut app, "beta");
        assert_eq!(
            app.inbox()
                .search_picker
                .as_ref()
                .unwrap()
                .filter_query
                .as_str(),
            "unread subject:report"
        );
        press(&mut app, &cfg, KeyCode::Enter);
        wait_until(&mut app, |app| app.mode == Mode::Normal);
        let state = app.inbox().search.as_ref().unwrap();
        assert_eq!(state.query.as_str(), "beta");
        assert_eq!(state.filter_query.as_str(), "unread subject:report");
        assert_eq!(
            app.inbox().selected_msgid().as_deref(),
            Some("1@example.test")
        );
    }

    #[test]
    fn enter_during_matching_opens_only_latest_query() {
        let (_dir, mut app, cfg) = fixture();
        press(&mut app, &cfg, KeyCode::Char('g'));
        press(&mut app, &cfg, KeyCode::Char('/'));
        for c in "beta".chars() {
            press(&mut app, &cfg, KeyCode::Char(c));
        }
        press(&mut app, &cfg, KeyCode::Enter);
        wait_until(&mut app, |app| app.mode == Mode::Normal);
        assert!(app.inbox().search_picker.is_none());
        assert_eq!(
            app.inbox().selected_msgid().as_deref(),
            Some("1@example.test")
        );
        assert_eq!(app.inbox().search.as_ref().unwrap().query.as_str(), "beta");
        assert_eq!(app.inbox().focus, Pane::Reader);
        // Reopening then cancelling keeps the committed results and cursor.
        press(&mut app, &cfg, KeyCode::Char('/'));
        press(&mut app, &cfg, KeyCode::Esc);
        assert_eq!(
            app.inbox().selected_msgid().as_deref(),
            Some("1@example.test")
        );
        assert_eq!(app.inbox().search.as_ref().unwrap().query.as_str(), "beta");
    }
}
