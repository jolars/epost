use std::io::{self, BufWriter, Stdout, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{LeaveAlternateScreen, disable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

mod config;
mod instance;
mod mail;
mod store;
mod ui;

use crate::config::Config;
use crate::mail::mailto::Mailto;
use crate::ui::app::App;
use crate::ui::embed::EditorSession;
use crate::ui::events::{self, AppEvent};
use crate::ui::tty;

/// Initialise file-based logging when `$EPOST_LOG` names a path. The
/// TUI owns stdout/stderr, so logs must go to a file — never the
/// terminal. Filtering follows `$RUST_LOG` (default `epost=debug`), so
/// `EPOST_LOG=/tmp/epost.log task run` captures the watcher trace and
/// `RUST_LOG=epost=trace EPOST_LOG=… ` widens it. No-op when `$EPOST_LOG`
/// is unset, so normal runs pay nothing.
fn init_logging() {
    use std::fs::OpenOptions;
    let Some(path) = std::env::var_os("EPOST_LOG") else {
        return;
    };
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let env = env_logger::Env::default().default_filter_or("epost=debug");
    let _ = env_logger::Builder::from_env(env)
        .target(env_logger::Target::Pipe(Box::new(file)))
        .try_init();
    log::info!("epost starting — logging enabled");
}

/// Soft tick used as a heartbeat when the scan worker is still
/// running — once a worker exists we'll have completion-driven wakes
/// too, but the initial scan from Step 2 doesn't push to the event
/// channel yet, so we keep a slow timer to pick it up.
const IDLE_TICK: Duration = Duration::from_millis(250);

#[derive(Parser)]
#[command(name = "epost", about = "Linux maildir email reader/composer")]
struct Args {
    /// Path to the TOML config file (default: $XDG_CONFIG_HOME/epost/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Path to the SQLite index cache file (default:
    /// $XDG_CACHE_HOME/epost/index.sqlite). The index is rebuildable from the
    /// configured maildirs, so deleting this file is safe.
    #[arg(long)]
    cache: Option<PathBuf>,

    /// Open a compose tab with recipients and fields from a mailto: URI.
    #[arg(value_name = "MAILTO", value_parser = validate_mailto)]
    mailto: Option<String>,

    /// Forward MAILTO to a running instance without opening a terminal.
    /// Exit with status 3 if no instance is available.
    #[arg(long, requires = "mailto")]
    reuse: bool,
}

fn validate_mailto(uri: &str) -> Result<String> {
    uri.parse::<Mailto>()?;
    Ok(uri.to_owned())
}

fn main() -> ExitCode {
    let args = Args::parse();
    init_logging();
    let path = args.config.unwrap_or_else(config::default_path);
    let socket_path = match instance::socket_path(&path) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("epost: failed to resolve instance socket: {e:#}");
            return ExitCode::from(2);
        }
    };
    if let Some(uri) = args.mailto.as_deref() {
        match instance::forward(&socket_path, uri) {
            Ok(true) => return ExitCode::SUCCESS,
            Ok(false) if args.reuse => return ExitCode::from(3),
            Ok(false) => {}
            Err(e) => {
                eprintln!("epost: failed to forward mailto: {e:#}");
                return ExitCode::from(2);
            }
        }
    }

    let cfg = match config::load(&path) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("epost: failed to load config: {e:#}");
            return ExitCode::from(2);
        }
    };

    let cache_path = args.cache.unwrap_or_else(config::default_cache_path);

    install_panic_hook();

    let mouse = cfg.reader.mouse;
    let mut terminal = match tty::enter(mouse) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("epost: failed to enter raw mode: {e:#}");
            return ExitCode::from(2);
        }
    };

    // Picker probes stdio for kitty/iTerm2/sixel capabilities; per the
    // crate docs this must happen after EnterAlternateScreen but before
    // the event loop starts reading keypresses.
    let (picker, picker_warning) = ui::images::build_picker(&cfg.images);

    let result = run(
        &mut terminal,
        &cfg,
        cache_path,
        picker,
        picker_warning,
        args.mailto
            .map(|uri| uri.parse().expect("validated by clap")),
        socket_path,
    );
    let restore = tty::leave(mouse);

    if let Err(e) = result {
        eprintln!("epost: {e:#}");
        return ExitCode::from(1);
    }
    if let Err(e) = restore {
        eprintln!("epost: failed to restore terminal: {e:#}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<BufWriter<Stdout>>>,
    cfg: &Config,
    cache_path: PathBuf,
    picker: Option<ratatui_image::picker::Picker>,
    picker_warning: Option<String>,
    mailto: Option<Mailto>,
    socket_path: PathBuf,
) -> Result<()> {
    // Single fan-in channel: crossterm input goes through one reader
    // thread, and subsystems (editor pty, scan/send workers, the
    // maildir notify watcher) post `Wake` events when they have work
    // to surface. The main loop blocks on `recv` instead of polling,
    // so reaction time is the cost of one channel hand-off — not a
    // poll interval.
    let (event_tx, event_rx) = events::channel().context("starting input reader")?;

    let mut app = App::new(cfg, cache_path, picker, Some(event_tx.clone()));
    if let Some(w) = picker_warning {
        app.status_error = Some(w);
    }
    if let Some(mailto) = mailto {
        ui::cmdline::open_mailto_compose(&mut app, cfg, mailto);
    }
    let _instance = match instance::Instance::start(&socket_path, event_tx.clone()) {
        Ok(instance) => instance,
        Err(e) => {
            app.status_error = Some(format!("mailto forwarding unavailable: {e:#}"));
            None
        }
    };

    // Draw once before blocking so the initial UI appears even before
    // any event arrives.
    tick(terminal, &mut app, cfg, &event_tx)?;

    while !app.quit {
        // Block until something wakes us — input, editor exit, pty
        // bytes, or the idle heartbeat (so initial scan results get
        // picked up even though `scan::start_inbox_worker` and
        // `start_catchup_worker` don't push to the event channel yet).
        // While a yank-highlight is active, tighten the deadline so the
        // expiry sweep in `tick` fires within the configured window
        // (default 150 ms) instead of waiting for the 250 ms idle tick.
        let timeout = next_deadline(&app, cfg).unwrap_or(IDLE_TICK);
        match event_rx.recv_timeout(timeout) {
            Ok(ev) => process_event(&mut app, cfg, ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Drain any events that piled up while we were sleeping so we
        // don't spend a draw per byte during fast editor output.
        while let Ok(ev) = event_rx.try_recv() {
            process_event(&mut app, cfg, ev);
        }

        tick(terminal, &mut app, cfg, &event_tx)?;
    }
    Ok(())
}

/// Clear the inbox's yank-highlight once its deadline has passed. Called
/// from `tick` before the draw so a frame after the deadline paints
/// without the REVERSED overlay.
fn expire_yank_highlight(app: &mut App) {
    let inbox = app.inbox_mut();
    if inbox
        .yank_highlight
        .as_ref()
        .is_some_and(|h| h.expires_at <= Instant::now())
    {
        inbox.yank_highlight = None;
    }
}

/// Time until the active yank-highlight expires, or `None` when no
/// highlight is active. Clamped to `IDLE_TICK` so a long-lived highlight
/// can't push the recv deadline past the heartbeat that picks up scan
/// results.
fn yank_highlight_deadline(app: &App) -> Option<Duration> {
    let hl = app.inbox().yank_highlight.as_ref()?;
    let remaining = hl
        .expires_at
        .saturating_duration_since(Instant::now())
        .min(IDLE_TICK);
    // Floor at 1 ms — `recv_timeout(Duration::ZERO)` returns
    // Disconnected on closed channels but Timeout instantly on open
    // ones; preserve the heartbeat semantics by always sleeping a beat.
    Some(remaining.max(Duration::from_millis(1)))
}

/// Time until the active compose tab's body yank-highlight expires, or
/// `None` when none is armed. Reuses `[reader].yank_highlight_ms` as the
/// shared flash duration; clamped to `IDLE_TICK` like the reader's.
fn compose_yank_highlight_deadline(app: &App, cfg: &Config) -> Option<Duration> {
    let remaining = app
        .active_compose()?
        .body
        .yank_highlight_deadline(cfg.reader.yank_highlight_ms)?;
    Some(remaining.min(IDLE_TICK).max(Duration::from_millis(1)))
}

/// Earliest deadline the main loop has to honour: the shortest of the
/// reader yank-highlight expiry, the compose body yank-highlight expiry,
/// and the address-completion debounce. `None` when none is armed — caller
/// falls back to `IDLE_TICK`. Each source is independently clamped to a
/// 1ms floor so a just-expired deadline still wakes the loop instead of
/// spinning.
fn next_deadline(app: &App, cfg: &Config) -> Option<Duration> {
    let yh = yank_highlight_deadline(app);
    let cyh = compose_yank_highlight_deadline(app, cfg);
    let ab = app
        .address_debounce_remaining()
        .map(|d| d.min(IDLE_TICK).max(Duration::from_millis(1)));
    [yh, cyh, ab].into_iter().flatten().min()
}

fn process_event(app: &mut App, cfg: &Config, ev: AppEvent) {
    match ev {
        AppEvent::Input(Event::Key(k)) if k.kind == KeyEventKind::Press => {
            ui::paste::cancel_read(app);
            let context = (app.active, app.mode);
            ui::keys::handle(app, cfg, k);
            if context != (app.active, app.mode) {
                ui::paste::clear_prefixes(app);
            }
        }
        AppEvent::Input(Event::Mouse(m)) => {
            ui::paste::cancel_read(app);
            ui::paste::clear_prefixes(app);
            ui::mouse::handle(app, cfg, m);
        }
        AppEvent::Input(Event::Paste(text)) => {
            ui::paste::cancel_read(app);
            ui::paste::clear_prefixes(app);
            ui::paste::insert(app, cfg, &text, ui::paste::Placement::Cursor);
        }
        AppEvent::Input(_) => {}
        AppEvent::Mailto(mailto) => {
            app.exit_visual();
            app.inbox_mut().list_visual = None;
            app.inbox_mut().mouse_drag_anchor = None;
            app.pending_g = false;
            app.pending_y = None;
            app.pending_count = None;
            app.pending_z = false;
            app.cmdline.clear();
            app.link_pick_buf.clear();
            app.attachment_pick_buf.clear();
            ui::cmdline::open_mailto_compose(app, cfg, mailto);
        }
        AppEvent::Wake => {}
    }
}

fn tick(
    terminal: &mut Terminal<CrosstermBackend<BufWriter<Stdout>>>,
    app: &mut App,
    cfg: &Config,
    event_tx: &Sender<AppEvent>,
) -> Result<()> {
    app.poll_scan(cfg);
    app.poll_watch(cfg);
    app.poll_switch();
    app.poll_pending_sends(cfg);
    app.poll_sync();
    app.poll_clipboard();
    ui::cmdline::poll_raw(app, cfg);
    ui::paste::poll(app, cfg);
    app.poll_search_picker();
    app.poll_address_book(cfg);
    ui::file_complete::poll(app);
    expire_yank_highlight(app);
    if let Some(c) = app.active_compose_mut() {
        c.body.expire_yank_highlight(cfg.reader.yank_highlight_ms);
    }
    app.ensure_body_for_selection();

    finalize_finished_editors(app);
    let term_size = terminal
        .size()
        .unwrap_or(ratatui::layout::Size::new(80, 24));
    spawn_pending_editors(app, &cfg.compose, term_size, event_tx);

    // Drain any DECSCUSR changes the embedded editor asked for, plus
    // a one-shot reset queued by `finalize_finished_editors`. We emit
    // these inside the BSU/ESU braces below so the cursor-shape switch
    // lands in the same atomic frame as the cell repaint — without that,
    // some terminals flash the old shape between the cell draw and the
    // shape change.
    let cursor_style_bytes = collect_cursor_style_escapes(app);

    // DEC Synchronized Output (mode 2026): tell the host terminal to
    // buffer everything between BSU and ESU and apply it as one atomic
    // frame instead of painting cell-by-cell. Terminals that don't
    // support it silently ignore the DEC private modes, so this is safe
    // to emit unconditionally. Major win on dense redraws (closing the
    // embedded editor, scrolling a truecolor-highlighted buffer, etc.)
    // because the host terminal does one composite update per frame
    // instead of many partial paints. Modelled after vaxis's writer.go.
    {
        let backend = terminal.backend_mut();
        let _ = backend.write_all(b"\x1b[?2026h");
        if !cursor_style_bytes.is_empty() {
            let _ = backend.write_all(&cursor_style_bytes);
        }
    }
    // Drop the CompletedFrame here so terminal isn't still borrowed when
    // we reach for backend_mut() again to emit the ESU.
    let draw_res = terminal.draw(|f| ui::app::draw(f, app)).map(|_| ());
    {
        let backend = terminal.backend_mut();
        let _ = backend.write_all(b"\x1b[?2026l");
        let _ = backend.flush();
    }
    draw_res.context("drawing frame")?;
    Ok(())
}

/// Collect any cursor-shape changes the embedded editor(s) want to push
/// to the host terminal this frame. Drains the per-session dirty flag so
/// we don't re-emit the same shape every redraw, and folds in the
/// one-shot reset queued by `finalize_finished_editors` when an editor
/// exits. The bytes are written into the BSU/ESU envelope by the caller
/// so the shape switch is part of the same atomic frame as the repaint.
fn collect_cursor_style_escapes(app: &mut App) -> Vec<u8> {
    let mut bytes = Vec::new();
    for screen in app.screens.iter_mut() {
        if let ui::app::Screen::Compose(c) = screen
            && let Some(ed) = c.editor.as_ref()
            && let Some(shape) = ed.take_cursor_style_change()
        {
            // `\x1b[N q` — DECSCUSR with the param the editor sent. 0
            // restores the terminal default; 1..=6 are the standard
            // blink/steady block/underline/bar combinations.
            bytes.extend_from_slice(format!("\x1b[{shape} q").as_bytes());
        }
    }
    // The native compose body editor no longer drives the real terminal
    // cursor: under soft-wrap tui-textarea owns cursor placement and paints
    // the cursor *cell* itself (styled by mode in `sync_cursor_style`), so
    // we don't emit DECSCUSR for it and the hardware cursor stays hidden.
    // Only the embedded `$EDITOR` path above touches cursor shape; its exit
    // queues the reset below.
    if app.cursor_style_reset_pending {
        app.cursor_style_reset_pending = false;
        bytes.extend_from_slice(b"\x1b[0 q");
    }
    bytes
}

fn finalize_finished_editors(app: &mut App) {
    let mut to_finalize: Vec<usize> = Vec::new();
    for (i, screen) in app.screens.iter_mut().enumerate() {
        if let ui::app::Screen::Compose(c) = screen
            && let Some(ed) = c.editor.as_mut()
            && ed.is_done()
        {
            to_finalize.push(i);
        }
    }
    if to_finalize.is_empty() {
        return;
    }
    for i in to_finalize {
        if let Some(ui::app::Screen::Compose(c)) = app.screens.get_mut(i) {
            c.editor = None;
            // Pull the user's edits from the tempfile back into the
            // native body editor, then drop the tempfile. The native
            // editor is the canonical store from here on; the tempfile
            // only existed for the `$EDITOR` round-trip.
            c.reload_body_from_tempfile();
        }
    }
    // The editor most likely left the host cursor style in whatever
    // nvim's `guicursor` was using (bar for insert, etc.). Reset to the
    // terminal's user default so the rest of the app — and any process
    // launched after epost exits without going through LeaveAlternateScreen
    // first — doesn't inherit a beam.
    app.cursor_style_reset_pending = true;
}

fn spawn_pending_editors(
    app: &mut App,
    cfg: &config::Compose,
    term_size: ratatui::layout::Size,
    event_tx: &Sender<AppEvent>,
) {
    let argv = config::resolve_editor(cfg);
    let mut to_error: Option<String> = None;
    for screen in app.screens.iter_mut() {
        let ui::app::Screen::Compose(c) = screen else {
            continue;
        };
        if !c.editor_pending || c.editor.is_some() {
            continue;
        }
        c.editor_pending = false;
        let (rows, cols) = c
            .last_body_inner
            .unwrap_or_else(|| compose_body_inner_size(term_size));
        // Flush the native editor to a tempfile and hand the path to
        // `$EDITOR`. The tempfile lives on the screen for the duration
        // of the session; on exit, `finalize_finished_editors` reads it
        // back into the native editor and drops it.
        let path = match c.materialize_body_tempfile() {
            Ok(p) => p,
            Err(e) => {
                to_error = Some(format!("editor: {e:#}"));
                continue;
            }
        };
        match EditorSession::start(&path, &argv, rows, cols, event_tx.clone()) {
            Ok(session) => {
                c.editor = Some(session);
            }
            Err(e) => {
                // Drop the tempfile so a retry rebuilds it from the
                // current editor contents.
                c.body_tempfile = None;
                to_error = Some(format!("editor: {e:#}"));
            }
        }
    }
    if let Some(msg) = to_error {
        app.status_error = Some(msg);
    }
}

/// Compute the size `ui::compose::draw` will give the body's inner
/// rect for a given terminal size. Mirrors the layout constants:
/// outer = 1 (tabs) + body + 1 (cmdline); compose = 7 (header block)
/// + body + 1 (hint); body block subtracts 2 for its border.
fn compose_body_inner_size(term_size: ratatui::layout::Size) -> (u16, u16) {
    let rows = term_size.height.saturating_sub(1 + 1 + 7 + 1 + 2).max(1);
    let cols = term_size.width.saturating_sub(2).max(1);
    (rows, cols)
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Emit DisableMouseCapture unconditionally: terminals that
        // never saw EnableMouseCapture ignore the corresponding DEC
        // private-mode resets, so this is safe regardless of the
        // session's config.
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
        original(info);
    }));
}

