use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::config;
use crate::config::Config;
use crate::mail::compose::{self as mail_compose, Draft};
use crate::mail::mailto::Mailto;
use crate::mail::parse;
use crate::store::sync as store_sync;
use crate::ui::app::{App, Mode, MsgRef, PendingSend, Screen, UndoAction};
use crate::ui::browser;
use crate::ui::compose::{self, ComposeScreen};

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let line = match app.mode {
        Mode::Command => {
            let buf = app.cmdline.as_str();
            let (before, after) = buf.split_at(app.cmdline.cursor());
            Line::from(vec![
                Span::styled(":", Style::default().fg(Color::Yellow)),
                Span::raw(before.to_string()),
                Span::styled(
                    "_",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::SLOW_BLINK),
                ),
                Span::raw(after.to_string()),
            ])
        }
        Mode::LinkPick => Line::from(vec![
            Span::styled("link: ", Style::default().fg(Color::Yellow)),
            Span::raw(app.link_pick_buf.clone()),
            Span::styled("_", Style::default().fg(Color::Yellow)),
        ]),
        Mode::Search => Line::styled(" -- SEARCH -- ", Style::default().fg(Color::DarkGray)),
        _ => {
            if let Some(err) = &app.status_error {
                Line::from(Span::styled(
                    format!(" {err} "),
                    Style::default().fg(Color::Red),
                ))
            } else if let Some(label) = list_visual_label(app) {
                Line::from(Span::styled(
                    label,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(Span::styled(
                    format!(" {} ", mode_label(app.mode)),
                    Style::default().fg(Color::DarkGray),
                ))
            }
        }
    };
    f.render_widget(Paragraph::new(line), area);
    if app.mode == Mode::Command && app.active_compose().is_some() {
        app.file_completion.draw(f, area, f.area());
    }
}

/// Status-row banner while a list-pane multi-select is open, e.g.
/// `-- VISUAL LINE -- 4 selected`. `None` when no selection is active,
/// so the ambient mode label shows instead. Reads from the pinned inbox
/// screen regardless of the active tab — the selection lives there.
fn list_visual_label(app: &App) -> Option<String> {
    let Some(Screen::Inbox(inbox)) = app.screens.first() else {
        return None;
    };
    let anchor = inbox.list_visual?;
    let len = inbox.list_len();
    if len == 0 {
        return None;
    }
    let sel = inbox.selected.min(len - 1);
    let a = anchor.min(len - 1);
    let n = a.max(sel) - a.min(sel) + 1;
    Some(format!(" -- VISUAL LINE -- {n} selected "))
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "-- NORMAL --",
        Mode::Command => "-- COMMAND --",
        Mode::LinkPick => "-- LINK PICK --",
        Mode::AttachmentPick => "-- ATTACH PICK --",
        Mode::Search => "-- SEARCH --",
        // Char-wise vs line-wise lives on `InboxScreen.visual.kind`; the
        // label is the same shape for both — the user reads the
        // selection rendering, not the modeline, to tell them apart.
        Mode::Visual => "-- VISUAL --",
    }
}

/// Parse a command-line input (without the leading `:`) and execute it
/// against the app and config. Sets `app.status_error` on failure so
/// the user sees the result in the cmdline row.
pub fn dispatch(cmd: &str, app: &mut App, cfg: &Config) {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return;
    }
    let mut parts = cmd.split_whitespace();
    let head = parts.next().unwrap_or("");
    match head {
        "q" | "quit" => app.request_quit(),
        "open" => match app.inbox_parsed() {
            Some(body) => {
                if let Err(e) = browser::open_message(body, &cfg.reader.browser) {
                    app.status_error = Some(format!("open: {e:#}"));
                }
            }
            None => {
                app.status_error = Some("open: no parsed body".into());
            }
        },
        "raw" => start_raw(app, RawAction::View(cfg.reader.browser.clone())),
        "yank-raw" => start_raw(app, RawAction::Yank),
        "save-raw" => {
            let dest = cmd[head.len()..].trim();
            if dest.is_empty() {
                app.status_error = Some("save-raw: missing path".into());
                return;
            }
            start_raw(app, RawAction::Save(dest.to_string()));
        }
        "compose" => open_blank_compose(app, cfg),
        "sync" => dispatch_sync(app, cfg),
        "close" => {
            // Open the Save / Discard / Cancel prompt instead of
            // dropping a half-written draft on the floor. The prompt's
            // own key handler then re-issues close (or postpone) for
            // real once the user picks an arm.
            if let Some(Screen::Compose(c)) = app.screens.get_mut(app.active)
                && c.is_dirty()
                && c.confirm_close.is_none()
            {
                c.confirm_close = Some(compose::CloseConfirm);
                return;
            }
            match app.close_active_tab() {
                Ok(()) => {}
                Err(msg) => app.status_error = Some(msg.into()),
            }
        }
        "postpone" => match postpone_active(app, cfg) {
            Ok(()) => {}
            Err(e) => app.status_error = Some(format!("postpone: {e}")),
        },
        "send" => send_active(app, cfg),
        "cancel-send" => cancel_pending_sends(app),
        "edit" => escape_to_external_editor(app),
        "reply" => open_reply(app, cfg, ReplyKind::Reply),
        "reply-all" => open_reply(app, cfg, ReplyKind::ReplyAll),
        "forward" => open_reply(app, cfg, ReplyKind::Forward),
        "archive" => move_named(app, cfg, MoveKind::Archive),
        "spam" => move_named(app, cfg, MoveKind::Spam),
        "trash" => move_named(app, cfg, MoveKind::Trash),
        "mv" => {
            let Some(folder) = parts.next() else {
                app.status_error = Some("mv: missing folder".into());
                return;
            };
            move_to_folder(app, cfg, folder);
        }
        "attach" => attach_path(app, cmd),
        "detach" => detach_index(app, &mut parts),
        "save" => save_attachment(app, cmd),
        "open-attachment" => open_attachment(app, &mut parts, cfg),
        "drag" => drag_attachment_cmd(app, &mut parts, cfg),
        "from" => switch_from(app, cfg, parts.next()),
        "waiting" | "active" | "inbox" => {
            let folder = match head {
                "waiting" => crate::store::views::WAITING,
                "active" => crate::store::views::ACTIVE,
                _ => "INBOX",
            };
            app.switch_to_scope(app.inbox().current_account.clone(), folder);
        }
        "account" => match parts.next() {
            None | Some("all") => app.switch_to_scope(None, "INBOX"),
            Some(name) if cfg.accounts.contains_key(name) => {
                app.switch_to_scope(Some(name.to_string()), "INBOX");
            }
            Some(other) => {
                app.status_error = Some(format!("account: unknown {other:?}"));
            }
        },
        other => {
            app.status_error = Some(format!("unknown command: {other:?}"));
        }
    }
}

enum RawAction {
    View(Vec<String>),
    Yank,
    Save(String),
}

pub enum RawOutput {
    Status(String),
    Bytes(Vec<u8>),
}

pub type RawResult = anyhow::Result<RawOutput>;

fn start_raw(app: &mut App, action: RawAction) {
    if app.active != 0 {
        app.status_error = Some("raw: select a message in the inbox tab".into());
        return;
    }
    let Some(row) = app.inbox().selected_message_row().cloned() else {
        app.status_error = Some("raw: no selected message".into());
        return;
    };
    if app.raw_rx.is_some() {
        app.status_error = Some("raw: another source operation is running".into());
        return;
    }
    let cache_path = app.cache_path.clone();
    let wake = app.event_tx.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    app.raw_rx = Some(rx);
    std::thread::spawn(move || {
        let result = run_raw(action, &row, &cache_path);
        let _ = tx.send(result);
        if let Some(wake) = wake {
            let _ = wake.send(crate::ui::events::AppEvent::Wake);
        }
    });
}

