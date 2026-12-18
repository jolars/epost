//! `/` (global) and `g/` (local) fuzzy message search. The modal picker
//! loads the haystack and ranks queries on workers, then commits the matched
//! state to the message list when the user opens a result.
//!
//! Matches cover the subject and sender.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NConfig, Matcher, Utf32Str, Utf32String};
use std::collections::HashSet;

use crate::store::index::MessageRow;
use crate::store::views::{self, MessageKey, message_key};
use crate::ui::app::MsgRef;
use crate::ui::text_input::TextInput;

/// Cap visible results to keep the list pane snappy even on huge
/// haystacks. The user narrows by typing rather than scrolling.
const MAX_RESULTS: usize = 200;

#[derive(Debug)]
pub struct SearchState {
    pub kind: SearchKind,
    pub query: TextInput,
    pub filter_query: TextInput,
    pub filter_error: Option<String>,
    /// Owned message rows the matcher scores against. Captured once at
    /// mode entry from `Index::list_scope` so keystrokes don't re-query.
    pub haystack: Vec<MessageRow>,
    waiting: HashSet<MessageKey>,
    sent: HashSet<MessageKey>,
    /// Pre-built haystack strings (`"<subject> <from>"`) in nucleo's
    /// preferred form, indexed in sync with `haystack`.
    haystack_strs: Vec<Utf32String>,
    /// Per-row folder-priority index for global search (lower = higher
    /// rank within a score tier). `u16::MAX` means "not in the priority
    /// list" — those still match but sort after listed folders. Local
    /// search uses all-zeroes.
    folder_priority: Vec<u16>,
    /// `(haystack_idx, score)` sorted highest-score first.
    pub results: Vec<(usize, u32)>,
    /// Message selected before opening the picker, used when leaving the
    /// committed result list.
    pub prior_selected_msgid: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SearchKind {
    /// `g/` — within the current physical or virtual conversation view.
    /// Results retain their actual folder, including cross-folder context.
    Local {
        #[allow(dead_code)]
        account: Option<String>,
        #[allow(dead_code)]
        folder: String,
    },
    /// `/` — across `folders` within `account` (honoring the sidebar's
    /// scope; `account = None` crosses every account). `folders` carries
    /// the priority order from `[search].global_folders`; empty means
    /// "every folder, score-only ranking."
    Global {
        #[allow(dead_code)]
        account: Option<String>,
        folders: Vec<String>,
    },
}

impl SearchKind {
    pub fn is_global(&self) -> bool {
        matches!(self, SearchKind::Global { .. })
    }
}

enum Filter {
    Waiting,
    Unread,
    Flagged,
    Sent,
    From(Pattern),
    Subject(Pattern),
}

fn pattern(text: &str) -> Pattern {
    Pattern::parse(text, CaseMatching::Smart, Normalization::Smart)
}

impl Filter {
    fn parse(word: &str, bare_status: bool) -> Option<Self> {
        match word {
            "is:waiting" => Some(Self::Waiting),
            "is:unread" => Some(Self::Unread),
            "is:flagged" => Some(Self::Flagged),
            "is:sent" => Some(Self::Sent),
            "waiting" if bare_status => Some(Self::Waiting),
            "unread" if bare_status => Some(Self::Unread),
            "flagged" if bare_status => Some(Self::Flagged),
            "sent" if bare_status => Some(Self::Sent),
            _ => {
                let (field, raw) = word.split_once(':')?;
                let value = if raw.starts_with('"') {
                    raw.strip_prefix('"')?.strip_suffix('"')?
                } else {
                    raw
                };
                if value.is_empty() {
                    return None;
                }
                match field {
                    "from" => Some(Self::From(pattern(value))),
                    "subject" => Some(Self::Subject(pattern(value))),
                    _ => None,
                }
            }
        }
    }
}

/// Keep quoted field values and escaped spaces together. The original
/// spelling of ordinary fuzzy terms is preserved for nucleo's parser.
fn query_terms(input: &str) -> Vec<&str> {
    let mut terms = Vec::new();
    let mut start = None;
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in input.char_indices() {
        if c.is_whitespace() && !quoted && !escaped {
            if let Some(from) = start.take() {
                terms.push(&input[from..i]);
            }
            continue;
        }
        start.get_or_insert(i);
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }
    }
    if let Some(from) = start {
        terms.push(&input[from..]);
    }
    terms
}

