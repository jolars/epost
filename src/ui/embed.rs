//! Embedded `$EDITOR` session: spawns the user's editor under a pty,
//! parses the pty output through `vt100`, and exposes the parsed
//! screen for rendering via `tui-term`. Inputs are forwarded to the
//! pty's master in `forward_key`. The UI thread polls `is_done` each
//! tick to detect the editor exit and tear the session down.
//!
//! No async / await — the pty's reader runs on a `std::thread`, the
//! child wait runs on another, and both notify the UI thread via
//! `Arc<Mutex<_>>` (for the parser screen) and `mpsc::Receiver` (for
//! exit + redraw nudges).

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Minimum gap between redraw nudges from the pty reader. The parser
/// is still fed every byte; this only throttles the `Wake` sent to the
/// main loop so a burst of pty output (e.g. the screen-clearing flurry
/// nvim emits on exit) doesn't queue a redraw per chunk and starve the
/// waiter's exit Wake behind tens of `terminal.draw()` calls.
const WAKE_THROTTLE: Duration = Duration::from_millis(16);

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use tui_term::vt100;

use crate::ui::events::AppEvent;

/// vt100 callback impl that answers terminal-capability queries the
/// hosted editor (notably nvim) sends at startup. Without these replies,
/// nvim waits for per-query timeouts (~200ms–1s each) before falling
/// back to terminfo defaults — that's where the multi-second startup
/// tax we were seeing inside the embedded pty came from. Real terminals
/// answer these; the vt100 crate's default parser silently drops them.
///
/// We don't try to be a faithful vt500; the goal is "reply *something*
/// well-formed fast enough that nvim doesn't sit on a timeout."
#[derive(Default)]
struct ReplyCallbacks {
    /// Bytes the parser wants written back to the child. The reader
    /// thread drains this after each `parser.process()` call and forwards
    /// to the pty master writer.
    pending: Vec<u8>,
    /// Latest DECSCUSR (`CSI Ps SP q`) parameter the hosted editor
    /// requested. vt100 doesn't track cursor shape internally — without
    /// this, nvim's insert-mode beam was being dropped silently. Values:
    /// 0 = terminal default; 1 = blinking block; 2 = steady block;
    /// 3 = blinking underline; 4 = steady underline;
    /// 5 = blinking bar; 6 = steady bar.
    cursor_shape: u16,
    /// Set when `cursor_shape` changes; drained by
    /// `EditorSession::take_cursor_style_change` so the main loop can
    /// emit one `SetCursorStyle` per actual transition.
    cursor_shape_dirty: bool,
}

impl vt100::Callbacks for ReplyCallbacks {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first_param = || {
            params
                .iter()
                .next()
                .and_then(|p| p.first().copied())
                .unwrap_or(0)
        };
        match (i1, i2, c) {
            // DA1: "what kind of terminal are you?" — claim VT220-class.
            (None, _, 'c') => self.pending.extend_from_slice(b"\x1b[?62;c"),
            // DA2: secondary device attributes — claim xterm-like.
            (Some(b'>'), _, 'c') => self.pending.extend_from_slice(b"\x1b[>0;276;0c"),
            // DSR (device status report).
            (None, _, 'n') => match first_param() {
                5 => self.pending.extend_from_slice(b"\x1b[0n"), // terminal OK
                6 => self.pending.extend_from_slice(b"\x1b[1;1R"), // cursor pos (we don't actually know)
                _ => {}
            },
            // Report bracketed paste accurately so editors can negotiate it.
            // Other modes remain unrecognized, avoiding query timeouts.
            (Some(b'?'), Some(b'$'), 'p') => {
                let mode = first_param();
                let state = if mode == 2004 {
                    if screen.bracketed_paste() { 1 } else { 2 }
                } else {
                    0
                };
                let reply = format!("\x1b[?{mode};{state}$y");
                self.pending.extend_from_slice(reply.as_bytes());
            }
            // DECSCUSR: cursor shape. Captured here and surfaced via
            // `EditorSession::take_cursor_style_change` because vt100
            // itself doesn't model the shape — without this, nvim's
            // bar-in-insert / block-in-normal switching was a no-op.
            (Some(b' '), None, 'q') => {
                let shape = first_param().min(6);
                if shape != self.cursor_shape {
                    self.cursor_shape = shape;
                    self.cursor_shape_dirty = true;
                }
            }
            _ => {}
        }
    }
}