fn run_raw(
    action: RawAction,
    row: &crate::store::index::MessageRow,
    cache_path: &std::path::Path,
) -> RawResult {
    use anyhow::Context;
    use std::io::Write;
    let bytes = match std::fs::read(&row.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A watcher refresh may have updated the path since selection.
            let index = crate::store::index::Index::open(cache_path)?;
            let current = index
                .get(&row.msgid, &row.account, &row.folder)?
                .context("message is no longer indexed")?;
            std::fs::read(&current.path).context("reading message source")?
        }
        result => result.context("reading message source")?,
    };
    match action {
        RawAction::View(cmd) => {
            browser::open_attachment(
                &parse::Attachment {
                    filename: "message.txt".into(),
                    bytes,
                },
                &cmd,
            )?;
            Ok(RawOutput::Status("opening message source".into()))
        }
        RawAction::Yank => Ok(RawOutput::Bytes(bytes)),
        RawAction::Save(dest) => {
            let target =
                resolve_save_path(Some(&dest), "message.eml").map_err(anyhow::Error::msg)?;
            let parent = target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut tmp =
                tempfile::NamedTempFile::new_in(parent).context("creating export file")?;
            tmp.write_all(&bytes).context("writing message source")?;
            tmp.persist_noclobber(&target)
                .with_context(|| format!("saving {}", target.display()))?;
            Ok(RawOutput::Status(format!("saved: {}", target.display())))
        }
    }
}

pub fn poll_raw(app: &mut App, cfg: &Config) {
    use crate::ui::clipboard::{self, YankOutcome};
    use std::sync::mpsc::TryRecvError;
    let Some(rx) = &app.raw_rx else {
        return;
    };
    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("worker died")),
    };
    app.raw_rx = None;
    app.status_error = Some(match result {
        Ok(RawOutput::Status(status)) => status,
        Ok(RawOutput::Bytes(bytes)) => {
            match clipboard::yank_bytes(&bytes, cfg, app.event_tx.as_ref()) {
                YankOutcome::Sent => format!("yanked {} bytes of message source", bytes.len()),
                YankOutcome::Spawned(rx) => {
                    app.clipboard_rx = Some(rx);
                    "copying message source".into()
                }
                YankOutcome::Failed(e) => format!("yank-raw: {e}"),
            }
        }
        Err(e) => format!("raw: {e:#}"),
    });
}

/// The three account-config-driven move targets. Sits alongside `:mv
/// <folder>` so the cross-folder primitive has both a "well-known
/// destination" form (driven by `[accounts.*]` config) and a free-form
/// one.
#[derive(Copy, Clone)]
enum MoveKind {
    Archive,
    Spam,
    Trash,
}

impl MoveKind {
    fn label(self) -> &'static str {
        match self {
            MoveKind::Archive => "archive",
            MoveKind::Spam => "spam",
            MoveKind::Trash => "trash",
        }
    }

    fn role(self) -> crate::config::FolderRole {
        match self {
            MoveKind::Archive => crate::config::FolderRole::Archive,
            MoveKind::Spam => crate::config::FolderRole::Spam,
            MoveKind::Trash => crate::config::FolderRole::Trash,
        }
    }
}

/// Resolve the selected row's account → look up the configured target
/// folder for `kind` → dispatch the move. Errors land in
/// `app.status_error`; success leaves `move_selected_to` to set the
/// "moved to X" message.
fn move_named(app: &mut App, cfg: &Config, kind: MoveKind) {
    // A live list-visual selection takes over: act on the whole range
    // rather than the single cursor row.
    if app.inbox().list_visual.is_some() {
        move_range_named(app, cfg, kind);
        return;
    }
    let label = kind.label();
    let Some(row) = app.inbox().selected_message_row().cloned() else {
        app.status_error = Some(format!("{label}: no message selected"));
        return;
    };
    let Some(account) = cfg.accounts.get(&row.account) else {
        app.status_error = Some(format!("{label}: unknown account {}", row.account));
        return;
    };
    if account.role_disk_name(kind.role()).is_none() {
        app.status_error = Some(format!(
            "{label}: no {label} configured for {}",
            row.account
        ));
        return;
    }
    // The role's display label (`"Archive"` / `"Spam"` / `"Trash"`)
    // is what `move_selected_to` expects as the target — it resolves
    // the on-disk path via the binding list and writes that label
    // into the index.
    let target = kind.role().label().to_string();
    app.move_selected_to(&target, cfg);
}

/// Re-export for the `a` / `D` keybindings: dispatch the same `:archive`
/// / `:trash` path the cmdline would, so account/folder resolution lives
/// in one place.
pub fn archive_selected(app: &mut App, cfg: &Config) {
    move_named(app, cfg, MoveKind::Archive);
}

pub fn trash_selected(app: &mut App, cfg: &Config) {
    move_named(app, cfg, MoveKind::Trash);
}

/// Trash every message in the same thread as the current selection.
///
/// The visible inbox is laid out by `build_threads` as flat thread
/// blocks (root at `depth == 0` followed by all descendants), so the
/// thread is the slice from the nearest preceding `depth == 0` up to
/// the next one. Cross-folder routing is per-row: each message's own
/// account decides which Trash folder it lands in. Messages on accounts
/// without a configured `trash_folder` are skipped (and counted in the
/// status row) rather than failing the whole batch. The collected moves
/// land as a single `UndoAction::Batch` so `u` restores the entire
/// thread in one step.
///
/// Disabled in `/` search mode — search results are flat (not threaded)
/// so "the thread" isn't a meaningful concept; the user can `d`
/// individual rows or escape search first.
pub fn trash_thread_selected(app: &mut App, cfg: &Config) {
    if app.inbox().search.is_some() {
        app.status_error = Some("trash-thread: not available in search".into());
        return;
    }
    // `D` trashes the cursor's whole thread, not the multi-select range —
    // drop any open selection so its highlight band doesn't linger.
    app.inbox_mut().list_visual = None;
    let (start, members) = {
        let inbox = app.inbox();
        let Some(range) = inbox.selected_thread_range() else {
            app.status_error = Some("trash-thread: no message selected".into());
            return;
        };
        let start = inbox.visible_index(range.start);
        let members: Vec<MsgRef> = inbox.threaded()[range]
            .iter()
            .map(|t| MsgRef::of(&t.row))
            .collect();
        (start, members)
    };
    // Filter out messages on accounts without a configured Trash; report
    // them as skipped so the user knows what didn't move.
    let mut targets: Vec<MsgRef> = Vec::with_capacity(members.len());
    let mut skipped = 0usize;
    for member in &members {
        let Some(account) = cfg.accounts.get(&member.account) else {
            skipped += 1;
            continue;
        };
        if account
            .role_disk_name(crate::config::FolderRole::Trash)
            .is_none()
        {
            skipped += 1;
            continue;
        }
        targets.push(member.clone());
    }
    if targets.is_empty() {
        app.status_error = Some(format!(
            "trash-thread: no trash configured for any of the {} message(s)",
            members.len()
        ));
        return;
    }
    // Park the selection at the thread's start row. After each per-row
    // drop, the row that was below slides into this index, so by the
    // end the cursor lands on the row that replaced the thread (or the
    // last surviving row if the thread sat at the end of the list).
    app.inbox_mut().selected = start;
    let target = MoveKind::Trash.role().label().to_string();
    let mut actions: Vec<UndoAction> = Vec::with_capacity(targets.len());
    for member in &targets {
        if let Some(action) = app.move_msgid_to(member, &target, cfg) {
            actions.push(action);
        }
    }
    let moved = actions.len();
    let total = members.len();
    if !actions.is_empty() {
        app.undo_stack.record(UndoAction::Batch(actions));
    }
    app.status_error = Some(if skipped == 0 {
        format!("trashed thread ({moved} of {total})")
    } else {
        format!("trashed thread ({moved} of {total}, skipped {skipped})")
    });
}

