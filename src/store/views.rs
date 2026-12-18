//! Conversation projections over the disposable index. All displayed rows
//! retain their real account, folder and maildir path; virtual views never
//! become destinations for filesystem operations.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::store::index::{FolderStat, Index, MessageRow};
use crate::store::thread::{ThreadedRow, build_threads};

// NUL cannot be present in a filesystem folder name, so virtual views cannot
// collide with configured or discovered physical folders.
pub const WAITING: &str = "\0waiting";
pub const ACTIVE: &str = "\0active";

pub type MessageKey = (String, String);

pub fn message_key(row: &MessageRow) -> MessageKey {
    (row.account.clone(), row.msgid.clone())
}

pub fn is_virtual(folder: &str) -> bool {
    matches!(folder, WAITING | ACTIVE)
}

pub fn display_name(folder: &str) -> &str {
    match folder {
        WAITING => "Waiting",
        ACTIVE => "Active",
        _ => folder,
    }
}

/// Drafts, spam and trash are handled as independent physical folders.
pub fn is_conversation_folder(folder: &str) -> bool {
    !matches!(folder, "Drafts" | "Spam" | "Trash")
}

pub fn affected_by(view: &str, changed_folder: &str) -> bool {
    view == changed_folder
        || (is_conversation_folder(view) && is_conversation_folder(changed_folder))
}

pub struct Projection {
    pub rows: Vec<ThreadedRow>,
    /// All messages that belong to a waiting conversation, irrespective of
    /// which physical folder is the current view.
    pub waiting: HashSet<MessageKey>,
    pub sent: HashSet<MessageKey>,
    pub stats: Vec<FolderStat>,
}

pub fn load(index: &Index, account: Option<&str>, folder: &str) -> Result<Projection> {
    let mut projection = project(index.list_conversation_rows(account)?, Some(folder));
    if !is_conversation_folder(folder) {
        projection.rows = build_threads(index.list_folder(account, folder)?);
    }
    Ok(projection)
}

/// Conversation metadata for a scope, without materializing a visible list.
pub fn metadata(index: &Index, account: Option<&str>) -> Result<Projection> {
    Ok(project(index.list_conversation_rows(account)?, None))
}

fn copy_priority(folder: &str, preferred: &str) -> u8 {
    match folder {
        name if name == preferred => 0,
        "INBOX" => 1,
        "Sent" => 2,
        "Archive" => 3,
        _ => 4,
    }
}

