//! Conversations: which cached mails belong together.
//!
//! Mails are linked by what their headers say (`Message-ID`, `References`, `In-Reply-To`): a
//! mail joins the conversation of every id it names that is known, whatever its subject, and
//! in whatever order the mails arrive (`thread_refs` remembers the ids of mails that are not
//! cached, so a reply chain holds together around a missing middle message). Exchange's own
//! conversation id counts as one more such id.
//!
//! The subject alone never makes a conversation: monthly "Rechnung" mails of different
//! senders are different matters. It is only a fallback for a reply that names no other mail
//! (headers stripped by a ticket system, a copy kept locally, a cache older than the stored
//! headers): such a mail joins the latest mail with the same subject (without Re:/AW:/Fwd:)
//! if it is itself a reply or forward by its subject, shares a correspondent with that mail
//! and came at most [`SUBJECT_WINDOW_DAYS`] after it.
//!
//! Every mail has a row in `message_threads`; the conversation is its `thread_id`.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::model::{subject_thread_key, Message};
use crate::store::MailStore;

/// How long after a mail a reply without reference headers still joins it by subject.
pub const SUBJECT_WINDOW_DAYS: i64 = 30;
/// Clocks differ: a reply may carry a time slightly before the mail it answers.
const CLOCK_SKEW_SECS: i64 = 3600;
/// Mails with the same subject looked at for one reply (newest first).
const SUBJECT_CANDIDATES: usize = 50;

/// A reply by its subject without reference headers …
const REPLY_WAITING: i64 = 1;
/// … that has found the mail it answers.
const REPLY_JOINED: i64 = 2;

pub(crate) const SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS message_threads (
        message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
        account_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        subject_key TEXT NOT NULL DEFAULT '',
        received_ts INTEGER NOT NULL DEFAULT 0,
        reply_state INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_message_threads_thread ON message_threads(thread_id);
    CREATE INDEX IF NOT EXISTS idx_message_threads_subject
        ON message_threads(account_id, subject_key, received_ts) WHERE subject_key != '';
    CREATE INDEX IF NOT EXISTS idx_message_threads_waiting
        ON message_threads(account_id, subject_key, received_ts) WHERE reply_state = 1;
    CREATE TABLE IF NOT EXISTS thread_refs (
        account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        ref_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        PRIMARY KEY (account_id, ref_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS idx_thread_refs_thread ON thread_refs(thread_id);
"#;

/// What a mail's headers say about its conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadLinks {
    /// `Message-ID` without angle brackets (empty if the mail has none).
    pub message_id: String,
    /// `References` and `In-Reply-To`, space separated, without brackets.
    pub references: String,
    /// The server's own conversation id (Microsoft Graph `conversationId`).
    pub conversation: Option<String>,
}

/// What threading needs to know about a mail.
struct Mail {
    account_id: String,
    subject: String,
    received_ts: i64,
    people: HashSet<String>,
}

fn load_mail(conn: &Connection, message_id: &str) -> Result<Option<Mail>> {
    let row: Option<(String, String, String, String, String, String)> = conn
        .prepare_cached(
            "SELECT m.account_id, m.subject, m.received_at, m.sender_email, m.recipients_json,
                    a.email
             FROM messages m JOIN accounts a ON a.id = m.account_id WHERE m.id = ?1",
        )?
        .query_row(params![message_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()?;
    Ok(row.map(
        |(account_id, subject, received_at, sender, recipients_json, own_address)| Mail {
            account_id,
            subject,
            received_ts: chrono::DateTime::parse_from_rfc3339(&received_at)
                .map(|d| d.timestamp())
                .unwrap_or(0),
            people: correspondents(&sender, &recipients_json, &own_address),
        },
    ))
}

/// The addresses a mail involves besides the account's own (lowercased): who wrote it and
/// whom it went to.
fn correspondents(sender: &str, recipients_json: &str, own_address: &str) -> HashSet<String> {
    let own = bare_address(own_address);
    let recipients: Vec<String> = serde_json::from_str(recipients_json).unwrap_or_default();
    std::iter::once(sender)
        .chain(recipients.iter().map(String::as_str))
        .map(bare_address)
        .filter(|a| !a.is_empty() && *a != own)
        .collect()
}

/// `a@b.de` from "Name <A@b.de>" or "a@b.de".
fn bare_address(raw: &str) -> String {
    let raw = raw.trim();
    let addr = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(open), Some(close)) if open < close => &raw[open + 1..close],
        _ => raw,
    };
    addr.trim().to_lowercase()
}

/// Two mails are between the same people if they share a correspondent, or if both involve
/// nobody but the account itself.
fn people_overlap(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    (a.is_empty() && b.is_empty()) || a.iter().any(|p| b.contains(p))
}

/// The ids a mail is known by and refers to: its references, its own id, the server's
/// conversation id. A conversation id holds a blank, which no `Message-ID` stored here can.
fn link_ids(links: &ThreadLinks) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in links
        .references
        .split_whitespace()
        .chain(std::iter::once(links.message_id.trim()))
    {
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
    if let Some(conv) = links
        .conversation
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        ids.push(format!("conversation {conv}"));
    }
    ids
}

fn stored_links(conn: &Connection, message_id: &str) -> Result<ThreadLinks> {
    Ok(conn
        .prepare_cached(
            "SELECT rfc_message_id, refs, conversation_key FROM message_thread_headers
             WHERE message_id = ?1",
        )?
        .query_row(params![message_id], |r| {
            Ok(ThreadLinks {
                message_id: r.get(0)?,
                references: r.get(1)?,
                conversation: r.get(2)?,
            })
        })
        .optional()?
        .unwrap_or_default())
}

pub(crate) fn store_links(conn: &Connection, message_id: &str, links: &ThreadLinks) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO message_thread_headers (message_id, rfc_message_id, refs, conversation_key)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(message_id) DO UPDATE SET
             rfc_message_id = excluded.rfc_message_id,
             refs = excluded.refs,
             conversation_key = COALESCE(excluded.conversation_key, conversation_key)",
    )?
    .execute(params![
        message_id,
        links.message_id.trim(),
        links.references.trim(),
        links.conversation,
    ])?;
    Ok(())
}