/// `(msgid, account)` for every row in the active list-visual range, in
/// list order. `None` when no multi-select is active (so callers fall
/// back to single-row behaviour); `Some(empty)` only when the list
/// itself is empty.
fn list_visual_members(app: &App) -> Option<Vec<MsgRef>> {
    let inbox = app.inbox();
    let anchor = inbox.list_visual?;
    let len = inbox.list_len();
    if len == 0 {
        return Some(Vec::new());
    }
    let sel = inbox.selected.min(len - 1);
    let a = anchor.min(len - 1);
    let (lo, hi) = (a.min(sel), a.max(sel));
    let mut out = Vec::with_capacity(hi - lo + 1);
    for i in lo..=hi {
        if let Some(r) = inbox.row_at(i) {
            out.push(MsgRef::of(r));
        }
    }
    Some(out)
}

/// Apply a role-based move (`archive` / `spam` / `trash`) to every
/// message in the active list-visual selection. Routing is per-row:
/// each message lands in its own account's configured role folder, and
/// rows on accounts without that role are skipped and counted (rather
/// than failing the batch). Collected moves land as one
/// `UndoAction::Batch` so `u` reverses the entire selection.
fn move_range_named(app: &mut App, cfg: &Config, kind: MoveKind) {
    let label = kind.label();
    let members = list_visual_members(app).unwrap_or_default();
    // Consume the selection up front — the action fires once regardless
    // of outcome, and leaving the highlight band up after acting reads
    // as "nothing happened".
    app.inbox_mut().list_visual = None;
    if members.is_empty() {
        app.status_error = Some(format!("{label}: empty selection"));
        return;
    }
    let mut targets: Vec<MsgRef> = Vec::with_capacity(members.len());
    let mut skipped = 0usize;
    for member in &members {
        match cfg.accounts.get(&member.account) {
            Some(account) if account.role_disk_name(kind.role()).is_some() => {
                targets.push(member.clone());
            }
            _ => skipped += 1,
        }
    }
    if targets.is_empty() {
        app.status_error = Some(format!(
            "{label}: no {label} configured for any of the {} message(s)",
            members.len()
        ));
        return;
    }
    let target = kind.role().label().to_string();
    let mut actions: Vec<UndoAction> = Vec::with_capacity(targets.len());
    for member in &targets {
        if let Some(action) = app.move_msgid_to(member, &target, cfg) {
            actions.push(action);
        }
    }
    let moved = actions.len();
    let total = members.len();
    if !actions.is_empty() {
        app.undo_stack.record(UndoAction::Batch(actions));
    }
    app.status_error = Some(if skipped == 0 {
        format!("{label}: moved {moved} of {total}")
    } else {
        format!("{label}: moved {moved} of {total}, skipped {skipped}")
    });
}

/// `:mv <folder>` — range-aware. Moves the whole list-visual selection
/// to `folder` when one is active (one batched undo), otherwise the
/// single selected row. Rows whose account has no such folder surface
/// their own per-row error from `move_msgid_to` and are simply not
/// counted in `moved`.
fn move_to_folder(app: &mut App, cfg: &Config, folder: &str) {
    let Some(members) = list_visual_members(app) else {
        app.move_selected_to(folder, cfg);
        return;
    };
    app.inbox_mut().list_visual = None;
    if members.is_empty() {
        app.status_error = Some("mv: empty selection".into());
        return;
    }
    let mut actions: Vec<UndoAction> = Vec::with_capacity(members.len());
    for member in &members {
        if let Some(action) = app.move_msgid_to(member, folder, cfg) {
            actions.push(action);
        }
    }
    let moved = actions.len();
    let total = members.len();
    if !actions.is_empty() {
        app.undo_stack.record(UndoAction::Batch(actions));
    }
    app.status_error = Some(format!("moved {moved} of {total} to {folder}"));
}

/// Toggle a maildir flag (`S` / `F` / `T`) across the list-visual
/// selection, or the single selected row when no multi-select is
/// active. Drives the `m` / `*` / `x` bindings. Each row toggles
/// independently (so a mixed selection ends up mixed); the per-row undo
/// entries batch into one `u`.
pub fn flag_selection(app: &mut App, flag: char) {
    let Some(members) = list_visual_members(app) else {
        app.toggle_flag_selected(flag);
        return;
    };
    app.inbox_mut().list_visual = None;
    if members.is_empty() {
        return;
    }
    let mut actions: Vec<UndoAction> = Vec::with_capacity(members.len());
    for member in &members {
        if let Some(action) = app.toggle_flag_msgid(flag, member) {
            actions.push(action);
        }
    }
    let toggled = actions.len();
    if !actions.is_empty() {
        app.undo_stack.record(UndoAction::Batch(actions));
    }
    app.status_error = Some(format!("toggled {flag} on {toggled} message(s)"));
}

/// Spawn the `[sync].command` worker if one isn't already running.
/// Mirrors the browser-fallback shell-out from Step 3: the command
/// lives on a `std::thread`, the result lands on `app.sync_rx`, and
/// `App::poll_sync` surfaces the outcome on the cmdline row. The
/// maildir watcher reconciles whatever the sync wrote to disk — we
/// only report on the command itself.
/// `:attach <path>` — queue a file for `multipart/mixed` attachment on
/// the active compose tab. Takes rest-of-line so unquoted spaces are
/// fine; a leading `~/` or bare `~` expands to `$HOME`. Existence + is-file
/// is checked at attach time; the bytes are read at serialize time so
/// the attachment list is just a `Vec<PathBuf>` until `:send`.
fn attach_path(app: &mut App, full_cmd: &str) {
    let raw = full_cmd.trim().strip_prefix("attach").unwrap_or("").trim();
    let Some(c) = app.active_compose_mut() else {
        app.status_error = Some("attach: not on a compose tab".into());
        return;
    };
    if raw.is_empty() {
        c.set_focus(compose::ComposeField::Attach);
        c.attach.selected = c.attachments.len();
        c.attach.adding = Some(crate::ui::text_input::TextInput::new());
        c.attach.completion.clear();
        return;
    }
    match mail_compose::validate_attachment(raw) {
        Ok(path) => {
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            c.attachments.push(path);
            let n = c.attachments.len();
            app.status_error = Some(format!("attached: {name} ({n} total)"));
        }
        Err(e) => app.status_error = Some(format!("attach: {e}")),
    }
}

/// `:detach <n>` — remove the 1-based attachment at index `n` from the
/// active compose tab.
fn detach_index(app: &mut App, parts: &mut std::str::SplitWhitespace) {
    let Some(arg) = parts.next() else {
        app.status_error = Some("detach: missing index".into());
        return;
    };
    let Ok(n) = arg.parse::<usize>() else {
        app.status_error = Some(format!("detach: not a number: {arg}"));
        return;
    };
    let Some(c) = app.active_compose_mut() else {
        app.status_error = Some("detach: not on a compose tab".into());
        return;
    };
    if n == 0 || n > c.attachments.len() {
        app.status_error = Some(format!(
            "detach: index {n} out of range (have {})",
            c.attachments.len()
        ));
        return;
    }
    let removed = c.attachments.remove(n - 1);
    let name = removed
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| removed.display().to_string());
    let rem = c.attachments.len();
    app.status_error = Some(format!("detached: {name} ({rem} remaining)"));
}

/// `:save <n> [path]` — write the inbox-side attachment at index `n` to
/// disk. With no `path`, writes to the current working directory using the
/// attachment's filename. With a directory path, appends the filename;
/// with a full file path, uses it verbatim. Refuses to overwrite an
/// existing file — caller can pick an explicit non-colliding path.
fn save_attachment(app: &mut App, full_cmd: &str) {
    let raw = full_cmd.trim().strip_prefix("save").unwrap_or("").trim();
    let mut parts = raw.splitn(2, char::is_whitespace);
    let Some(idx_arg) = parts.next().filter(|s| !s.is_empty()) else {
        app.status_error = Some("save: missing index".into());
        return;
    };
    let Ok(n) = idx_arg.parse::<usize>() else {
        app.status_error = Some(format!("save: not a number: {idx_arg}"));
        return;
    };
    let dest_arg = parts.next().map(str::trim).filter(|s| !s.is_empty());
    save_attachment_index(app, n, dest_arg);
}