/// Use one copy of each logical message per account in a conversation.
/// Prefer the actual folder being viewed, then Inbox, Sent and Archive.
/// Waiting prefers the Sent copy for outgoing messages. Separate deliveries
/// to different accounts remain distinct.
fn project(rows: Vec<MessageRow>, folder: Option<&str>) -> Projection {
    let mut sent = HashSet::new();
    let mut inbox = HashSet::new();
    let mut unread_copies = HashSet::new();
    let mut copies: HashMap<MessageKey, MessageRow> = HashMap::new();
    let preferred = match folder {
        Some(WAITING) => "Sent",
        Some(name) if !is_virtual(name) => name,
        _ => "INBOX",
    };
    for row in rows {
        let key = message_key(&row);
        if row.folder == "Sent" {
            sent.insert(key.clone());
        }
        if row.folder == "INBOX" {
            inbox.insert(key.clone());
        }
        if !row.flags.contains('S') {
            unread_copies.insert(key.clone());
        }
        match copies.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let current = entry.get();
                if (copy_priority(&row.folder, preferred), &row.folder)
                    < (copy_priority(&current.folder, preferred), &current.folder)
                {
                    entry.insert(row);
                }
            }
        }
    }
    let mut unique: Vec<_> = copies.into_values().collect();
    unique.sort_by(|a, b| {
        b.date
            .cmp(&a.date)
            .then_with(|| a.account.cmp(&b.account))
            .then_with(|| a.msgid.cmp(&b.msgid))
    });
    let threaded = build_threads(unique);
    // Record actual parent/child relationships before joining orphan roots.
    // The synthetic display indentation for a missing ancestor is not a
    // causal reply and must not affect Waiting classification.
    let known_parents: HashSet<_> = threaded
        .windows(2)
        .filter(|pair| pair[1].depth > pair[0].depth)
        .map(|pair| message_key(&pair[0].row))
        .collect();
    let threaded = merge_related_roots(threaded);
    let mut selected = vec![false; threaded.len()];
    let mut waiting = HashSet::new();
    let mut waiting_stat = FolderStat {
        folder: WAITING.into(),
        total: 0,
        unread: 0,
    };
    let mut active_stat = FolderStat {
        folder: ACTIVE.into(),
        total: 0,
        unread: 0,
    };
    let mut start = 0;
    while start < threaded.len() {
        let end = threaded[start + 1..]
            .iter()
            .position(|row| row.depth == 0)
            .map_or(threaded.len(), |i| start + 1 + i);
        let thread = &threaded[start..end];
        // A message with a known reply cannot be the waiting message, even
        // when a remote sender's clock puts that reply earlier in time.
        let latest = thread
            .iter()
            .filter(|row| !known_parents.contains(&message_key(&row.row)))
            .max_by_key(|row| (row.row.date, !sent.contains(&message_key(&row.row))))
            .expect("non-empty conversation");
        // If independent leaf timestamps tie, an incoming message wins.
        let is_waiting = sent.contains(&message_key(&latest.row));
        let in_inbox = thread
            .iter()
            .any(|row| inbox.contains(&message_key(&row.row)));
        let is_active = in_inbox || is_waiting;
        let unread = thread
            .iter()
            .any(|row| unread_copies.contains(&message_key(&row.row)));
        if is_waiting {
            waiting.extend(thread.iter().map(|row| message_key(&row.row)));
            waiting_stat.total += 1;
            waiting_stat.unread += u64::from(unread);
        }
        if is_active {
            active_stat.total += 1;
            active_stat.unread += u64::from(unread);
        }
        let include = match folder {
            Some(WAITING) => is_waiting,
            Some(ACTIVE) => is_active,
            Some("INBOX") => in_inbox,
            Some(other) => thread.iter().any(|row| row.row.folder == other),
            None => false,
        };
        if include {
            selected[start..end].fill(true);
        }
        start = end;
    }
    Projection {
        rows: threaded
            .into_iter()
            .zip(selected)
            .filter_map(|(row, include)| include.then_some(row))
            .collect(),
        waiting,
        sent,
        stats: vec![waiting_stat, active_stat],
    }
}