#[cfg(test)]
mod mailto_tests {
    use super::*;

    #[test]
    fn cli_reuse_requires_mailto() {
        assert!(Args::try_parse_from(["epost", "--reuse", "mailto:dev@example.com"]).is_ok());
        assert!(Args::try_parse_from(["epost", "--reuse"]).is_err());
    }

    #[test]
    fn cli_accepts_mailto_with_config_and_cache() {
        assert!(
            Args::try_parse_from([
                "epost",
                "--config",
                "test.toml",
                "--cache",
                "test.sqlite",
                "mailto:dev+list@example.com?subject=Hello%20there&body=Hi%0D%0Aagain",
            ])
            .is_ok()
        );
    }

    #[test]
    fn cli_rejects_non_mailto_and_malformed_targets() {
        for target in [
            "https://example.com",
            "dev@example.com",
            "mailto:dev@example.com?subject=%ZZ",
        ] {
            assert!(Args::try_parse_from(["epost", target]).is_err(), "{target}");
        }
    }

    #[test]
    fn external_mailto_opens_a_new_tab_and_preserves_an_existing_draft() {
        let dir = tempfile::tempdir().unwrap();
        let cfg: Config = toml::from_str(
            r#"
            [accounts.personal]
            maildir = "/nonexistent"
            from = "Me <me@example.com>"
            sent = "Sent"
        "#,
        )
        .unwrap();
        let mut app = App::new(&cfg, dir.path().join("index.sqlite"), None, None);
        app.inbox_mut().current_account = Some("personal".into());
        ui::cmdline::open_mailto_compose(
            &mut app,
            &cfg,
            "mailto:original@example.com?body=Keep%20this"
                .parse()
                .unwrap(),
        );
        app.mode = ui::app::Mode::Command;
        app.cmdline = ui::text_input::TextInput::from_string("send");
        app.pending_g = true;
        process_event(
            &mut app,
            &cfg,
            AppEvent::Mailto(
                "mailto:new@example.com?subject=Hello&body=New%20draft"
                    .parse()
                    .unwrap(),
            ),
        );
        assert_eq!(app.screens.len(), 3);
        let ui::app::Screen::Compose(original) = &app.screens[1] else {
            panic!("expected original draft")
        };
        assert_eq!(original.to.as_str(), "original@example.com");
        assert_eq!(original.body.text(), "Keep this");
        let new = app.active_compose().unwrap();
        assert_eq!(new.to.as_str(), "new@example.com");
        assert_eq!(new.subject.as_str(), "Hello");
        assert_eq!(new.body.text(), "New draft");
        assert_eq!(new.account, "personal");
        assert_eq!(app.mode, ui::app::Mode::Normal);
        assert!(app.cmdline.is_empty());
        assert!(!app.pending_g);
        assert!(app.pending_sends.is_empty());
    }
}