/// `gs` — save the attachment whose inline row the reader cursor is on
/// (or the sole attachment), to the cwd under its own filename.
pub fn save_attachment_under_cursor(app: &mut App) {
    let Some(i) = app.inbox().attachment_under_cursor() else {
        app.status_error = Some("save: move the cursor onto an attachment (or use gf)".into());
        return;
    };
    save_attachment_index(app, i + 1, None);
}

/// Shared core for `:save` and `gs`. `n` is 1-based. With no `dest`,
/// writes to the cwd under the attachment's filename. Refuses to
/// overwrite an existing file.
fn save_attachment_index(app: &mut App, n: usize, dest: Option<&str>) {
    let Some(parsed) = app.inbox_parsed() else {
        app.status_error = Some("save: no parsed body".into());
        return;
    };
    if n == 0 || n > parsed.attachments.len() {
        app.status_error = Some(format!(
            "save: index {n} out of range (have {})",
            parsed.attachments.len()
        ));
        return;
    }
    let att = parsed.attachments[n - 1].clone();
    let target = match resolve_save_path(dest, &att.filename) {
        Ok(p) => p,
        Err(e) => {
            app.status_error = Some(format!("save: {e}"));
            return;
        }
    };
    if target.exists() {
        app.status_error = Some(format!("save: refusing to overwrite {}", target.display()));
        return;
    }
    if let Err(e) = std::fs::write(&target, &att.bytes) {
        app.status_error = Some(format!("save: write {}: {e}", target.display()));
        return;
    }
    app.status_error = Some(format!("saved: {}", target.display()));
}

/// `:drag <n>` — write the attachment to a tempfile and hand it to the
/// `[reader].drag` command (typically `dragon` / `dragon-drop`). The
/// command stays open until the user drops the file into another app;
/// the worker thread runs detached and the tempfile lives until the OS
/// cleans /tmp. Errors when `[reader].drag` is unset.
fn drag_attachment_cmd(app: &mut App, parts: &mut std::str::SplitWhitespace, cfg: &Config) {
    let Some(arg) = parts.next() else {
        app.status_error = Some("drag: missing index".into());
        return;
    };
    let Ok(n) = arg.parse::<usize>() else {
        app.status_error = Some(format!("drag: not a number: {arg}"));
        return;
    };
    drag_attachment_index(app, n, cfg);
}

/// `gd` — drag the attachment whose inline row the reader cursor is on
/// (or the sole attachment) into another app via `[reader].drag`.
pub fn drag_attachment_under_cursor(app: &mut App, cfg: &Config) {
    let Some(i) = app.inbox().attachment_under_cursor() else {
        app.status_error = Some("drag: move the cursor onto an attachment (or use gf)".into());
        return;
    };
    drag_attachment_index(app, i + 1, cfg);
}

/// Shared core for `:drag` and `gd`. `n` is 1-based. Writes the
/// attachment to a tempfile and hands it to `[reader].drag`.
fn drag_attachment_index(app: &mut App, n: usize, cfg: &Config) {
    let Some(parsed) = app.inbox_parsed() else {
        app.status_error = Some("drag: no parsed body".into());
        return;
    };
    if n == 0 || n > parsed.attachments.len() {
        app.status_error = Some(format!(
            "drag: index {n} out of range (have {})",
            parsed.attachments.len()
        ));
        return;
    }
    let att = parsed.attachments[n - 1].clone();
    if let Err(e) = browser::drag_attachment(&att, cfg.reader.drag.as_deref()) {
        app.status_error = Some(format!("drag: {e:#}"));
        return;
    }
    app.status_error = Some(format!("dragging: {}", att.filename));
}

/// `:open-attachment <n>` — write the attachment to a tempfile preserving
/// its extension and hand the path to `[reader].browser` (which is the
/// same xdg-open-style command used by `:open`). The tempfile is left in
/// place because the spawn returns before the viewer reads it.
fn open_attachment(app: &mut App, parts: &mut std::str::SplitWhitespace, cfg: &Config) {
    let Some(arg) = parts.next() else {
        app.status_error = Some("open-attachment: missing index".into());
        return;
    };
    let Ok(n) = arg.parse::<usize>() else {
        app.status_error = Some(format!("open-attachment: not a number: {arg}"));
        return;
    };
    open_attachment_index(app, n, cfg);
}

/// `gx` — open the attachment whose inline row the reader cursor is on
/// (or the sole attachment) in the external viewer.
pub fn open_attachment_under_cursor(app: &mut App, cfg: &Config) {
    let Some(i) = app.inbox().attachment_under_cursor() else {
        app.status_error =
            Some("open-attachment: move the cursor onto an attachment (or use gf)".into());
        return;
    };
    open_attachment_index(app, i + 1, cfg);
}

/// Shared core for `:open-attachment`, `gx`, and the `gf` picker. `n` is
/// 1-based. Writes the attachment to a tempfile preserving its extension
/// and hands the path to `[reader].browser`.
pub fn open_attachment_index(app: &mut App, n: usize, cfg: &Config) {
    let Some(parsed) = app.inbox_parsed() else {
        app.status_error = Some("open-attachment: no parsed body".into());
        return;
    };
    if n == 0 || n > parsed.attachments.len() {
        app.status_error = Some(format!(
            "open-attachment: index {n} out of range (have {})",
            parsed.attachments.len()
        ));
        return;
    }
    let att = parsed.attachments[n - 1].clone();
    if let Err(e) = browser::open_attachment(&att, &cfg.reader.browser) {
        app.status_error = Some(format!("open-attachment: {e:#}"));
        return;
    }
    app.status_error = Some(format!("opening: {}", att.filename));
}

/// Resolve the destination path for `:save`. Tilde-expands a leading `~/`.
/// If `dest` is `None`, returns `<cwd>/<filename>`. If `dest` is a directory,
/// returns `<dest>/<filename>`. Otherwise returns `dest` as-is.
fn resolve_save_path(dest: Option<&str>, filename: &str) -> Result<std::path::PathBuf, String> {
    use std::path::PathBuf;
    let base_name = std::path::Path::new(filename)
        .file_name()
        .map(|s| s.to_owned())
        .ok_or_else(|| format!("attachment has no usable filename: {filename:?}"))?;
    let Some(dest) = dest else {
        let cwd = std::env::current_dir().map_err(|e| format!("cwd: {e}"))?;
        return Ok(cwd.join(base_name));
    };
    let expanded: PathBuf = if let Some(rest) = dest.strip_prefix("~/") {
        let home =
            std::env::var_os("HOME").ok_or_else(|| "HOME not set, cannot expand ~/".to_string())?;
        PathBuf::from(home).join(rest)
    } else if dest == "~" {
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| "HOME not set".to_string())?)
    } else {
        PathBuf::from(dest)
    };
    if expanded.is_dir() {
        Ok(expanded.join(base_name))
    } else {
        Ok(expanded)
    }
}

fn dispatch_sync(app: &mut App, cfg: &Config) {
    if app.sync_rx.is_some() {
        app.status_error = Some("sync: already running".into());
        return;
    }
    let cmd = match cfg.sync.command.as_ref() {
        Some(c) if !c.is_empty() => c.clone(),
        _ => {
            app.status_error = Some("sync: command not configured".into());
            return;
        }
    };
    app.sync_rx = Some(store_sync::start_worker(cmd, app.event_tx.clone()));
    app.status_error = Some("syncing…".into());
}