impl SearchState {
    pub fn new(
        kind: SearchKind,
        haystack: Vec<MessageRow>,
        prior_msgid: Option<String>,
        waiting: HashSet<MessageKey>,
        sent: HashSet<MessageKey>,
    ) -> Self {
        let haystack_strs: Vec<Utf32String> = haystack
            .iter()
            .map(|r| {
                let subj = r.subject.as_deref().unwrap_or("");
                let from = r.from_addr.as_deref().unwrap_or("");
                Utf32String::from(format!("{subj} {from}").as_str())
            })
            .collect();
        let folder_priority: Vec<u16> = match &kind {
            SearchKind::Local { .. } => vec![0; haystack.len()],
            SearchKind::Global { folders, .. } => haystack
                .iter()
                .map(|r| {
                    if folders.is_empty() {
                        0
                    } else {
                        folders
                            .iter()
                            .position(|f| f == &r.folder)
                            .map(|i| i as u16)
                            .unwrap_or(u16::MAX)
                    }
                })
                .collect(),
        };
        let mut state = Self {
            kind,
            query: TextInput::new(),
            filter_query: TextInput::new(),
            filter_error: None,
            haystack,
            waiting,
            sent,
            haystack_strs,
            folder_priority,
            results: Vec::new(),
            prior_selected_msgid: prior_msgid,
        };
        state.refresh();
        state
    }

    /// Look up the row at `result_idx` in the *results* (not the
    /// haystack). Returns `None` when the index is out of range.
    pub fn row(&self, result_idx: usize) -> Option<&MessageRow> {
        self.results
            .get(result_idx)
            .and_then(|(i, _)| self.haystack.get(*i))
    }

    pub fn selected_row(&self, selected: usize) -> Option<&MessageRow> {
        if self.results.is_empty() {
            return None;
        }
        let i = selected.min(self.results.len() - 1);
        self.row(i)
    }