pub struct EditorSession {
    parser: Arc<Mutex<vt100::Parser<ReplyCallbacks>>>,
    master: Box<dyn MasterPty + Send>,
    writer: Sender<Vec<u8>>,
    done_rx: Receiver<()>,
    /// Set by the reader thread on first byte read from the pty.
    /// Until then the UI keeps showing the form preview, so the
    /// transition into the editor doesn't paint a blank frame
    /// before the editor's own initial draw lands.
    primed: Arc<AtomicBool>,
    done: bool,
    rows: u16,
    cols: u16,
}

impl EditorSession {
    /// Spawn `argv` under a pty sized `rows x cols`, with `path` as
    /// the final argument. `wake` is the main-loop event channel; the
    /// reader and waiter threads send `AppEvent::Wake` whenever new
    /// pty output arrives or the child exits, so the UI reacts in
    /// real time instead of polling on a timer.
    pub fn start(
        path: &Path,
        argv: &[String],
        rows: u16,
        cols: u16,
        wake: Sender<AppEvent>,
    ) -> Result<Self> {
        if argv.is_empty() {
            anyhow::bail!("no editor configured");
        }
        let pty = NativePtySystem::default();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("opening pty")?;

        let mut cmd = CommandBuilder::new(&argv[0]);
        for arg in &argv[1..] {
            cmd.arg(arg);
        }
        cmd.arg(path);
        // portable_pty's CommandBuilder calls env_clear() internally
        // and only re-adds what we set here, so without this pass-through
        // nvim/vim would launch with essentially $SHELL + $TERM and
        // nothing else — no HOME, PATH, LANG, COLORTERM, XDG_*, etc.
        // That breaks the user's config + plugins, falls back to 256
        // colors, and forces a getpwuid() lookup for home, all of which
        // make the embedded editor feel sluggish vs the same editor
        // launched from a normal shell.
        for (k, v) in std::env::vars_os() {
            cmd.env(k, v);
        }
        cmd.env("TERM", "xterm-256color");

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .context("spawning editor under pty")?;
        // Drop the slave handle in the parent so the child has the
        // only reference; otherwise EOF on the master never fires.
        drop(pair.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            rows,
            cols,
            0,
            ReplyCallbacks::default(),
        )));
        let primed = Arc::new(AtomicBool::new(false));

        let raw_writer = pair.master.take_writer().context("taking pty writer")?;
        let writer = input_writer(raw_writer);

        // Reader thread: pull bytes from the pty master, feed the
        // parser, write any capability-query replies the callbacks
        // queued back to the pty, and wake the main loop so it redraws.
        // `primed` flips on first byte so the UI knows when to swap the
        // "starting $EDITOR…" placeholder for the pty grid.
        let mut reader = pair
            .master
            .try_clone_reader()
            .context("cloning pty reader")?;
        {
            let parser = parser.clone();
            let primed = primed.clone();
            let wake = wake.clone();
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut last_wake: Option<Instant> = None;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut replies: Vec<u8> = Vec::new();
                            if let Ok(mut p) = parser.lock() {
                                p.process(&buf[..n]);
                                replies = std::mem::take(&mut p.callbacks_mut().pending);
                            }
                            if !replies.is_empty() {
                                let _ = writer.send(replies);
                            }
                            primed.store(true, Ordering::Release);
                            let now = Instant::now();
                            let elapsed = last_wake
                                .map(|t| now.duration_since(t))
                                .unwrap_or(WAKE_THROTTLE);
                            if elapsed >= WAKE_THROTTLE {
                                last_wake = Some(now);
                                let _ = wake.send(AppEvent::Wake);
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        // Waiter thread: block on child.wait(), then both signal
        // `done` (for the UI's `is_done` check) and wake the main
        // loop so finalize runs in the same iteration as the exit.
        let (done_tx, done_rx) = mpsc::channel();
        let wake_for_wait = wake.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = done_tx.send(());
            let _ = wake_for_wait.send(AppEvent::Wake);
        });

        Ok(Self {
            parser,
            master: pair.master,
            writer,
            done_rx,
            primed,
            done: false,
            rows,
            cols,
        })
    }

    /// True once the editor has emitted its first byte. The UI uses
    /// this to defer the preview→pty transition by one frame, avoiding
    /// a blank flicker before the editor's first paint.
    pub fn is_primed(&self) -> bool {
        self.primed.load(Ordering::Acquire)
    }

    /// Snapshot the current screen for rendering. Holds the parser
    /// lock for the duration of the callback so the reader thread
    /// can't mutate it mid-draw.
    pub fn with_screen<R>(&self, f: impl FnOnce(&vt100::Screen) -> R) -> R {
        let parser = self.parser.lock().expect("parser poisoned");
        f(parser.screen())
    }

    /// Visible cursor position the embedded editor wants to point at,
    /// in `(row, col)` cell coordinates relative to the pty grid.
    pub fn cursor_position(&self) -> (u16, u16) {
        self.with_screen(|s| s.cursor_position())
    }

    /// Whether the embedded editor has asked for the cursor to be
    /// hidden (e.g. nvim during a redraw burst). When true the host
    /// terminal cursor should not be positioned for this frame.
    pub fn hide_cursor(&self) -> bool {
        self.with_screen(|s| s.hide_cursor())
    }

    /// Drain a pending DECSCUSR change, if any. Returns the
    /// most-recently-seen shape param (0..=6) so the caller can emit
    /// `CSI Ps SP q` to the host terminal. Returns `None` when nothing
    /// has changed since the last drain — keeps us from spamming the
    /// host cursor-style escape on every frame.
    pub fn take_cursor_style_change(&self) -> Option<u16> {
        let mut p = self.parser.lock().ok()?;
        let cb = p.callbacks_mut();
        if cb.cursor_shape_dirty {
            cb.cursor_shape_dirty = false;
            Some(cb.cursor_shape)
        } else {
            None
        }
    }

    pub fn is_done(&mut self) -> bool {
        if self.done {
            return true;
        }
        match self.done_rx.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => {
                self.done = true;
                true
            }
            Err(TryRecvError::Empty) => false,
        }
    }

    /// Resize the pty + parser to a new geometry. No-op if the size
    /// hasn't changed; called by the compose draw whenever the body
    /// area's dimensions shift.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        if rows == self.rows && cols == self.cols {
            return;
        }
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut p) = self.parser.lock() {
            p.screen_mut().set_size(rows, cols);
        }
        self.rows = rows;
        self.cols = cols;
    }

    /// Translate a crossterm KeyEvent into bytes for the pty. Returns
    /// true if the key was understood and forwarded. Unknown keys are
    /// silently dropped (rather than guessing wrong bytes that the
    /// editor would misinterpret).
    pub fn forward_key(&mut self, k: KeyEvent) -> bool {
        let bytes = encode_key(k);
        if bytes.is_empty() {
            return false;
        }
        self.writer.send(bytes).is_ok()
    }

    pub fn forward_paste(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bracketed = self.with_screen(|screen| screen.bracketed_paste());
        let _ = self.writer.send(encode_paste(text, bracketed));
    }
}