fn send_active(app: &mut App, cfg: &Config) {
    let Some(c) = app.active_compose_mut() else {
        app.status_error = Some("send: not on a compose tab".into());
        return;
    };
    let account_name = c.account.clone();
    let origin_draft = c.origin_draft.clone();
    let draft = match c.collect_draft() {
        Ok(d) => d,
        Err(e) => {
            app.status_error = Some(format!("send: read body: {e}"));
            return;
        }
    };
    if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
        app.status_error = Some("send: no recipients".into());
        return;
    }
    let smtp_cmd = match config::smtp_command_for(cfg, &account_name) {
        Ok(c) => c.to_vec(),
        Err(e) => {
            app.status_error = Some(format!("send: {e}"));
            return;
        }
    };
    let spec = crate::store::AccountSpec::from_account(&account_name, &cfg.accounts[&account_name]);
    let Some(drafts) = spec.binding_by_role(config::FolderRole::Drafts) else {
        app.status_error = Some(format!(
            "send: no Drafts folder configured; set accounts.{account_name}.drafts"
        ));
        return;
    };
    // Look up the Sent role on the account-derived binding list so the
    // disk path follows whatever the user wrote in `sent = "..."`.
    let sent_cur_dir = cfg.accounts.get(&account_name).and_then(|a| {
        crate::store::AccountSpec::from_account(&account_name, a)
            .binding_by_role(crate::config::FolderRole::Sent)
            .map(|b| b.path.join("cur"))
    });
    let label = send_label(&draft);
    let delay = std::time::Duration::from_secs(cfg.compose.send_delay_secs);
    let handle = mail_compose::start_send_worker(
        mail_compose::SendRequest {
            draft,
            smtp_cmd,
            sent_cur_dir,
            drafts_cur_dir: drafts.path.join("cur"),
            origin_draft,
            delay,
        },
        app.event_tx.clone(),
    );
    // Keep the whole editor alive until the worker confirms delivery, including
    // undo history and any temporary files holding resumed draft attachments.
    crate::ui::paste::cancel_read(app);
    crate::ui::paste::clear_prefixes(app);
    let Screen::Compose(compose) = app.screens.remove(app.active) else {
        unreachable!("send requires a compose tab")
    };
    app.active = app.active.min(app.screens.len() - 1);
    app.pending_sends.push(PendingSend {
        rx: handle.rx,
        cancel_tx: handle.cancel_tx,
        label: label.clone(),
        compose,
    });
    app.status_error = Some(send_pending_status(&label, cfg.compose.send_delay_secs));
}

/// Initial status message after `:send`. With a non-zero delay, prompt
/// the user that `:cancel-send` is available; with `0` it's an immediate
/// dispatch and the existing "sending: …" wording is accurate.
fn send_pending_status(label: &str, delay_secs: u64) -> String {
    if delay_secs == 0 {
        format!("sending: {label}")
    } else {
        format!("sending in {delay_secs}s: {label} (:cancel-send to abort)")
    }
}

/// `:cancel-send` — fire the cancel signal on every in-flight send.
/// Workers still inside the delay window abort and return
/// `SendOutcome::Cancelled`; ones past the window have already invoked
/// msmtp and the cancel sender is dropped (the `_ =` swallows the
/// resulting `SendError`). Per-send completion still flows through
/// `poll_pending_sends`, which writes the final status.
fn cancel_pending_sends(app: &mut App) {
    if app.pending_sends.is_empty() {
        app.status_error = Some("cancel-send: nothing pending".into());
        return;
    }
    let n = app.pending_sends.len();
    for p in &app.pending_sends {
        let _ = p.cancel_tx.send(());
    }
    app.status_error = Some(if n == 1 {
        "cancel-send: requested".into()
    } else {
        format!("cancel-send: requested ({n})")
    });
}

/// Save the active compose tab as a draft in the account's Drafts
/// folder and close the tab. Shared between `:postpone` and the close
/// prompt's "Save" arm; either entry point returns `Err` with a
/// user-facing message on failure so the host can surface it in the
/// status row (and, for the prompt path, keep the overlay up).
pub fn postpone_active(app: &mut App, cfg: &Config) -> Result<(), String> {
    // Snapshot what we need from the compose tab before releasing the
    // mutable borrow — `app.self_writes` and `close_active_tab` both
    // need it next.
    let (account_name, draft, origin) = {
        let Some(c) = app.active_compose_mut() else {
            return Err("not on a compose tab".into());
        };
        let draft = c.collect_draft().map_err(|e| format!("read body: {e}"))?;
        (c.account.clone(), draft, c.origin_draft.clone())
    };

    let Some(account) = cfg.accounts.get(&account_name) else {
        return Err(format!("unknown account: {account_name}"));
    };
    let spec = crate::store::AccountSpec::from_account(&account_name, account);
    let Some(drafts_binding) = spec.binding_by_role(crate::config::FolderRole::Drafts) else {
        return Err(format!("no Drafts folder configured for {account_name}"));
    };
    let drafts_cur = drafts_binding.path.join("cur");

    let saved = mail_compose::save_draft(&draft, &drafts_cur, &app.self_writes)
        .map_err(|e| format!("save to {}: {e}", drafts_binding.path.display()))?;

    // The new version is saved before the old one is removed. Resolve by
    // Message-ID because synchronization may have renamed the original file.
    if let Some(old) = origin
        && old.path != saved
        && let Err(e) = old.remove()
    {
        app.status_error = Some(format!("postpone: clean old draft: {e}"));
    }
    app.refresh_drafts(cfg, &account_name);

    // Clear the prompt before tearing down the tab (the screen is
    // about to drop, but the close-prompt's contract is "host clears
    // on success" so be explicit).
    if let Some(c) = app.active_compose_mut() {
        c.confirm_close = None;
    }
    app.close_active_tab().map_err(|s| s.to_string())?;
    Ok(())
}

/// Short identifier for a send used in the status row. Prefers the
/// subject; falls back to the first recipient when the subject is
/// empty so the user can still tell concurrent sends apart.
fn send_label(draft: &Draft) -> String {
    let subject = draft.subject.trim();
    if !subject.is_empty() {
        return subject.to_string();
    }
    draft
        .to
        .iter()
        .chain(draft.cc.iter())
        .chain(draft.bcc.iter())
        .find(|r| !r.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "(no subject)".to_string())
}

/// Pub re-export of the cmdline `:compose` handler so the `c`
/// keybinding can open a blank compose tab without going through the
/// cmdline buffer.
pub fn open_blank_compose_external(app: &mut App, cfg: &Config) {
    open_blank_compose(app, cfg);
}

/// `:from [<account>]` — switch the sending identity on the active
/// compose tab. With no argument, opens the same dropdown as Alt-f /
/// Enter-on-From so the user can pick interactively. With an argument
/// it validates against `[accounts.*]` and applies directly. Both
/// paths rewrite `screen.account` (drives SMTP + Sent folder) and the
/// visible `From:` header in lockstep.
fn switch_from(app: &mut App, cfg: &Config, name: Option<&str>) {
    let Some(c) = app.active_compose_mut() else {
        app.status_error = Some("from: not on a compose tab".into());
        return;
    };
    match name {
        None => compose::open_from_picker(c, cfg),
        Some(n) => match compose::set_account(c, cfg, n) {
            Ok(()) => {}
            Err(msg) => app.status_error = Some(format!("from: {msg}")),
        },
    }
}

/// `:edit` — escape from the native body editor into `$EDITOR` under a
/// pty. The main loop's `spawn_pending_editors` picks up the flag,
/// flushes the body to a tempfile, and starts the pty session.
fn escape_to_external_editor(app: &mut App) {
    let Some(c) = app.active_compose_mut() else {
        app.status_error = Some("edit: not on a compose tab".into());
        return;
    };
    if c.editor.is_some() {
        app.status_error = Some("edit: editor already active".into());
        return;
    }
    c.editor_pending = true;
}

fn open_blank_compose(app: &mut App, cfg: &Config) {
    open_mailto_compose(app, cfg, Mailto::default());
}

