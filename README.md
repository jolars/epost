# epost

[![build-and-test](https://github.com/jolars/epost/actions/workflows/build-and-test.yml/badge.svg)](https://github.com/jolars/epost/actions/workflows/build-and-test.yml)
[![lint](https://github.com/jolars/epost/actions/workflows/lint.yml/badge.svg)](https://github.com/jolars/epost/actions/workflows/lint.yml)

A terminal email client for Linux maildirs, written in Rust.

`epost` reads mail that `mbsync` (or any other maildir writer) put on disk and
sends by piping to `msmtp`. It has no IMAP or SMTP implementation of its own.
HTML mail is a first-class citizen: bodies are parsed with `html5ever` and
rendered into the terminal cell grid, with a Vimium-style link picker, inline
images via the terminal's image protocol, and an `:open` escape hatch to the
system browser for the messages a cell grid can't do justice to.

**Status:** pre-1.0 and under active development. Usable, but expect rough
edges and changing defaults.

## Highlights

- Vim-style modal input throughout: reader, message list, and composer.
- Four-pane layout (folders, message list, reader, cmdline) with a unified
  inbox across accounts.
- Maildir is the source of truth; the SQLite index is a disposable cache that
  can be deleted and rebuilt at any time.
- Live `inotify` watching, so external syncs show up without a restart.
- Threaded message list, flags, cross-folder moves with undo, search.
- Compose with attachments, address completion, and a native vim-style body
  editor (or your `$EDITOR` under a pty).
- Remote content is never fetched, and nothing in the HTML path can execute
  code.

## Requirements

- Linux, a recent Rust toolchain.
- `mbsync` (or equivalent) to fetch mail, and `msmtp` to send it.
- A terminal supporting the kitty graphics protocol, iTerm2 inline images, or
  sixel for inline images; anything else falls back to half-blocks or
  placeholders.

## Install

With Nix:

```sh
nix run github:jolars/epost
```

From source:

```sh
cargo install --path .
```

## Configuration

`epost` reads `~/.config/epost/config.toml` (strictly: unknown keys are an
error) and never writes it. A minimal config:

```toml
[accounts.personal]
maildir = "~/Mail/personal"
from = "Jane Doe <jane@example.com>"
sent = "Sent"
drafts = "Drafts"
archive = "Archive"
trash = "Trash"

[smtp]
command = ["msmtp", "-t"]

[sync]
# Optional: what `:sync` runs. Omit if you drive mbsync from a timer.
command = ["mbsync", "-a"]
```

See the *Configuration* section of [`DESIGN.md`](DESIGN.md) for the full
schema.

CLI flags: `--config <path>` and `--cache <path>` override the config and index
locations.

The native composer body soft-wraps at 72 terminal columns by default,
or at the available width when the pane is narrower. To change the width:

```toml
[compose]
wrap_width = 72
```

Set `wrap_width = 0` to wrap at the full pane width, or `wrap = "off"` to
disable soft wrapping. Wrapping changes only the display; it leaves the
draft's text unchanged. `text_width` separately controls paragraph
reformatting with `gq` and `gw`. External editors use their own settings.

## Mailto links

Pass a `mailto:` URI to open a prefilled compose tab:

```sh
epost 'mailto:someone@example.com?subject=Hello%20there&body=First%20line%0D%0ASecond%20line'
```

The URI can supply To, Cc, Bcc, subject, and body. Percent-encoded UTF-8 is
decoded, and `+` stays literal (use `%20` for spaces). Other fields, including
attachment paths, are ignored. The draft opens for editing and sends only
when you invoke `:send`.

In the reader, follow an HTML `mailto:` link with `gx` or the `f` link picker
to open a compose tab. The sender follows the current account scope, or the
primary account in the unified view and on command-line launch.

The Nix package includes `epost.desktop`, which launches epost in a terminal.
To make it the default mail handler with Home Manager, install the package
in `home.packages` and set:

```nix
xdg.mimeApps = {
  enable = true;
  defaultApplications."x-scheme-handler/mailto" = [ "epost.desktop" ];
};
```

For a source installation, install the desktop entry and select it:

```sh
install -Dm644 assets/epost.desktop "${XDG_DATA_HOME:-$HOME/.local/share}/applications/epost.desktop"
xdg-mime default epost.desktop x-scheme-handler/mailto
```

The desktop environment must be able to find `epost` and launch a terminal.
External links open a new compose tab in the first running instance using
the same config path. If none is running, epost starts normally. Restart an
older instance after upgrading to enable forwarding.

For a desktop handler that avoids opening a terminal when epost is already
running, call `epost --reuse "$uri"` first. Status 0 means the draft was handed
off; status 3 means no instance is running, so the handler should launch
`epost "$uri"` in a terminal. Other errors should be reported without launching
another instance. Forwarding uses a private Unix socket under
`$XDG_RUNTIME_DIR/epost/instances` (or the cache directory if unset), and
preserves the running instance's account scope and existing drafts.

## Sending and drafts

Configure `drafts` for each sending account, using the folder name in its
maildir (for example, `"[Gmail]/Drafts"` for Gmail). Only configured folders
appear in the sidebar. Use `:postpone` to save a draft and Enter in Drafts to
resume it, including its attachments.

`:send` saves the complete message to Drafts before invoking SMTP. If saving
fails, the message stays in the composer and nothing is sent. A failed send
or `:cancel-send` restores the composer and keeps the saved draft for recovery
after a restart. Sending successfully removes the draft after writing the
Sent copy. If only the Sent copy fails, the status says the message was sent
and the draft remains; do not resend it.

While a send is pending, wait for completion or use `:cancel-send` before
quitting. Cancellation works during `[compose].send_delay_secs` (10 seconds
by default), before SMTP starts. Failed sends are never retried automatically.

## Replying

In the message list or reader pane, press `r` to reply to all or `R` to reply
only to the sender. Replies honor `Reply-To` when present. The commands
`:reply-all` and `:reply` provide the same actions.

## Attaching files

In a compose tab, focus the Attach row and press Enter on `+ Add attachment...`,
or run `:attach` to open the file picker. Type a path or part of a filename to
fuzzy-filter the current directory. The same drop-down appears while typing
`:attach <path>`.

- Use Up/Down or Ctrl-N/Ctrl-P to select a match.
- Press Tab to complete the selected path. Enter opens a directory or attaches
  the selected file. Shift-Tab selects the previous match.
- Use `~/` for your home directory and `../` to go up. Type a leading `.` to
  show hidden entries. Matching browses one directory at a time.
- Press Escape to cancel. Paths with spaces need no quotes.

Directory reads and fuzzy matching run in the background. Files are read when
you send the message, so you can still edit an attachment after adding it.

## Conversations and follow-ups

Inbox and other ordinary folders show complete conversations, including related
messages in Sent, Archive, and other configured folders. Messages in Sent are
marked with `↗` in the list. Drafts, Spam, and Trash remain separate.
If a message has copies in multiple folders on the same account, the
conversation shows one copy, preferring the current physical folder. Waiting
prefers the Sent copy of an outgoing message.

Two virtual views are available in the sidebar for each account and the unified
scope:

- **Waiting** (`:waiting`) shows conversations whose latest unanswered message
  is in Sent. A later incoming reply removes the conversation from Waiting,
  even if the reply is archived. This includes sent-only conversations.
- **Active** (`:active`) combines conversations from Inbox and Waiting.
  `:inbox` returns to Inbox.

The virtual views count conversations, and their unread counts indicate
conversations with unread messages. They do not create maildir folders.
To open Active by default, add this to your configuration:

```toml
[ui]
startup_view = "active"
```

The default is `"inbox"`. You can also use `"waiting"`.

## Search

Press `/` to open the message picker across the configured search folders, or
`g/` to search the current conversation view. Type a sender or subject to
narrow the results.
The highlighted message has a live preview, with results to the left on wide
terminals and above the preview on smaller terminals.

- Press Ctrl-G to switch between the fuzzy query and a separate Filters field.
- Use Up/Down or Ctrl-N/Ctrl-P to select a result.
- Use Page Up/Page Down to scroll the preview without changing the selection.
- Press Enter to open the result and continue working with the matched messages.
- Press Escape to close the picker and return to the previous view.

You can also select results and scroll the preview with the mouse. Previewing a
message leaves its read status unchanged.

Search filters can be combined with fuzzy text and with each other.
Use Ctrl-G to put filters in their own field, while the Query field handles
sender and subject text. For example, put `report` in Query and
`is:waiting is:sent` in Filters. Press Ctrl-G again to edit the query.
Filters can also be typed directly into Query. In the Filters field, the
status names `waiting`, `sent`, `unread`, and `flagged` are shorthand for
their `is:` forms.

| Filter | Matches |
|---|---|
| `is:waiting` | Messages in Waiting conversations |
| `is:sent` | Messages with a Sent copy |
| `is:unread` | Unread messages |
| `is:flagged` | Flagged messages |
| `from:morgan` | Senders matching Morgan |
| `subject:report` | Subjects matching report |

For example, `from:morgan is:waiting` finds messages from Morgan in conversations
where you are waiting for a reply. `is:sent is:waiting report` finds your
outgoing messages in waiting conversations about a report.

## Thread folding

In the message list, use these Vim-style keys:

- `zc` collapses the selected message's thread.
- `zo` expands it.
- `za` toggles it.
- `zM` collapses all threads in the current folder.
- `zR` expands all threads in the current folder.

A collapsed thread shows its root, message count, and unread count. Navigation
and visual selections use visible rows. Press `A` to archive the whole thread
or `D` to trash it, including hidden replies from other folders. Messages
already in the destination stay there. Press `u` once to undo the thread move.

Other message actions operate on the selected visible message or range, using
each message's actual folder. Folding is remembered during the session, and
search results remain flat.

## Message source

Select a message in the message list or search results and use these commands:

- `:raw` opens the original message source as a text file using `[reader].browser`.
- `:yank-raw` copies the complete source using `[reader].clipboard` or OSC 52.
  For large messages, configure a clipboard command such as `["wl-copy"]`.
- `:save-raw <path>` exports the original message as an `.eml` file. If the
  path is a directory, epost saves `message.eml` in it. Existing files are
  preserved.

The source includes all headers, MIME parts, and encoded attachments.

## Copy and paste

The composer's From, To, Cc, Bcc, and Subject fields support Vim selection
and yanking. Press `v` to select characters, move with `h`/`l`, word
motions, `0`, or `$`, and press `y` to copy. `V` selects the whole field.
You can also use `yy` for the whole field, `y$` or `Y` for its remaining
text, and text objects such as `yiw` or `yi<` (the email inside angle
brackets). Selection stays in one field; Escape or switching fields
cancels it. Use `p`/`P` to paste after/before the cursor, or replace a
visual selection. Headers and the native body editor share a yank buffer,
and explicit yanks also use the clipboard configured by `[reader].clipboard`
(OSC 52 by default).

Use your terminal's paste shortcut (often `Ctrl-Shift-V`) in the composer
body, headers, attachment path input, command line, or search. Pasted text
stays in the focused input; line breaks in single-line fields become spaces,
and pasting never submits the field. Terminal paste also works inside the
embedded `$EDITOR`.

For Vim clipboard paste, configure a command that prints clipboard text:

```toml
[clipboard]
paste_command = ["wl-paste", "--no-newline", "--type", "text"]
# X11 alternative:
# paste_command = ["xclip", "-selection", "clipboard", "-out"]
```

Install the chosen command separately (for example, `wl-clipboard` on
NixOS). Use `"+p` or `"+P` in composer Normal mode to paste after or before
the cursor. In Insert/Replace mode, the attachment path input, command line,
or search, use `Ctrl-R` followed by `+`. Ordinary composer `p`/`P` keep using
epost's internal yank buffer, and Normal-mode `Ctrl-R` remains redo.

Body paste preserves indentation and trailing newlines. Visual Char/Line
paste replaces the selection; Visual Block paste is not supported. Clipboard
commands run on the desktop hosting epost; use terminal paste over SSH.
A clipboard read expires after five seconds, and further keyboard, paste,
or mouse input cancels its pending insertion. Existing `[reader].clipboard`
settings continue to control copying.

## Development

The devshell (Rust toolchain, `bacon`, `mbsync`, `msmtp`, `cargo-insta`) comes
from `devenv.nix`; run `direnv allow` to activate it. All commands go through
[go-task](https://taskfile.dev):

```sh
task dev    # main loop, auto-rebuilding against dev/config.toml
task run    # one-shot run against the dev config
task ci     # fmt:check + lint + test
task --list # everything else
```

`dev/` holds an in-repo fixture maildir and stub `msmtp`/browser scripts, so
development never touches real mail.

[`DESIGN.md`](DESIGN.md) is the authoritative architecture document,
[`AGENTS.md`](AGENTS.md) tracks implementation state, and [`TODO.md`](TODO.md)
lists what's next.