fn input_writer(mut writer: Box<dyn Write + Send>) -> Sender<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    // A single queue preserves paste/key/reply ordering without making the UI
    // or PTY reader wait for a child to consume a large clipboard payload.
    std::thread::spawn(move || {
        for bytes in rx {
            if writer
                .write_all(&bytes)
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    tx
}

fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\n").replace('\n', "\r").into_bytes()
    }
}

fn encode_key(k: KeyEvent) -> Vec<u8> {
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let mut out = Vec::with_capacity(8);
    if alt {
        out.push(0x1b);
    }
    match k.code {
        KeyCode::Char(c) => {
            if ctrl {
                // Ctrl + ASCII letter / common puncts → C0 control.
                let lower = c.to_ascii_lowercase();
                let byte: Option<u8> = match lower {
                    'a'..='z' => Some((lower as u8) - b'a' + 1),
                    '@' => Some(0x00),
                    '[' => Some(0x1b),
                    '\\' => Some(0x1c),
                    ']' => Some(0x1d),
                    '^' => Some(0x1e),
                    '_' => Some(0x1f),
                    ' ' => Some(0x00),
                    _ => None,
                };
                if let Some(b) = byte {
                    out.push(b);
                } else {
                    return Vec::new();
                }
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Enter => out.push(b'\r'),
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Backspace => out.push(0x7f),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Left => out.extend_from_slice(b"\x1b[D"),
        KeyCode::Right => out.extend_from_slice(b"\x1b[C"),
        KeyCode::Up => out.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => out.extend_from_slice(b"\x1b[B"),
        KeyCode::Home => out.extend_from_slice(b"\x1b[H"),
        KeyCode::End => out.extend_from_slice(b"\x1b[F"),
        KeyCode::PageUp => out.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => out.extend_from_slice(b"\x1b[6~"),
        KeyCode::Insert => out.extend_from_slice(b"\x1b[2~"),
        KeyCode::F(n) => match n {
            1 => out.extend_from_slice(b"\x1bOP"),
            2 => out.extend_from_slice(b"\x1bOQ"),
            3 => out.extend_from_slice(b"\x1bOR"),
            4 => out.extend_from_slice(b"\x1bOS"),
            5 => out.extend_from_slice(b"\x1b[15~"),
            6 => out.extend_from_slice(b"\x1b[17~"),
            7 => out.extend_from_slice(b"\x1b[18~"),
            8 => out.extend_from_slice(b"\x1b[19~"),
            9 => out.extend_from_slice(b"\x1b[20~"),
            10 => out.extend_from_slice(b"\x1b[21~"),
            11 => out.extend_from_slice(b"\x1b[23~"),
            12 => out.extend_from_slice(b"\x1b[24~"),
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_encoding_follows_child_bracketed_mode() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        assert_eq!(
            encode_paste("é\r\nx", parser.screen().bracketed_paste()),
            "é\rx".as_bytes()
        );
        parser.process(b"\x1b[?2004h");
        assert_eq!(
            encode_paste("é\nx", parser.screen().bracketed_paste()),
            "\x1b[200~é\nx\x1b[201~".as_bytes()
        );
        parser.process(b"\x1b[?2004l");
        assert!(!parser.screen().bracketed_paste());
    }

    #[test]
    fn paste_capability_query_reports_enabled_and_disabled() {
        let mut parser = vt100::Parser::new_with_callbacks(24, 80, 0, ReplyCallbacks::default());
        parser.process(b"\x1b[?2004$p");
        assert_eq!(
            std::mem::take(&mut parser.callbacks_mut().pending),
            b"\x1b[?2004;2$y"
        );
        parser.process(b"\x1b[?2004h\x1b[?2004$p");
        assert_eq!(parser.callbacks_mut().pending, b"\x1b[?2004;1$y");
    }

    #[test]
    fn paste_and_following_keys_are_written_in_order() {
        struct Sink(Sender<Vec<u8>>);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::channel();
        let writer = input_writer(Box::new(Sink(tx)));
        let text = "x".repeat(100_000);
        let paste = encode_paste(&text, true);
        writer.send(paste.clone()).unwrap();
        writer.send(b"\x1b:wq\r".to_vec()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), paste);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            b"\x1b:wq\r"
        );
    }

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn kc(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn enter_is_cr() {
        assert_eq!(encode_key(k(KeyCode::Enter)), vec![b'\r']);
    }

    #[test]
    fn backspace_is_del() {
        assert_eq!(encode_key(k(KeyCode::Backspace)), vec![0x7f]);
    }

    #[test]
    fn arrow_up_is_csi_a() {
        assert_eq!(encode_key(k(KeyCode::Up)), b"\x1b[A");
    }

    #[test]
    fn ctrl_a_is_soh() {
        assert_eq!(
            encode_key(kc(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![0x01]
        );
    }

    #[test]
    fn alt_a_is_esc_prefixed_a() {
        assert_eq!(
            encode_key(kc(KeyCode::Char('a'), KeyModifiers::ALT)),
            vec![0x1b, b'a']
        );
    }

    #[test]
    fn plain_char_passes_through() {
        assert_eq!(encode_key(k(KeyCode::Char('x'))), vec![b'x']);
    }

    #[test]
    fn unicode_char_is_utf8_encoded() {
        assert_eq!(encode_key(k(KeyCode::Char('é'))), "é".as_bytes());
    }
}