    /// Re-score `haystack` against the current query and refresh
    /// `results`. Empty query: show every row sorted by folder priority
    /// (global) or in haystack order (local; date-DESC from list_scope).
    pub fn refresh(&mut self) {
        let q = self.query.as_str();
        let filter_query = self.filter_query.as_str();
        self.filter_error = None;
        if q.is_empty() && filter_query.is_empty() {
            self.results = (0..self.haystack.len()).map(|i| (i, 0u32)).collect();
            if matches!(self.kind, SearchKind::Global { .. }) {
                let prio = &self.folder_priority;
                self.results.sort_by(|a, b| prio[a.0].cmp(&prio[b.0]));
            }
            self.results.truncate(MAX_RESULTS);
            return;
        }
        let mut matcher = Matcher::new(NConfig::DEFAULT);
        let mut filters = Vec::new();
        let mut words = Vec::new();
        for word in query_terms(q) {
            if let Some(filter) = Filter::parse(word, false) {
                filters.push(filter);
            } else {
                words.push(word);
            }
        }
        for word in query_terms(filter_query) {
            let Some(filter) = Filter::parse(word, true) else {
                self.filter_error = Some(format!("Unknown or incomplete filter: {word}"));
                self.results.clear();
                return;
            };
            filters.push(filter);
        }
        let free = pattern(&words.join(" "));
        let mut scratch = Vec::new();
        let mut scored: Vec<(usize, u32)> = Vec::new();
        for (i, hs) in self.haystack_strs.iter().enumerate() {
            let row = &self.haystack[i];
            let mut score = 0u32;
            let matches = filters.iter().all(|filter| {
                let field_score = match filter {
                    Filter::Waiting => (views::is_conversation_folder(&row.folder)
                        && self.waiting.contains(&message_key(row)))
                    .then_some(0),
                    Filter::Unread => (!row.flags.contains('S')).then_some(0),
                    Filter::Flagged => row.flags.contains('F').then_some(0),
                    Filter::Sent => {
                        (row.folder == "Sent" || self.sent.contains(&message_key(row))).then_some(0)
                    }
                    Filter::From(p) => p.score(
                        Utf32Str::new(row.from_addr.as_deref().unwrap_or(""), &mut scratch),
                        &mut matcher,
                    ),
                    Filter::Subject(p) => p.score(
                        Utf32Str::new(row.subject.as_deref().unwrap_or(""), &mut scratch),
                        &mut matcher,
                    ),
                };
                if let Some(field_score) = field_score {
                    score = score.saturating_add(field_score);
                    true
                } else {
                    false
                }
            });
            if matches && let Some(free_score) = free.score(hs.slice(..), &mut matcher) {
                scored.push((i, score.saturating_add(free_score)));
            }
        }
        let prio = &self.folder_priority;
        // Score desc → folder priority asc → haystack idx asc (date DESC
        // from list_scope already, so lower idx = newer).
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| prio[a.0].cmp(&prio[b.0]))
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(MAX_RESULTS);
        self.results = scored;
    }

    /// Drop a row from the haystack and re-run the matcher. Used after
    /// a cross-folder move on a search result so the moved row stops
    /// showing in `results`. Keyed on the full `(msgid, account,
    /// folder)` identity so a same-msgid copy in another account/folder
    /// (a global search can surface several) isn't dropped by mistake.
    pub fn drop_msg(&mut self, target: &MsgRef) {
        let Some(idx) = self.haystack.iter().position(|r| target.matches(r)) else {
            return;
        };
        self.haystack.remove(idx);
        self.haystack_strs.remove(idx);
        self.folder_priority.remove(idx);
        self.refresh();
    }

    /// Patch `path` / `flags` on a row in the haystack so the bold-unread
    /// list rendering stays accurate after a flag toggle on a search
    /// result. No-op when the identity isn't in the haystack.
    pub fn patch_msg(&mut self, target: &MsgRef, new_path: &std::path::Path, new_flags: &str) {
        if let Some(r) = self.haystack.iter_mut().find(|r| target.matches(r)) {
            r.path = new_path.to_path_buf();
            r.flags = new_flags.to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn row(msgid: &str, subject: &str, from: &str, folder: &str) -> MessageRow {
        MessageRow {
            msgid: msgid.into(),
            account: "dev".into(),
            folder: folder.into(),
            path: PathBuf::from("/x"),
            date: 0,
            from_addr: Some(from.into()),
            subject: Some(subject.into()),
            in_reply: None,
            refs: vec![],
            flags: "S".into(),
        }
    }

    #[test]
    fn composable_filters_match_fields_and_conversation_status() {
        let mut original = row(
            "received",
            "Status report",
            "Morgan Cho <morgan@x>",
            "INBOX",
        );
        original.flags = "F".into();
        let outgoing = row("sent", "Re: Status report", "Me <me@x>", "Sent");
        let unrelated = row("other", "Morgan and the report", "Alice <alice@x>", "INBOX");
        let waiting = HashSet::from([message_key(&original), message_key(&outgoing)]);
        let sent = HashSet::from([message_key(&outgoing)]);
        let mut s = SearchState::new(
            SearchKind::Global {
                account: None,
                folders: vec![],
            },
            vec![original, outgoing, unrelated],
            None,
            waiting,
            sent,
        );
        for (query, expected) in [
            ("is:waiting", vec!["received", "sent"]),
            ("from:morgan is:waiting", vec!["received"]),
            ("from:\"Morgan Cho\" is:waiting", vec!["received"]),
            ("from:morgan is:flagged is:unread report", vec!["received"]),
            ("subject:status is:sent", vec!["sent"]),
            ("is:waiting is:sent is:flagged", vec![]),
        ] {
            s.query = TextInput::from_string(query);
            s.refresh();
            assert_eq!(
                s.results
                    .iter()
                    .map(|(i, _)| s.haystack[*i].msgid.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "query {query}"
            );
        }
    }

    #[test]
    fn separate_filter_field_combines_with_fuzzy_query_and_validates_tokens() {
        let mut a = row(
            "a",
            "Annual status report",
            "Morgan Cho <morgan@x>",
            "INBOX",
        );
        a.flags = "F".into();
        let b = row("b", "Annual status report", "Alice <alice@x>", "INBOX");
        let c = row("c", "Meeting notes", "Morgan Cho <morgan@x>", "INBOX");
        let mut state = SearchState::new(
            SearchKind::Local {
                account: None,
                folder: "INBOX".into(),
            },
            vec![a, b, c],
            None,
            HashSet::new(),
            HashSet::new(),
        );
        state.query = TextInput::from_string("annual report");
        state.filter_query = TextInput::from_string("unread flagged from:\"Morgan Cho\"");
        state.refresh();
        assert_eq!(state.results.len(), 1);
        assert_eq!(state.selected_row(0).unwrap().msgid, "a");
        state.filter_query = TextInput::from_string("is:unread unknown");
        state.refresh();
        assert!(state.results.is_empty());
        assert!(state.filter_error.as_deref().unwrap().contains("unknown"));
        state.filter_query = TextInput::from_string("subject:report");
        state.refresh();
        assert!(state.filter_error.is_none());
        assert_eq!(state.results.len(), 2);
    }

    #[test]
    fn empty_query_shows_everything() {
        let hs = vec![
            row("<a>", "alpha", "", "INBOX"),
            row("<b>", "beta", "", "INBOX"),
        ];
        let s = SearchState::new(
            SearchKind::Local {
                account: None,
                folder: "INBOX".into(),
            },
            hs,
            None,
            HashSet::new(),
            HashSet::new(),
        );
        assert_eq!(s.results.len(), 2);
    }

    #[test]
    fn fuzzy_ranks_subject_match_first() {
        let hs = vec![
            row("<a>", "Welcome to epost", "alice@x", "INBOX"),
            row("<b>", "Meeting notes", "bob@x", "INBOX"),
            row("<c>", "Hello there", "carol@x", "INBOX"),
        ];
        let mut s = SearchState::new(
            SearchKind::Local {
                account: None,
                folder: "INBOX".into(),
            },
            hs,
            None,
            HashSet::new(),
            HashSet::new(),
        );
        for c in "welcome".chars() {
            s.query.insert_char(c);
        }
        s.refresh();
        let top = s.row(0).unwrap();
        assert_eq!(top.msgid, "<a>");
    }

    #[test]
    fn global_priority_orders_within_score_tier() {
        // Two rows tied on score; the one in the higher-priority folder
        // (INBOX < Archive) wins.
        let hs = vec![
            row("<arch>", "report draft", "x@x", "Archive"),
            row("<inb>", "report draft", "y@y", "INBOX"),
        ];
        let mut s = SearchState::new(
            SearchKind::Global {
                account: None,
                folders: vec!["INBOX".into(), "Archive".into()],
            },
            hs,
            None,
            HashSet::new(),
            HashSet::new(),
        );
        for c in "report".chars() {
            s.query.insert_char(c);
        }
        s.refresh();
        let top = s.row(0).unwrap();
        assert_eq!(
            top.msgid, "<inb>",
            "INBOX outranks Archive in priority tier"
        );
    }

    #[test]
    fn drop_msgid_removes_from_results() {
        let hs = vec![
            row("<a>", "alpha", "", "INBOX"),
            row("<b>", "beta", "", "INBOX"),
        ];
        let mut s = SearchState::new(
            SearchKind::Local {
                account: None,
                folder: "INBOX".into(),
            },
            hs,
            None,
            HashSet::new(),
            HashSet::new(),
        );
        s.drop_msg(&MsgRef {
            msgid: "<a>".into(),
            account: "dev".into(),
            folder: "INBOX".into(),
        });
        assert_eq!(s.results.len(), 1);
        assert_eq!(s.row(0).unwrap().msgid, "<b>");
    }

    #[test]
    fn patch_row_updates_flags() {
        let hs = vec![row("<a>", "alpha", "", "INBOX")];
        let mut s = SearchState::new(
            SearchKind::Local {
                account: None,
                folder: "INBOX".into(),
            },
            hs,
            None,
            HashSet::new(),
            HashSet::new(),
        );
        s.patch_msg(
            &MsgRef {
                msgid: "<a>".into(),
                account: "dev".into(),
                folder: "INBOX".into(),
            },
            std::path::Path::new("/new"),
            "ST",
        );
        let r = s.row(0).unwrap();
        assert_eq!(r.flags, "ST");
        assert_eq!(r.path, std::path::PathBuf::from("/new"));
    }
}