pub fn open_mailto_compose(app: &mut App, cfg: &Config, mailto: Mailto) {
    // Pre-select the From identity. From an account-scoped inbox the
    // pre-selection is "obvious" — the scope itself implies the sender.
    // From the unified `[all]` scope there is no implied account, so
    // fall back to `[accounts.*].primary = true` (resolved by
    // `config::primary_account_name`, which also handles the
    // alphabetic-tiebreaker for "no primary set" / "multiple primaries").
    // Either way the picker still opens via Enter on the From field if
    // the user wants to switch identity before sending.
    let name = match app.inbox().current_account.clone() {
        Some(scoped) => scoped,
        None => match config::primary_account_name(cfg) {
            Some(n) => n,
            None => {
                app.status_error = Some("compose: no accounts configured".into());
                return;
            }
        },
    };
    let Some(account) = cfg.accounts.get(&name) else {
        // Defensive: scope name should always exist in cfg, but if the
        // user removed the account from config and `:reload` lands, we
        // shouldn't panic — surface a clean error instead.
        app.status_error = Some(format!("compose: unknown account: {name}"));
        return;
    };
    let mut draft = Draft::new_blank(&name, &account.from);
    mailto.apply(&mut draft);
    match ComposeScreen::from_draft(draft, cfg.compose.wrap, cfg.compose.wrap_width) {
        Ok(mut screen) => {
            // `[compose].mode = "external"`: behave like the old
            // pty-only path and spawn `$EDITOR` as soon as the tab
            // renders. Otherwise the native editor is active and the
            // user invokes `:edit` on demand.
            if matches!(cfg.compose.mode, config::ComposeMode::External) {
                screen.editor_pending = true;
            }
            app.open_compose(screen);
        }
        Err(e) => {
            app.status_error = Some(format!("compose: {e}"));
        }
    }
}

/// If the currently-selected list row sits in the active account's
/// Drafts folder, open it in a new compose tab and return `true`.
/// Returns `false` for non-Drafts rows so the caller can fall back to
/// its default Enter behaviour (focusing the reader). Failures while
/// opening a known-Drafts row surface in the status row and still
/// return `true`; the caller treats them as "handled."
pub fn resume_selected_draft_if_drafts(app: &mut App, cfg: &Config) -> bool {
    let Some(row) = app.inbox().selected_message_row().cloned() else {
        return false;
    };
    let Some(account) = cfg.accounts.get(&row.account) else {
        return false;
    };
    if account.drafts.is_none() || row.folder != config::FolderRole::Drafts.label() {
        return false;
    }

    let path = row.path.clone();
    let headers = match parse::read_headers(&path) {
        Ok(Some(h)) => h,
        Ok(None) => {
            app.status_error = Some("resume: failed to parse headers".into());
            return true;
        }
        Err(e) => {
            app.status_error = Some(format!("resume: {e:#}"));
            return true;
        }
    };
    let body = match parse::read_body(&path) {
        Ok(b) => b,
        Err(e) => {
            app.status_error = Some(format!("resume: {e:#}"));
            return true;
        }
    };
    let body_text = body
        .plain
        .clone()
        .or_else(|| body.html.clone())
        .unwrap_or_default();

    let draft = Draft {
        account: row.account.clone(),
        from: headers.from.clone().unwrap_or_else(|| account.from.clone()),
        to: headers.to.clone(),
        cc: headers.cc.clone(),
        bcc: headers.bcc.clone(),
        subject: headers.subject.clone().unwrap_or_default(),
        body: body_text,
        in_reply_to: headers.in_reply.clone(),
        references: headers.refs.clone(),
        attachments: Vec::new(),
    };

    match ComposeScreen::from_draft(draft, cfg.compose.wrap, cfg.compose.wrap_width) {
        Ok(mut screen) => {
            screen.origin_draft = Some(mail_compose::SavedDraft {
                msgid: headers.msgid,
                path,
            });
            if let Err(e) = screen.restore_attachments(&body.attachments) {
                app.status_error = Some(format!("resume attachments: {e}"));
                return true;
            }
            app.open_compose(screen);
        }
        Err(e) => {
            app.status_error = Some(format!("resume: {e}"));
        }
    }
    true
}

pub enum ReplyKind {
    Reply,
    ReplyAll,
    Forward,
}

pub fn open_reply(app: &mut App, cfg: &Config, kind: ReplyKind) {
    let label = match kind {
        ReplyKind::Reply => "reply",
        ReplyKind::ReplyAll => "reply-all",
        ReplyKind::Forward => "forward",
    };
    let Some(row) = app.inbox().selected_message_row().cloned() else {
        app.status_error = Some(format!("{label}: no message selected"));
        return;
    };
    let Some(account) = cfg.accounts.get(&row.account) else {
        app.status_error = Some(format!("{label}: unknown account {}", row.account));
        return;
    };
    let from = account.from.clone();
    let headers = match parse::read_headers(&row.path) {
        Ok(Some(h)) => h,
        Ok(None) => {
            app.status_error = Some(format!("{label}: failed to parse headers"));
            return;
        }
        Err(e) => {
            app.status_error = Some(format!("{label}: {e:#}"));
            return;
        }
    };
    let body = match parse::read_body(&row.path) {
        Ok(b) => b,
        Err(e) => {
            app.status_error = Some(format!("{label}: {e:#}"));
            return;
        }
    };
    // A reply (but not a forward) marks the original Replied (`R`) on send.
    let reply_origin = match kind {
        ReplyKind::Reply | ReplyKind::ReplyAll => Some(MsgRef::of(&row)),
        ReplyKind::Forward => None,
    };
    let draft = match kind {
        ReplyKind::Reply => Draft::reply_to(&headers, &body, &row.account, &from, false),
        ReplyKind::ReplyAll => Draft::reply_to(&headers, &body, &row.account, &from, true),
        ReplyKind::Forward => Draft::forward(&headers, &body, &row.account, &from),
    };
    match ComposeScreen::from_draft(draft, cfg.compose.wrap, cfg.compose.wrap_width) {
        Ok(mut screen) => {
            screen.reply_origin = reply_origin;
            if matches!(cfg.compose.mode, config::ComposeMode::External) {
                screen.editor_pending = true;
            }
            app.open_compose(screen);
        }
        Err(e) => {
            app.status_error = Some(format!("{label}: {e}"));
        }
    }
}