#[cfg(test)]
mod paste_tests {
    use super::*;
    use crate::mail::compose::Draft;
    use crate::ui::app::{Mode, Screen};
    use crate::ui::compose::{ComposeField, ComposeScreen};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn compose_app() -> (App, Config, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let mut app = App::new(&cfg, dir.path().join("index.sqlite"), None, None);
        let screen = ComposeScreen::from_draft(
            Draft::new_blank("test", "me@example.com"),
            cfg.compose.wrap,
            cfg.compose.wrap_width,
        )
        .unwrap();
        app.open_compose(screen);
        (app, cfg, dir)
    }

    fn paste(app: &mut App, cfg: &Config, text: &str) {
        process_event(app, cfg, AppEvent::Input(Event::Paste(text.into())));
    }

    fn key(app: &mut App, cfg: &Config, code: KeyCode) {
        process_event(
            app,
            cfg,
            AppEvent::Input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE))),
        );
    }

    #[test]
    fn paste_event_inserts_body_text_without_executing_keys() {
        let (mut app, cfg, _dir) = compose_app();
        app.active_compose_mut()
            .unwrap()
            .set_focus(ComposeField::Body);
        paste(&mut app, &cfg, "héllo\r\n\t:send\rq\n\n");
        assert_eq!(
            app.active_compose().unwrap().body.text(),
            "héllo\n\t:send\nq\n\n"
        );
        assert!(!app.quit);
        assert!(app.pending_sends.is_empty());
        key(&mut app, &cfg, KeyCode::Char('u'));
        assert_eq!(app.active_compose().unwrap().body.text(), "");
    }

    #[test]
    fn paste_event_inserts_single_line_fields_at_unicode_cursor() {
        let (mut app, cfg, _dir) = compose_app();
        let c = app.active_compose_mut().unwrap();
        c.to = crate::ui::text_input::TextInput::from_string("éø");
        c.to.set_cursor_char(1);
        paste(&mut app, &cfg, "a\r\nb\tc\u{1b}\u{0}");
        assert_eq!(app.active_compose().unwrap().to.as_str(), "éa b cø");
    }

    #[test]
    fn paste_event_does_not_submit_command_or_attachment() {
        let (mut app, cfg, _dir) = compose_app();
        app.mode = Mode::Command;
        paste(&mut app, &cfg, "close\nsend");
        assert_eq!(app.cmdline.as_str(), "close send");
        assert_eq!(app.mode, Mode::Command);
        assert_eq!(app.screens.len(), 2);
        app.mode = Mode::Normal;
        let c = app.active_compose_mut().unwrap();
        c.set_focus(ComposeField::Attach);
        c.attach.adding = Some(crate::ui::text_input::TextInput::new());
        paste(&mut app, &cfg, "/tmp/a\n");
        let c = app.active_compose().unwrap();
        assert_eq!(c.attach.adding.as_ref().unwrap().as_str(), "/tmp/a ");
        assert!(c.attachments.is_empty());
    }

    #[test]
    fn paste_event_is_ignored_in_read_only_contexts() {
        let (mut app, cfg, _dir) = compose_app();
        app.active = 0;
        paste(&mut app, &cfg, "q:send\n");
        assert!(matches!(app.screens[0], Screen::Inbox(_)));
        assert!(!app.quit);
        assert!(app.cmdline.is_empty());
    }

    fn ctrl(app: &mut App, cfg: &Config, c: char) {
        process_event(
            app,
            cfg,
            AppEvent::Input(Event::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::CONTROL,
            ))),
        );
    }

    #[test]
    fn clipboard_shortcuts_reach_provider_in_every_text_input() {
        let (mut app, cfg, _dir) = compose_app();
        for field in [
            ComposeField::From,
            ComposeField::To,
            ComposeField::Cc,
            ComposeField::Bcc,
            ComposeField::Subject,
            ComposeField::Body,
        ] {
            app.active_compose_mut().unwrap().set_focus(field);
            for c in ['"', '+', 'P'] {
                key(&mut app, &cfg, KeyCode::Char(c));
            }
            assert!(
                app.status_error.take().unwrap().contains("paste_command"),
                "{field:?}"
            );
            key(&mut app, &cfg, KeyCode::Char('i'));
            ctrl(&mut app, &cfg, 'r');
            key(&mut app, &cfg, KeyCode::Char('+'));
            assert!(
                app.status_error.take().unwrap().contains("paste_command"),
                "{field:?}"
            );
            key(&mut app, &cfg, KeyCode::Esc);
        }
        app.mode = Mode::Command;
        ctrl(&mut app, &cfg, 'r');
        key(&mut app, &cfg, KeyCode::Char('+'));
        assert!(app.status_error.take().unwrap().contains("paste_command"));
        assert!(app.cmdline.is_empty());
        app.mode = Mode::Normal;
        let c = app.active_compose_mut().unwrap();
        c.set_focus(ComposeField::Attach);
        c.attach.adding = Some(crate::ui::text_input::TextInput::new());
        ctrl(&mut app, &cfg, 'r');
        key(&mut app, &cfg, KeyCode::Char('+'));
        assert!(app.status_error.take().unwrap().contains("paste_command"));
    }

    #[test]
    fn clipboard_prefix_cancellation_does_not_close_draft_or_leak_across_fields() {
        let (mut app, cfg, _dir) = compose_app();
        key(&mut app, &cfg, KeyCode::Char('"'));
        key(&mut app, &cfg, KeyCode::Char('q'));
        assert_eq!(app.screens.len(), 2);
        key(&mut app, &cfg, KeyCode::Char('"'));
        key(&mut app, &cfg, KeyCode::Tab);
        key(&mut app, &cfg, KeyCode::Char('+'));
        key(&mut app, &cfg, KeyCode::Char('p'));
        assert!(app.status_error.is_none());
        assert!(app.active_compose().unwrap().cc.is_empty());
    }

    #[test]
    fn clipboard_prefix_enter_does_not_open_from_picker() {
        let (mut app, cfg, _dir) = compose_app();
        app.active_compose_mut()
            .unwrap()
            .set_focus(ComposeField::From);
        key(&mut app, &cfg, KeyCode::Char('"'));
        key(&mut app, &cfg, KeyCode::Enter);
        assert!(app.active_compose().unwrap().from_picker.is_none());
        assert_eq!(
            app.active_compose().unwrap().from.paste_prefix,
            crate::ui::paste::Prefix::None
        );
    }

    #[test]
    fn paste_updates_completion_without_accepting_suggestion() {
        let (mut app, cfg, _dir) = compose_app();
        key(&mut app, &cfg, KeyCode::Char('i'));
        paste(&mut app, &cfg, "ali");
        assert_eq!(
            app.active_compose()
                .unwrap()
                .address_complete
                .as_ref()
                .unwrap()
                .token,
            "ali"
        );
        paste(&mut app, &cfg, "ce@example.com\n");
        assert_eq!(
            app.active_compose().unwrap().to.as_str(),
            "alice@example.com "
        );
        assert_eq!(app.active_compose().unwrap().focused, ComposeField::To);
    }
}