fn thread_of(conn: &Connection, message_id: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT thread_id FROM message_threads WHERE message_id = ?1")?
        .query_row(params![message_id], |r| r.get(0))
        .optional()?)
}

/// Makes the conversations `from` and `into` one.
fn merge(conn: &Connection, from: &str, into: &str) -> Result<()> {
    if from == into {
        return Ok(());
    }
    conn.prepare_cached("UPDATE message_threads SET thread_id = ?2 WHERE thread_id = ?1")?
        .execute(params![from, into])?;
    conn.prepare_cached("UPDATE thread_refs SET thread_id = ?2 WHERE thread_id = ?1")?
        .execute(params![from, into])?;
    Ok(())
}

fn people_of(conn: &Connection, message_id: &str) -> Result<HashSet<String>> {
    Ok(load_mail(conn, message_id)?
        .map(|m| m.people)
        .unwrap_or_default())
}

/// The conversation of the latest mail with the subject `key` that `mail`, a reply without
/// reference headers, can be the answer to.
fn subject_parent(
    conn: &Connection,
    message_id: &str,
    mail: &Mail,
    key: &str,
) -> Result<Option<String>> {
    let candidates: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT message_id, thread_id FROM message_threads
             WHERE account_id = ?1 AND subject_key = ?2 AND subject_key != ''
               AND received_ts BETWEEN ?3 AND ?4 AND message_id != ?5
             ORDER BY received_ts DESC LIMIT ?6",
        )?
        .query_map(
            params![
                mail.account_id,
                key,
                mail.received_ts - SUBJECT_WINDOW_DAYS * 86_400,
                mail.received_ts + CLOCK_SKEW_SECS,
                message_id,
                SUBJECT_CANDIDATES as i64,
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<std::result::Result<_, _>>()?;
    for (candidate, thread) in candidates {
        if people_overlap(&mail.people, &people_of(conn, &candidate)?) {
            return Ok(Some(thread));
        }
    }
    Ok(None)
}

/// Replies without reference headers that came after `mail`, have its subject and have not
/// found their conversation yet: `mail` (synced after them) is what they were waiting for.
fn adopt_waiting_replies(
    conn: &Connection,
    message_id: &str,
    mail: &Mail,
    key: &str,
    thread: &str,
) -> Result<()> {
    let waiting: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT message_id, thread_id FROM message_threads
             WHERE account_id = ?1 AND subject_key = ?2 AND reply_state = 1
               AND received_ts BETWEEN ?3 AND ?4 AND message_id != ?5",
        )?
        .query_map(
            params![
                mail.account_id,
                key,
                mail.received_ts - CLOCK_SKEW_SECS,
                mail.received_ts + SUBJECT_WINDOW_DAYS * 86_400,
                message_id,
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<std::result::Result<_, _>>()?;
    for (reply, reply_thread) in waiting {
        if !people_overlap(&mail.people, &people_of(conn, &reply)?) {
            continue;
        }
        merge(conn, &reply_thread, thread)?;
        conn.prepare_cached("UPDATE message_threads SET reply_state = ?2 WHERE message_id = ?1")?
            .execute(params![reply, REPLY_JOINED])?;
    }
    Ok(())
}

/// Puts the mail into its conversation, from the links stored for it. Called for a new mail,
/// and again when its headers become known later: then the conversations they name are
/// joined with the one it is in.
pub(crate) fn assign(conn: &Connection, message_id: &str) -> Result<()> {
    let Some(mail) = load_mail(conn, message_id)? else {
        return Ok(());
    };
    let links = stored_links(conn, message_id)?;
    let ids = link_ids(&links);
    let before = thread_of(conn, message_id)?;
    let first_time = before.is_none();

    // Every conversation one of the ids belongs to is this mail's: make them one.
    let mut thread = before;
    for id in &ids {
        let known: Option<String> = conn
            .prepare_cached(
                "SELECT thread_id FROM thread_refs WHERE account_id = ?1 AND ref_id = ?2",
            )?
            .query_row(params![mail.account_id, id], |r| r.get(0))
            .optional()?;
        match (&thread, known) {
            (None, Some(t)) => thread = Some(t),
            (Some(cur), Some(t)) => merge(conn, &t, cur)?,
            (_, None) => {}
        }
    }

    let (key, is_reply) = subject_thread_key(&mail.subject);
    let names_no_other_mail = links.references.trim().is_empty() && links.conversation.is_none();
    let mut reply_state = 0;
    if first_time && is_reply && names_no_other_mail && !key.is_empty() {
        reply_state = REPLY_WAITING;
        if let Some(parent) = subject_parent(conn, message_id, &mail, &key)? {
            reply_state = REPLY_JOINED;
            if let Some(cur) = &thread {
                merge(conn, cur, &parent)?;
            }
            thread = Some(parent);
        }
    }

    // A new conversation gets an id of its own, not the mail's: a mail id can come back for
    // another mail (IMAP UIDs after a UIDVALIDITY change).
    let thread = thread.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    if first_time {
        conn.prepare_cached(
            "INSERT INTO message_threads
                 (message_id, account_id, thread_id, subject_key, received_ts, reply_state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            message_id,
            mail.account_id,
            thread,
            key,
            mail.received_ts,
            reply_state
        ])?;
    }
    for id in &ids {
        conn.prepare_cached(
            "INSERT INTO thread_refs (account_id, ref_id, thread_id) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, ref_id) DO UPDATE SET thread_id = excluded.thread_id",
        )?
        .execute(params![mail.account_id, id, thread])?;
    }
    if first_time && !key.is_empty() {
        adopt_waiting_replies(conn, message_id, &mail, &key, &thread)?;
    }
    Ok(())
}

/// Puts `message_id` into the conversation of `other` (our own reply, kept locally, to the
/// mail it answers).
pub(crate) fn join(conn: &Connection, message_id: &str, other: &str) -> Result<()> {
    let row = |id: &str| -> Result<Option<(String, String)>> {
        Ok(conn
            .prepare_cached(
                "SELECT account_id, thread_id FROM message_threads WHERE message_id = ?1",
            )?
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    };
    if let (Some((own_account, own)), Some((account, target))) = (row(message_id)?, row(other)?) {
        if own_account == account {
            merge(conn, &own, &target)?;
        }
    }
    Ok(())
}

/// Works out every conversation anew, oldest mail first. Mails, flags and everything else
/// stay as they are; only `message_threads` and `thread_refs` are rewritten.
pub(crate) fn rebuild(conn: &Connection) -> Result<()> {
    conn.execute_batch("DELETE FROM message_threads; DELETE FROM thread_refs;")?;

    // Headers stored before `In-Reply-To` was read: where the raw header block is cached and
    // no reference is known, read it again.
    let reread: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT m.id, m.raw_headers FROM messages m
             LEFT JOIN message_thread_headers h ON h.message_id = m.id
             WHERE (h.refs IS NULL OR h.refs = '') AND m.raw_headers LIKE '%In-Reply-To:%'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (id, raw) in reread {
        if let Some((message_id, references)) = crate::mime::parse_thread_headers(raw.as_bytes()) {
            if !references.is_empty() {
                store_links(
                    conn,
                    &id,
                    &ThreadLinks {
                        message_id,
                        references,
                        conversation: None,
                    },
                )?;
            }
        }
    }

    let ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM messages ORDER BY received_at ASC, id ASC")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for id in &ids {
        assign(conn, id)?;
    }
    Ok(())
}

impl MailStore {
    /// Stores the `Message-ID` (and `References`, space separated, without brackets) of a
    /// mail that is already cached, and links its conversation by them.
    pub fn set_thread_headers(
        &self,
        message_id: &str,
        rfc_message_id: &str,
        refs: &str,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        store_links(
            &tx,
            message_id,
            &ThreadLinks {
                message_id: rfc_message_id.to_string(),
                references: refs.to_string(),
                conversation: None,
            },
        )?;
        assign(&tx, message_id)?;
        tx.commit()?;
        Ok(())
    }

    /// `(Message-ID, References)` of a stored mail, if known. A mail that is not stored can be
    /// named by its Message-ID in angle brackets (see [`Self::saved_draft`]).
    pub fn thread_headers(&self, message_id: &str) -> Result<Option<(String, String)>> {
        if let Some(rfc_id) = crate::drafts::rfc_id(message_id) {
            return Ok(Some((rfc_id.to_string(), String::new())));
        }
        Ok(self
            .conn
            .query_row(
                "SELECT rfc_message_id, refs FROM message_thread_headers
                 WHERE message_id = ?1 AND rfc_message_id != ''",
                params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// The other mails of `message_id`'s conversation (oldest first, at most `limit`, the most
    /// recent ones). Trash and junk are left out.
    pub fn conversation_of(&self, message_id: &str, limit: usize) -> Result<Vec<Message>> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT m.id FROM message_threads own
                 JOIN message_threads t ON t.thread_id = own.thread_id
                 JOIN messages m ON m.id = t.message_id
                 JOIN folders f ON f.id = m.folder_id
                 WHERE own.message_id = ?1 AND m.id != ?1 AND f.role NOT IN ('trash', 'spam')
                 ORDER BY m.received_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![message_id, limit as i64], |r| r.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids.iter().rev() {
            if let Some(msg) = self.get_message(id)? {
                out.push(msg);
            }
        }
        Ok(out)
    }

    /// The conversation each of `ids` belongs to (message id → conversation id). Mails with
    /// the same conversation id belong together; the id itself means nothing.
    pub fn thread_roots(&self, ids: &[&str]) -> Result<HashMap<String, String>> {
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT message_id, thread_id FROM message_threads
                 WHERE message_id IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, thread) = row?;
                out.insert(id, thread);
            }
        }
        Ok(out)
    }

    /// Works out all conversations anew (see [`rebuild`]); the one-time migration does this.
    pub fn rebuild_threads(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        rebuild(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Account, Folder, FolderRole, ProtocolKind};
    use chrono::{DateTime, Duration, Utc};

    const ME: &str = "me@example.org";

    fn store() -> MailStore {
        let store = MailStore::open_in_memory().unwrap();
        add_account(&store, "a", ME);
        store
    }

    fn add_account(store: &MailStore, id: &str, email: &str) {
        store
            .upsert_account(&Account {
                id: id.into(),
                name: "Me".into(),
                email: email.into(),
                protocol: ProtocolKind::Imap,
                host: "imap.example.org".into(),
                enabled: true,
            })
            .unwrap();
        for (suffix, role) in [
            ("inbox", FolderRole::Inbox),
            ("sent", FolderRole::Sent),
            ("trash", FolderRole::Trash),
        ] {
            store
                .upsert_folder(&Folder {
                    id: format!("{id}:{suffix}"),
                    account_id: id.into(),
                    name: suffix.into(),
                    remote_name: suffix.into(),
                    role,
                    unread_count: 0,
                })
                .unwrap();
        }
    }

    fn day(n: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-01T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::days(n)
    }

    /// A received mail of account `a`: `from` → me.
    fn mail(id: &str, from: &str, subject: &str, at: DateTime<Utc>) -> Message {
        Message {
            id: id.into(),
            account_id: "a".into(),
            account_protocol: ProtocolKind::Imap,
            folder_id: "a:inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: id.into(),
            sender_name: from.into(),
            sender_email: from.into(),
            recipients: vec![ME.into()],
            subject: subject.into(),
            snippet: String::new(),
            body_text: "text".into(),
            body_html: None,
            received_at: at,
            unread: true,
            flagged: false,
            attachments: Vec::new(),
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        }
    }

    fn links(message_id: &str, references: &str) -> ThreadLinks {
        ThreadLinks {
            message_id: message_id.into(),
            references: references.into(),
            conversation: None,
        }
    }

    fn put(store: &MailStore, msg: &Message, l: Option<ThreadLinks>) {
        store.upsert_message_linked(msg, l.as_ref()).unwrap();
    }

    fn thread(store: &MailStore, id: &str) -> String {
        store.thread_roots(&[id]).unwrap().remove(id).unwrap()
    }

    fn together(store: &MailStore, ids: &[&str]) -> bool {
        let first = thread(store, ids[0]);
        ids.iter().all(|id| thread(store, id) == first)
    }

    fn conversation(store: &MailStore, id: &str) -> Vec<String> {
        store
            .conversation_of(id, 30)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    #[test]
    fn invoices_with_the_same_subject_are_separate_conversations() {
        let store = store();
        // Two shops, every month, the same subject; with and without a Message-ID.
        let mut ids = Vec::new();
        for month in 0..3 {
            for (shop, subject) in [
                ("billing@shop-one.example", "Rechnung"),
                ("rechnung@shop-two.example", "Rechnung"),
                ("billing@shop-one.example", "Your invoice"),
            ] {
                let id = format!("m{}", ids.len());
                let at = day(month * 30);
                let l = (shop.starts_with("billing")).then(|| links(&format!("{id}@{shop}"), ""));
                put(&store, &mail(&id, shop, subject, at), l);
                ids.push(id);
            }
        }
        let threads: HashSet<String> = ids.iter().map(|id| thread(&store, id)).collect();
        assert_eq!(threads.len(), ids.len(), "nine mails, nine conversations");
        for id in &ids {
            assert!(conversation(&store, id).is_empty(), "{id}");
        }

        // A reply that names no mail joins the invoice of its own sender, not the other shop's
        // and not last month's.
        put(
            &store,
            &mail("re", "rechnung@shop-two.example", "AW: Rechnung", day(61)),
            None,
        );
        assert_eq!(conversation(&store, "re"), vec!["m7"]);
        assert_eq!(conversation(&store, "m6"), Vec::<String>::new());
        assert_eq!(conversation(&store, "m4"), Vec::<String>::new());
    }

    #[test]
    fn a_reply_chain_holds_together_around_a_missing_message() {
        // a ← b ← c ← d; b is never cached (deleted, or in a folder that is not synced).
        let a = (
            mail("a", "anna@example.com", "Angebot", day(0)),
            links("a@x", ""),
        );
        let c = (
            mail("c", "anna@example.com", "Ganz anderer Betreff", day(2)),
            links("c@x", "a@x b@x"),
        );
        // Only In-Reply-To, as some clients send it: names just the missing mail.
        let d = (
            mail("d", "bob@example.net", "Nochmal anders", day(3)),
            links("d@x", "c@x"),
        );
        let e = (
            mail("e", "bob@example.net", "Zu b", day(4)),
            links("e@x", "b@x"),
        );
        let other = (
            mail("o", "anna@example.com", "Angebot", day(1)),
            links("o@x", ""),
        );
        let all = [&a, &c, &d, &e, &other];
        // Whatever order the sync brings them in.
        for order in [
            [0, 1, 2, 3, 4],
            [4, 3, 2, 1, 0],
            [2, 0, 4, 3, 1],
            [3, 2, 1, 4, 0],
        ] {
            let store = store();
            for i in order {
                put(&store, &all[i].0, Some(all[i].1.clone()));
            }
            assert!(together(&store, &["a", "c", "d", "e"]), "{order:?}");
            assert_ne!(thread(&store, "o"), thread(&store, "a"), "{order:?}");
            assert_eq!(conversation(&store, "c"), vec!["a", "d", "e"], "{order:?}");
        }

        // Two halves that only the missing mail connects become one once it shows up.
        let store = store();
        put(&store, &a.0, Some(a.1.clone()));
        put(&store, &e.0, Some(e.1.clone()));
        assert!(!together(&store, &["a", "e"]));
        put(
            &store,
            &mail("b", "me@example.org", "AW: Angebot", day(1)),
            Some(links("b@x", "a@x")),
        );
        assert!(together(&store, &["a", "b", "e"]));
    }

    #[test]
    fn a_reply_with_a_changed_subject_stays_and_a_new_mail_with_the_old_subject_does_not_join() {
        let store = store();
        put(
            &store,
            &mail("q", "anna@example.com", "Frage zum Vertrag", day(0)),
            Some(links("q@x", "")),
        );
        put(
            &store,
            &mail(
                "r",
                "anna@example.com",
                "Termin am Dienstag (war: Frage zum Vertrag)",
                day(1),
            ),
            Some(links("r@x", "q@x")),
        );
        // Same subject, same sender, a day later, but a new mail by its headers and subject.
        put(
            &store,
            &mail("n", "anna@example.com", "Frage zum Vertrag", day(2)),
            Some(links("n@x", "")),
        );
        // A reply by its subject that does name a mail: the headers decide, not the subject.
        put(
            &store,
            &mail("x", "anna@example.com", "Re: Frage zum Vertrag", day(3)),
            Some(links("x@x", "unknown@elsewhere")),
        );
        assert!(together(&store, &["q", "r"]));
        assert_ne!(thread(&store, "n"), thread(&store, "q"));
        assert_ne!(thread(&store, "x"), thread(&store, "q"));
        assert_ne!(thread(&store, "x"), thread(&store, "n"));
    }

    #[test]
    fn the_subject_fallback_needs_a_reply_the_same_people_and_a_recent_mail() {
        let store = store();
        put(
            &store,
            &mail("o", "anna@example.com", "Angebot Q1", day(0)),
            None,
        );
        // In time, same person, a reply: joins.
        put(
            &store,
            &mail("r1", "anna@example.com", "AW: Angebot Q1", day(29)),
            None,
        );
        // Another person with the same subject.
        put(
            &store,
            &mail("r2", "carl@example.net", "AW: Angebot Q1", day(3)),
            None,
        );
        // Not a reply.
        put(
            &store,
            &mail("r3", "anna@example.com", "Angebot Q1", day(4)),
            None,
        );
        assert_eq!(conversation(&store, "o"), vec!["r1"]);
        assert!(conversation(&store, "r2").is_empty());
        assert!(conversation(&store, "r3").is_empty());

        // Too late: more than the window after the latest mail with that subject.
        let store2 = self::store();
        put(
            &store2,
            &mail("o", "anna@example.com", "Angebot Q1", day(0)),
            None,
        );
        put(
            &store2,
            &mail(
                "late",
                "anna@example.com",
                "AW: Angebot Q1",
                day(SUBJECT_WINDOW_DAYS + 1),
            ),
            None,
        );
        assert!(conversation(&store2, "late").is_empty());

        // Short and missing subjects never group.
        put(
            &store2,
            &mail("h1", "anna@example.com", "Hi", day(40)),
            None,
        );
        put(
            &store2,
            &mail("h2", "anna@example.com", "Re: Hi", day(41)),
            None,
        );
        put(
            &store2,
            &mail("n1", "anna@example.com", "(Kein Betreff)", day(40)),
            None,
        );
        put(
            &store2,
            &mail("n2", "anna@example.com", "AW: (Kein Betreff)", day(41)),
            None,
        );
        assert!(conversation(&store2, "h2").is_empty());
        assert!(conversation(&store2, "n2").is_empty());

        // Our own answer in "Gesendet" (to Anna) belongs to her mail, the one to Carl does not.
        let mut sent = mail("s1", ME, "AW: Angebot Q1", day(1));
        sent.folder_id = "a:sent".into();
        sent.recipients = vec!["Anna <Anna@Example.com>".into()];
        put(&store, &sent, None);
        assert!(together(&store, &["o", "s1"]));
        let mut to_carl = mail("s2", ME, "WG: Angebot Q1", day(3));
        to_carl.folder_id = "a:sent".into();
        to_carl.recipients = vec!["carl@example.net".into()];
        put(&store, &to_carl, None);
        assert!(together(&store, &["r2", "s2"]));
        assert_ne!(thread(&store, "s2"), thread(&store, "o"));
    }

    #[test]
    fn a_reply_synced_before_the_mail_it_answers_is_picked_up() {
        let store = store();
        // Newest first, as a first sync brings them.
        put(
            &store,
            &mail("r", "anna@example.com", "Re: Reiseplanung", day(5)),
            None,
        );
        assert!(conversation(&store, "r").is_empty());
        put(
            &store,
            &mail("o", "anna@example.com", "Reiseplanung", day(2)),
            None,
        );
        assert_eq!(conversation(&store, "o"), vec!["r"]);
        // It was waiting for one mail, not for every older one with that subject.
        put(
            &store,
            &mail("older", "anna@example.com", "Reiseplanung", day(1)),
            None,
        );
        assert!(conversation(&store, "older").is_empty());
    }

    #[test]
    fn accounts_copies_and_the_trash() {
        let store = store();
        add_account(&store, "b", "other@example.org");
        put(
            &store,
            &mail("a1", "anna@example.com", "Projekt", day(0)),
            Some(links("p@x", "")),
        );
        // The same mail in a second folder is the same conversation.
        let mut copy = mail("a2", "anna@example.com", "Projekt", day(0));
        copy.folder_id = "a:trash".into();
        put(&store, &copy, Some(links("p@x", "")));
        assert!(together(&store, &["a1", "a2"]));
        assert!(conversation(&store, "a1").is_empty(), "trash is left out");
        assert_eq!(conversation(&store, "a2"), vec!["a1"]);

        // The same ids in another account are another mailbox's business.
        let mut foreign = mail("b1", "anna@example.com", "Re: Projekt", day(1));
        foreign.account_id = "b".into();
        foreign.folder_id = "b:inbox".into();
        put(&store, &foreign, Some(links("p2@x", "p@x")));
        assert_ne!(thread(&store, "b1"), thread(&store, "a1"));
        let mut foreign_reply = mail("b2", "anna@example.com", "Re: Projekt", day(2));
        foreign_reply.account_id = "b".into();
        foreign_reply.folder_id = "b:inbox".into();
        put(&store, &foreign_reply, None);
        assert!(together(&store, &["b1", "b2"]));
        assert_ne!(thread(&store, "b2"), thread(&store, "a1"));
    }

    #[test]
    fn exchange_conversation_ids_link_and_replace_the_subject_rule() {
        let store = store();
        let conv = |key: &str, message_id: &str| ThreadLinks {
            message_id: message_id.into(),
            references: String::new(),
            conversation: Some(key.into()),
        };
        put(
            &store,
            &mail("g1", "anna@example.com", "Budget", day(0)),
            Some(conv("AAQk-1", "g1@x")),
        );
        put(
            &store,
            &mail("g2", "anna@example.com", "Ganz anders", day(1)),
            Some(conv("AAQk-1", "g2@x")),
        );
        // Exchange says it is another conversation: the subject is not asked.
        put(
            &store,
            &mail("g3", "anna@example.com", "AW: Budget", day(2)),
            Some(conv("AAQk-2", "g3@x")),
        );
        assert!(together(&store, &["g1", "g2"]));
        assert_ne!(thread(&store, "g3"), thread(&store, "g1"));
        // Only real Message-IDs are handed out for replies.
        assert_eq!(
            store.thread_headers("g1").unwrap(),
            Some(("g1@x".into(), String::new()))
        );
    }

    #[test]
    fn a_reused_mail_id_does_not_inherit_a_conversation() {
        let store = store();
        put(
            &store,
            &mail("a:inbox:5", "anna@example.com", "Alt", day(0)),
            Some(links("old@x", "")),
        );
        put(
            &store,
            &mail("reply", "anna@example.com", "Re: Alt", day(1)),
            Some(links("old2@x", "old@x")),
        );
        assert!(together(&store, &["a:inbox:5", "reply"]));
        // UIDVALIDITY changed: the folder is dropped, UID 5 now names another mail.
        store.delete_message("a:inbox:5").unwrap();
        put(
            &store,
            &mail("a:inbox:5", "carl@example.net", "Neu", day(2)),
            Some(links("new@y", "")),
        );
        assert_ne!(thread(&store, "a:inbox:5"), thread(&store, "reply"));
    }

    #[test]
    fn headers_that_arrive_later_join_the_conversations_they_name() {
        let store = store();
        put(
            &store,
            &mail("o", "anna@example.com", "Umzug", day(0)),
            None,
        );
        put(
            &store,
            &mail("r", "bob@example.net", "Kartons", day(1)),
            Some(links("r@x", "o@x")),
        );
        assert!(!together(&store, &["o", "r"]));
        // Fetched for a reply to a mail cached before headers were stored.
        store.set_thread_headers("o", "o@x", "").unwrap();
        assert!(together(&store, &["o", "r"]));
        assert_eq!(
            store.thread_headers("o").unwrap(),
            Some(("o@x".into(), String::new()))
        );
    }

    #[test]
    fn a_rebuild_gives_the_same_conversations_and_touches_nothing_else() {
        let store = store();
        put(
            &store,
            &mail("a", "anna@example.com", "Angebot", day(0)),
            Some(links("a@x", "")),
        );
        put(
            &store,
            &mail("c", "anna@example.com", "Re: Angebot", day(2)),
            Some(links("c@x", "a@x b@x")),
        );
        put(
            &store,
            &mail("f", "anna@example.com", "AW: Angebot", day(3)),
            None,
        );
        put(
            &store,
            &mail("i1", "billing@shop-one.example", "Rechnung", day(0)),
            None,
        );
        put(
            &store,
            &mail("i2", "rechnung@shop-two.example", "Rechnung", day(1)),
            None,
        );
        store.set_flagged("c", true).unwrap();
        store.set_unread("a", false).unwrap();
        let groups = |store: &MailStore| {
            let ids = ["a", "c", "f", "i1", "i2"];
            let roots = store.thread_roots(&ids).unwrap();
            ids.map(|x| ids.map(|y| roots[x] == roots[y]))
        };
        let before = groups(&store);
        assert!(together(&store, &["a", "c", "f"]));
        assert_ne!(thread(&store, "i1"), thread(&store, "i2"));

        store.rebuild_threads().unwrap();
        assert_eq!(groups(&store), before);
        let c = store.get_message("c").unwrap().unwrap();
        assert!(c.flagged && c.unread);
        assert!(!store.get_message("a").unwrap().unwrap().unread);
        assert_eq!(
            store.thread_headers("c").unwrap(),
            Some(("c@x".into(), "a@x b@x".into()))
        );
    }
}