/// A shared References entry can connect replies even if the original
/// message is no longer indexed. Keep these roots in one conversation,
/// choosing the oldest surviving root for the foldable display.
fn merge_related_roots(threaded: Vec<ThreadedRow>) -> Vec<ThreadedRow> {
    let starts: Vec<_> = threaded
        .iter()
        .enumerate()
        .filter_map(|(i, row)| (row.depth == 0).then_some(i))
        .collect();
    let mut parents: Vec<_> = (0..starts.len()).collect();
    let mut referenced = HashMap::new();
    let ranges: Vec<_> = starts
        .iter()
        .enumerate()
        .map(|(i, &start)| start..starts.get(i + 1).copied().unwrap_or(threaded.len()))
        .collect();
    for (i, range) in ranges.iter().enumerate() {
        for entry in &threaded[range.clone()] {
            let row = &entry.row;
            for id in std::iter::once(&row.msgid)
                .chain(row.refs.iter())
                .chain(row.in_reply.iter())
            {
                let key = (row.account.as_str(), id.as_str());
                if let Some(&other) = referenced.get(&key) {
                    let left = root_of(&mut parents, i);
                    let right = root_of(&mut parents, other);
                    parents[left] = right;
                } else {
                    referenced.insert(key, i);
                }
            }
        }
    }
    let mut groups: HashMap<usize, Vec<std::ops::Range<usize>>> = HashMap::new();
    for (i, range) in ranges.into_iter().enumerate() {
        groups
            .entry(root_of(&mut parents, i))
            .or_default()
            .push(range);
    }
    if groups.len() == starts.len() {
        return threaded;
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_cached_key(|group| {
        let latest = group
            .iter()
            .flat_map(|range| &threaded[range.clone()])
            .map(|row| row.row.date)
            .max()
            .unwrap_or_default();
        (std::cmp::Reverse(latest), group[0].start)
    });
    for group in &mut groups {
        group.sort_by_key(|range| (threaded[range.start].row.date, range.start));
    }
    let mut result = Vec::with_capacity(threaded.len());
    let mut threaded: Vec<_> = threaded.into_iter().map(Some).collect();
    for group in groups {
        for (i, range) in group.into_iter().enumerate() {
            result.extend(threaded[range].iter_mut().map(|entry| {
                let mut row = entry
                    .take()
                    .expect("each thread belongs to one conversation");
                if i > 0 {
                    row.depth = row.depth.saturating_add(1);
                }
                row
            }));
        }
    }
    result
}

fn root_of(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        parents[index] = parents[parents[index]];
        index = parents[index];
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, folder: &str, date: i64, parent: Option<&str>) -> MessageRow {
        MessageRow {
            msgid: id.into(),
            account: "work".into(),
            folder: folder.into(),
            path: format!("/{folder}/{id}").into(),
            date,
            from_addr: None,
            subject: Some(id.into()),
            in_reply: parent.map(str::to_owned),
            refs: parent.into_iter().map(str::to_owned).collect(),
            flags: "S".into(),
        }
    }

    #[test]
    fn inbox_waiting_and_active_are_conversation_projections() {
        let rows = vec![
            row("incoming", "INBOX", 1, None),
            row("reply", "Sent", 2, Some("incoming")),
            row("reply", "Archive", 2, Some("incoming")),
            row("sent-only", "Sent", 3, None),
            row("answered", "Sent", 4, None),
            row("answer", "Archive", 5, Some("answered")),
        ];
        let inbox = project(rows.clone(), Some("INBOX"));
        assert_eq!(
            inbox
                .rows
                .iter()
                .map(|row| (&*row.row.msgid, &*row.row.folder, row.depth))
                .collect::<Vec<_>>(),
            [("incoming", "INBOX", 0), ("reply", "Sent", 1)]
        );
        let waiting = project(rows.clone(), Some(WAITING));
        assert_eq!(
            waiting
                .rows
                .iter()
                .map(|row| row.row.msgid.as_str())
                .collect::<Vec<_>>(),
            ["sent-only", "incoming", "reply"]
        );
        assert_eq!(waiting.stats[0].total, 2);
        assert_eq!(waiting.waiting.len(), 3);
        assert!(
            !waiting
                .waiting
                .contains(&("work".into(), "answered".into()))
        );
        let active = project(rows, Some(ACTIVE));
        assert_eq!(active.stats[1].total, 2);
        assert_eq!(active.rows.len(), 3);
    }
    #[test]
    fn waiting_uses_known_replies_and_shared_missing_references() {
        let mut sent = row("sent", "Sent", 20, Some("missing"));
        sent.refs = vec!["missing".into()];
        let mut received = row("received", "INBOX", 21, Some("missing"));
        received.refs = vec!["missing".into()];
        let result = project(vec![sent, received], Some("INBOX"));
        assert_eq!(result.rows.len(), 2);
        assert!(result.waiting.is_empty());
        let tied = project(
            vec![
                row("a-received", "INBOX", 20, Some("missing")),
                row("z-sent", "Sent", 20, Some("missing")),
            ],
            Some(WAITING),
        );
        assert!(tied.rows.is_empty());
        let skew = project(
            vec![
                row("sent", "Sent", 20, None),
                row("reply", "INBOX", 10, Some("sent")),
            ],
            Some(WAITING),
        );
        assert!(skew.rows.is_empty());
    }
}