#[cfg(test)]
mod send_recovery_tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn setup(exit: u8) -> (TempDir, App, Config) {
        let tmp = TempDir::new().unwrap();
        let mut cfg: Config = toml::from_str(
            r#"
            [accounts.test]
            maildir = "/unused"
            from = "Sender <sender@example.test>"
            drafts = "Saved/Drafts"
            sent = "Sent"
            "#,
        )
        .unwrap();
        cfg.accounts.get_mut("test").unwrap().maildir = tmp.path().to_path_buf();
        cfg.compose.send_delay_secs = 0;
        cfg.smtp.command = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat > \"$1\"; exit \"$2\"".into(),
            "epost-test".into(),
            tmp.path().join("smtp.eml").to_str().unwrap().into(),
            exit.to_string(),
        ];
        let mut app = App::new(&cfg, tmp.path().join("index.sqlite"), None, None);
        let mut draft = Draft::new_blank("test", "Sender <sender@example.test>");
        draft.to = vec!["to@example.test".into()];
        draft.cc = vec!["cc@example.test".into()];
        draft.bcc = vec!["bcc@example.test".into()];
        draft.subject = "Keep this message".into();
        draft.body = "The latest edits must survive.".into();
        let attachment = tmp.path().join("attachment.txt");
        fs::write(&attachment, "attachment contents").unwrap();
        draft.attachments.push(attachment);
        app.open_compose(
            ComposeScreen::from_draft(draft, cfg.compose.wrap, cfg.compose.wrap_width).unwrap(),
        );
        (tmp, app, cfg)
    }

    fn finish(app: &mut App, cfg: &Config) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.pending_sends.is_empty() {
            app.poll_pending_sends(cfg);
            assert!(Instant::now() < deadline, "send worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn drafts(root: &Path) -> Vec<PathBuf> {
        ["cur", "new"]
            .into_iter()
            .flat_map(|sub| {
                fs::read_dir(root.join("Saved/Drafts").join(sub))
                    .into_iter()
                    .flatten()
                    .map(|e| e.unwrap().path())
            })
            .collect()
    }

    fn assert_saved(root: &Path) -> PathBuf {
        let saved = drafts(root);
        assert_eq!(saved.len(), 1, "exactly one recovery draft");
        let headers = parse::read_headers(&saved[0]).unwrap().unwrap();
        let body = parse::read_body(&saved[0]).unwrap();
        assert_eq!(headers.subject.as_deref(), Some("Keep this message"));
        assert_eq!(headers.bcc, ["bcc@example.test"]);
        assert!(
            body.plain
                .unwrap()
                .contains("The latest edits must survive.")
        );
        assert_eq!(body.attachments[0].bytes, b"attachment contents");
        saved[0].clone()
    }

    #[test]
    fn failed_send_restores_composer_and_saves_complete_draft() {
        let (tmp, mut app, cfg) = setup(9);
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        let composer = app.active_compose().expect("failed message must reopen");
        assert_eq!(composer.body.text(), "The latest edits must survive.");
        assert_eq!(composer.attachments.len(), 1);
        assert!(app.status_error.as_deref().unwrap().contains("send failed"));
        assert_saved(tmp.path());
    }

    #[test]
    fn cancelled_send_restores_composer_and_saves_complete_draft() {
        let (tmp, mut app, mut cfg) = setup(0);
        cfg.compose.send_delay_secs = 30;
        dispatch("send", &mut app, &cfg);
        dispatch("cancel-send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert!(
            app.active_compose().is_some(),
            "cancel must restore the composer"
        );
        assert!(
            !tmp.path().join("smtp.eml").exists(),
            "cancel must not invoke SMTP"
        );
        assert_saved(tmp.path());
    }

    #[test]
    fn send_without_drafts_binding_keeps_composer_and_does_not_send() {
        let (tmp, mut app, mut cfg) = setup(0);
        cfg.accounts.get_mut("test").unwrap().drafts = None;
        dispatch("send", &mut app, &cfg);
        assert!(
            app.pending_sends.is_empty(),
            "sending requires a recovery folder"
        );
        assert!(app.active_compose().is_some());
        assert!(app.status_error.as_deref().unwrap().contains("Drafts"));
        assert!(!tmp.path().join("smtp.eml").exists());
    }

    #[test]
    fn draft_write_failure_restores_composer_without_invoking_smtp() {
        let (tmp, mut app, cfg) = setup(0);
        fs::write(tmp.path().join("Saved"), "not a directory").unwrap();
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert!(app.active_compose().is_some());
        assert!(!tmp.path().join("smtp.eml").exists());
    }

    #[test]
    fn sent_copy_failure_keeps_draft_without_reopening_for_resend() {
        let (tmp, mut app, cfg) = setup(0);
        fs::write(tmp.path().join("Sent"), "not a directory").unwrap();
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert!(app.active_compose().is_none(), "message was already sent");
        assert!(
            app.status_error
                .as_deref()
                .unwrap()
                .contains("no Sent copy")
        );
        assert_saved(tmp.path());
    }

    #[test]
    fn successful_retry_cleans_recovery_drafts() {
        let (tmp, mut app, mut cfg) = setup(9);
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert_saved(tmp.path());
        *cfg.smtp.command.last_mut().unwrap() = "0".into();
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert!(app.active_compose().is_none());
        assert!(drafts(tmp.path()).is_empty());
        assert_eq!(
            fs::read_dir(tmp.path().join("Sent/cur")).unwrap().count(),
            1
        );
    }

    #[test]
    fn sent_only_conversation_appears_in_waiting_without_watcher() {
        let (_tmp, mut app, mut cfg) = setup(0);
        cfg.watch.enabled = false;
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_watch(&cfg);
            if app
                .inbox()
                .folder_stats
                .iter()
                .find(|group| group.scope.is_none())
                .and_then(|group| {
                    group
                        .folders
                        .iter()
                        .find(|folder| folder.folder == crate::store::views::WAITING)
                })
                .is_some_and(|stat| stat.total == 1)
            {
                break;
            }
            assert!(Instant::now() < deadline, "Sent did not reach Waiting");
            std::thread::sleep(Duration::from_millis(5));
        }
        dispatch("waiting", &mut app, &cfg);
        while app.inbox().threaded().is_empty() {
            app.poll_switch();
            assert!(Instant::now() < deadline, "Waiting did not load");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.inbox().threaded().len(), 1);
        assert_eq!(app.inbox().selected_message_row().unwrap().folder, "Sent");
    }

    #[test]
    fn recovery_draft_resumes_with_provider_folder_name_and_attachments() {
        let (tmp, mut app, cfg) = setup(9);
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        let path = assert_saved(tmp.path());
        let h = parse::read_headers(&path).unwrap().unwrap();
        fs::remove_file(tmp.path().join("attachment.txt")).unwrap();
        // A fresh app models recovery after restarting, with only the MIME file.
        let mut fresh = App::new(&cfg, tmp.path().join("fresh.sqlite"), None, None);
        fresh.inbox_mut().scan =
            crate::ui::app::ScanState::Ready(crate::store::thread::build_threads(vec![
                crate::store::index::MessageRow {
                    msgid: h.msgid,
                    account: "test".into(),
                    folder: "Drafts".into(),
                    path,
                    date: h.date,
                    from_addr: h.from,
                    subject: h.subject,
                    in_reply: h.in_reply,
                    refs: h.refs,
                    flags: "D".into(),
                },
            ]));
        assert!(resume_selected_draft_if_drafts(&mut fresh, &cfg));
        let draft = fresh.active_compose().unwrap().collect_draft().unwrap();
        assert_eq!(draft.bcc, ["bcc@example.test"]);
        let mime = mail_compose::serialize(&draft).unwrap();
        let body = parse::parse_body(&mime);
        assert_eq!(body.attachments[0].filename, "attachment.txt");
        assert_eq!(body.attachments[0].bytes, b"attachment contents");
    }

    #[test]
    fn failed_send_does_not_interrupt_another_composer() {
        let (_tmp, mut app, cfg) = setup(9);
        dispatch("send", &mut app, &cfg);
        let mut other = Draft::new_blank("test", "sender@example.test");
        other.body = "Keep typing here".into();
        app.open_compose(
            ComposeScreen::from_draft(other, cfg.compose.wrap, cfg.compose.wrap_width).unwrap(),
        );
        finish(&mut app, &cfg);
        assert_eq!(
            app.active_compose().unwrap().body.text(),
            "Keep typing here"
        );
        assert_eq!(app.screens.len(), 3, "failed composer is another tab");
    }

    #[test]
    fn recovery_draft_is_indexed_without_a_watcher() {
        let (tmp, mut app, mut cfg) = setup(9);
        cfg.watch.enabled = false;
        dispatch("send", &mut app, &cfg);
        finish(&mut app, &cfg);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_watch(&cfg);
            let index = crate::store::index::Index::open(&tmp.path().join("index.sqlite")).unwrap();
            if index.list_folder(Some("test"), "Drafts").unwrap().len() == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "saved draft never reached the index"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn quit_waits_for_send_or_cancellation_to_finish() {
        let (tmp, mut app, mut cfg) = setup(0);
        cfg.compose.send_delay_secs = 30;
        dispatch("send", &mut app, &cfg);
        dispatch("q", &mut app, &cfg);
        assert!(!app.quit);
        dispatch("cancel-send", &mut app, &cfg);
        finish(&mut app, &cfg);
        assert_saved(tmp.path());
        dispatch("q", &mut app, &cfg);
        assert!(app.quit);
    }

    #[test]
    fn disconnected_send_worker_restores_composer() {
        let (_tmp, mut app, mut cfg) = setup(0);
        cfg.compose.send_delay_secs = 30;
        dispatch("send", &mut app, &cfg);
        dispatch("cancel-send", &mut app, &cfg);
        // Wait for the real worker before replacing its receiver with a dead
        // channel, so this test never leaves background work touching its files.
        app.pending_sends[0]
            .rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        app.pending_sends[0].rx = rx;
        app.poll_pending_sends(&cfg);
        assert!(app.active_compose().is_some());
        assert!(app.status_error.as_deref().unwrap().contains("worker died"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ui::app::App;
    use std::path::PathBuf;

    fn test_app() -> (App, Config) {
        let cfg = Config::default();
        // Fresh App with no scan worker; selected_msgid will be None.
        let app = App::new(&cfg, PathBuf::from("/tmp/epost-test.sqlite"), None, None);
        (app, cfg)
    }

    #[test]
    fn dispatch_quit_sets_quit_flag() {
        let (mut app, cfg) = test_app();
        dispatch("q", &mut app, &cfg);
        assert!(app.quit);
    }

    #[test]
    fn dispatch_open_with_no_body_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("open", &mut app, &cfg);
        assert!(app.status_error.is_some());
    }

    #[test]
    fn raw_commands_preserve_original_message_bytes() {
        use crate::store::index::MessageRow;
        use crate::ui::app::ScanState;
        use std::fs;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mail");
        let bytes =
            b"Message-ID: <raw@example.test>\r\nSubject: =?utf-8?Q?Hi?=\r\n\r\n<raw>\xff\r\n";
        fs::write(&source, bytes).unwrap();
        let mut cfg = Config::default();
        let copied = dir.path().join("clipboard");
        let viewed = dir.path().join("viewed.txt");
        cfg.reader.browser = vec![
            "/bin/sh".into(),
            "-c".into(),
            "test \"${2##*.}\" = txt && cp \"$2\" \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; rm -f \"$2\""
                .into(),
            "view".into(),
            viewed.to_str().unwrap().into(),
        ];
        cfg.reader.clipboard = Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat > \"$1\"".into(),
            "copy".into(),
            copied.to_str().unwrap().into(),
        ]);
        let mut app = App::new(&cfg, dir.path().join("index.sqlite"), None, None);
        app.inbox_mut().scan =
            ScanState::Ready(crate::store::thread::build_threads(vec![MessageRow {
                msgid: "raw@example.test".into(),
                account: "test".into(),
                folder: "INBOX".into(),
                path: source.clone(),
                date: 0,
                from_addr: None,
                subject: None,
                in_reply: None,
                refs: vec![],
                flags: "".into(),
            }]));
        let finish = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while app.raw_rx.is_some() || app.clipboard_rx.is_some() {
                assert!(Instant::now() < deadline, "raw command did not finish");
                poll_raw(app, &cfg);
                app.poll_clipboard();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let output = dir.path().join("original message.eml");
        let command = format!("save-raw {}", output.display());
        dispatch(&command, &mut app, &cfg);
        finish(&mut app);
        assert_eq!(fs::read(&output).unwrap(), bytes);
        fs::write(&output, b"existing").unwrap();
        dispatch(&command, &mut app, &cfg);
        finish(&mut app);
        assert_eq!(fs::read(&output).unwrap(), b"existing");
        assert!(app.status_error.as_deref().unwrap().contains("saving"));

        dispatch("yank-raw", &mut app, &cfg);
        finish(&mut app);
        assert_eq!(fs::read(copied).unwrap(), bytes);

        dispatch("raw", &mut app, &cfg);
        finish(&mut app);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !viewed.exists() {
            assert!(Instant::now() < deadline, "source viewer did not open");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fs::read(viewed).unwrap(), bytes);
        assert_eq!(fs::read(source).unwrap(), bytes);
    }

    #[test]
    fn dispatch_unknown_command_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("nonsense", &mut app, &cfg);
        assert!(app.status_error.unwrap().contains("unknown"));
    }

    #[test]
    fn dispatch_empty_is_noop() {
        let (mut app, cfg) = test_app();
        dispatch("", &mut app, &cfg);
        assert!(app.status_error.is_none());
        assert!(!app.quit);
    }

    #[test]
    fn dispatch_cancel_send_without_pending_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("cancel-send", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("nothing pending"), "got {err:?}");
    }

    #[test]
    fn send_pending_status_mentions_delay_and_cancel_command() {
        let s = send_pending_status("Lunch?", 10);
        assert!(s.contains("10s"), "missing delay: {s:?}");
        assert!(s.contains(":cancel-send"), "missing hint: {s:?}");
    }

    #[test]
    fn send_pending_status_with_zero_delay_omits_cancel_hint() {
        let s = send_pending_status("Lunch?", 0);
        assert!(!s.contains(":cancel-send"), "should omit hint: {s:?}");
        assert!(s.starts_with("sending: "), "got {s:?}");
    }

    #[test]
    fn dispatch_sync_without_command_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("sync", &mut app, &cfg);
        assert!(app.sync_rx.is_none());
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("not configured"), "got {err:?}");
    }

    #[test]
    fn dispatch_sync_with_empty_command_reports_error() {
        let (mut app, mut cfg) = test_app();
        cfg.sync.command = Some(Vec::new());
        dispatch("sync", &mut app, &cfg);
        assert!(app.sync_rx.is_none());
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("not configured"), "got {err:?}");
    }

    #[test]
    fn dispatch_sync_spawns_worker_and_completes() {
        let (mut app, mut cfg) = test_app();
        cfg.sync.command = Some(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]);
        dispatch("sync", &mut app, &cfg);
        assert!(app.sync_rx.is_some(), "worker should be in flight");
        let pending = app.status_error.as_deref().expect("status");
        assert!(pending.contains("syncing"), "got {pending:?}");

        // Spin the poll loop briefly so the worker has time to finish.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.sync_rx.is_some() {
            app.poll_sync();
            if std::time::Instant::now() >= deadline {
                panic!("sync worker did not complete");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(app.status_error.as_deref(), Some("synced"));
    }

    #[test]
    fn dispatch_sync_already_running_reports_error() {
        let (mut app, mut cfg) = test_app();
        // `sleep 5` keeps the first worker alive long enough that the
        // second `:sync` lands on a busy slot.
        cfg.sync.command = Some(vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()]);
        dispatch("sync", &mut app, &cfg);
        assert!(app.sync_rx.is_some());
        dispatch("sync", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("already running"), "got {err:?}");
    }

    #[test]
    fn dispatch_sync_nonzero_exit_reports_failure() {
        let (mut app, mut cfg) = test_app();
        cfg.sync.command = Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'mbsync: broken pipe' 1>&2; exit 3".into(),
        ]);
        dispatch("sync", &mut app, &cfg);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.sync_rx.is_some() {
            app.poll_sync();
            if std::time::Instant::now() >= deadline {
                panic!("sync worker did not complete");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let err = app.status_error.as_deref().expect("status");
        assert!(err.starts_with("sync failed:"), "got {err:?}");
        assert!(err.contains("exit 3"), "got {err:?}");
    }

    #[test]
    fn resolve_save_path_defaults_to_cwd() {
        let p = resolve_save_path(None, "report.pdf").unwrap();
        assert!(p.ends_with("report.pdf"), "{p:?}");
        assert!(p.is_absolute(), "{p:?}");
    }

    #[test]
    fn resolve_save_path_appends_filename_to_directory() {
        let tmp = std::env::temp_dir().join("epost-test-save-dir");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let p = resolve_save_path(Some(tmp.to_str().unwrap()), "report.pdf").unwrap();
        assert_eq!(p, tmp.join("report.pdf"));
    }

    #[test]
    fn resolve_save_path_uses_explicit_path_verbatim() {
        let tmp = std::env::temp_dir().join("epost-test-explicit.pdf");
        let _ = std::fs::remove_file(&tmp);
        let p = resolve_save_path(Some(tmp.to_str().unwrap()), "report.pdf").unwrap();
        assert_eq!(p, tmp);
    }

    #[test]
    fn dispatch_save_with_no_body_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("save 1", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("no parsed body"), "got {err:?}");
    }

    #[test]
    fn dispatch_save_missing_index_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("save", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("missing index"), "got {err:?}");
    }

    #[test]
    fn dispatch_open_attachment_missing_index_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("open-attachment", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("missing index"), "got {err:?}");
    }

    #[test]
    fn dispatch_drag_missing_index_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("drag", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("missing index"), "got {err:?}");
    }

    #[test]
    fn dispatch_drag_with_no_body_reports_error() {
        let (mut app, cfg) = test_app();
        dispatch("drag 1", &mut app, &cfg);
        let err = app.status_error.as_deref().expect("status");
        assert!(err.contains("no parsed body"), "got {err:?}");
    }
}
