use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use crate::error::{CoreError, Result};
use crate::mime::sanitize_filename;
use crate::model::{
    Account, Attachment, CalendarEvent, Contact, ContactSource, EventResponseStatus, Folder,
    FolderRole, FolderSelection, ListFilter, MailboxCounts, MeetingInvite, Message, OutboxItem,
    OutboxKind, OutgoingDraft, ProtocolKind,
};
use crate::threads::ThreadLinks;

/// Rows the mail list shows before "Ältere laden" is used.
pub const DEFAULT_LIST_LIMIT: usize = 250;

/// Accounts that versions before cache version 3 wrote into an empty cache as demo data.
const LEGACY_DEMO_ACCOUNT_IDS: &[&str] = &["acc-m365", "acc-imap", "acc-ews"];

/// Indexes for the queries behind every refresh of the window (see `init_schema`). The partial
/// ones only apply to queries that spell their condition out (`unread = 1`, not a parameter).
const PERF_INDEXES: &[&str] = &[
    // Unified lists: newest first across folders, filtered without touching the rows.
    "CREATE INDEX IF NOT EXISTS idx_messages_time
        ON messages(received_at DESC, folder_id, account_id, unread, flagged)",
    // Unread counters per folder and account, and the "unread" filter.
    "CREATE INDEX IF NOT EXISTS idx_messages_unread
        ON messages(folder_id, received_at DESC, account_id) WHERE unread = 1",
    "CREATE INDEX IF NOT EXISTS idx_messages_flagged
        ON messages(received_at DESC, folder_id) WHERE flagged = 1",
    // The mails rules have not seen yet: normally none, found without a table scan.
    "CREATE INDEX IF NOT EXISTS idx_messages_rules_unchecked
        ON messages(id) WHERE rules_checked = 0",
    // Mails whose attachments are still to be loaded: normally none.
    "CREATE INDEX IF NOT EXISTS idx_messages_attachments_missing
        ON messages(folder_id) WHERE attachment_failures > 0",
    // Read and flagged states the server does not have yet: normally none.
    "CREATE INDEX IF NOT EXISTS idx_messages_flags_unsent
        ON messages(account_id) WHERE unsent_unread IS NOT NULL OR unsent_flagged IS NOT NULL",
];

const SQL_LIST_FOLDERS: &str = r#"
    SELECT f.id, f.account_id, f.name, f.remote_name, f.role,
           (SELECT COUNT(*) FROM messages m WHERE m.folder_id = f.id AND m.unread = 1)
    FROM folders f
    ORDER BY f.account_id, f.name
"#;

// CROSS JOIN fixes the join order: the few inbox folders first, then their unread mails from
// the partial index (left to itself the planner walked every message).
const SQL_ACCOUNT_UNREAD_COUNTS: &str = r#"
    SELECT m.account_id, COUNT(*)
    FROM folders f
    CROSS JOIN messages m ON m.folder_id = f.id
    WHERE f.role = 'inbox' AND m.unread = 1
    GROUP BY m.account_id
"#;

const SQL_COUNT_UNREAD_INBOX: &str = "SELECT COUNT(*) FROM messages m JOIN folders f ON f.id = m.folder_id WHERE f.role = 'inbox' AND m.unread = 1";
const SQL_COUNT_FLAGGED: &str = "SELECT COUNT(*) FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.flagged = 1 AND f.role != 'trash'";
const SQL_COUNT_DRAFTS: &str =
    "SELECT COUNT(*) FROM messages m JOIN folders f ON f.id = m.folder_id WHERE f.role = 'drafts'";
const SQL_COUNT_SENT: &str =
    "SELECT COUNT(*) FROM messages m JOIN folders f ON f.id = m.folder_id WHERE f.role = 'sent'";
const SQL_RULES_UNCHECKED: &str = "SELECT id FROM messages WHERE rules_checked = 0";

/// Which folder of account `?1` has the role `?2` if several do: one of the server's
/// (`<account>:…`) before the local stand-in, the one nearest to the top, always the same.
const SQL_FOLDER_OF_ROLE: &str = "WHERE account_id = ?1 AND role = ?2
    ORDER BY substr(id, 1, length(account_id) + 1) != account_id || ':', length(remote_name), id
    LIMIT 1";

pub struct MailStore {
    pub(crate) conn: Connection,
}

/// A calendar or address book as it was last synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavCollection {
    pub url: String,
    /// The server's change tag then (`getctag`, else `sync-token`); empty if it gives none.
    pub ctag: String,
    /// Calendars: the start of the time window its events were last downloaded for in full.
    pub window_from: Option<DateTime<Utc>>,
}

/// What tells whether two contacts are the same when importing: the address, without one the
/// name.
pub fn contact_key(display_name: &str, email: &str) -> String {
    let email = email.trim();
    let key = if email.is_empty() {
        display_name.trim()
    } else {
        email
    };
    key.to_lowercase()
}

/// A read or flagged state the user has set and the server does not have yet (`None`: nothing to
/// send). The mail is named by its place on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagChange {
    pub message_id: String,
    pub folder_id: String,
    pub folder_remote: String,
    pub remote_uid: String,
    pub unread: Option<bool>,
    pub flagged: Option<bool>,
}

/// What an IMAP folder looked like when the flags of its cached mails were last compared
/// with the server (see `ImapBackend`'s folder sync). It belongs to one UIDVALIDITY.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderFlagSync {
    /// `HIGHESTMODSEQ` then (CONDSTORE): changes since are asked for with `CHANGEDSINCE`.
    pub highest_modseq: Option<u64>,
    /// `EXISTS` and `UIDNEXT` then: together they tell whether mails were removed since.
    pub exists: Option<u32>,
    pub uid_next: Option<u32>,
    /// When the flags of all cached mails were last listed (Unix seconds).
    pub flags_synced_at: Option<i64>,
}

/// Find stale attachment directories before querying the cache. Most starts
/// have no outbox copies at all. Never follow links outside the cache.
fn old_dirs(
    base: &Path,
    min_age: std::time::Duration,
    ours: impl Fn(&str) -> bool,
) -> Result<HashSet<String>> {
    let mut candidates = HashSet::new();
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(candidates),
        Err(err) => return Err(err.into()),
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !ours(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= min_age));
        if old_enough {
            candidates.insert(name);
        }
    }
    Ok(candidates)
}

/// `id, account_id, remote_id, display_name, email, phone, company, job_title, notes, source`
fn contact_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Contact> {
    let source: String = row.get(9)?;
    Ok(Contact {
        id: row.get(0)?,
        account_id: row.get(1)?,
        remote_id: row.get(2)?,
        display_name: row.get(3)?,
        email: row.get(4)?,
        phone: row.get(5)?,
        company: row.get(6)?,
        job_title: row.get(7)?,
        notes: row.get(8)?,
        source: ContactSource::from_db_str(&source),
    })
}

impl MailStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        // SQLite's LOWER() folds ASCII only: searching "müller" must find "MÜLLER".
        self.conn.create_scalar_function(
            "vx_fold",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|s| s.to_lowercase())),
        )?;
        self.conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                email TEXT NOT NULL,
                protocol TEXT NOT NULL,
                host TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1
            );

            CREATE TABLE IF NOT EXISTS folders (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                remote_name TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                folder_id TEXT NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
                remote_uid TEXT NOT NULL,
                sender_name TEXT NOT NULL,
                sender_email TEXT NOT NULL,
                recipients_json TEXT NOT NULL,
                subject TEXT NOT NULL,
                snippet TEXT NOT NULL,
                body_text TEXT NOT NULL,
                body_html TEXT,
                html_synced INTEGER NOT NULL DEFAULT 0,
                received_at TEXT NOT NULL,
                unread INTEGER NOT NULL DEFAULT 1,
                flagged INTEGER NOT NULL DEFAULT 0,
                invite_json TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_messages_folder_time
                ON messages(folder_id, received_at DESC);

            CREATE INDEX IF NOT EXISTS idx_messages_account_time
                ON messages(account_id, received_at DESC);

            CREATE INDEX IF NOT EXISTS idx_messages_remote_uid
                ON messages(account_id, folder_id, remote_uid);

            CREATE TABLE IF NOT EXISTS attachments (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                filename TEXT NOT NULL,
                mime_type TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                local_path TEXT
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                message_id UNINDEXED,
                sender_name,
                sender_email,
                subject,
                body_text
            );

            CREATE TABLE IF NOT EXISTS sync_state (
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                folder_id TEXT NOT NULL,
                delta_link TEXT NOT NULL,
                PRIMARY KEY (account_id, folder_id)
            );

            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                remote_id TEXT NOT NULL,
                title TEXT NOT NULL,
                start_at TEXT NOT NULL,
                end_at TEXT NOT NULL,
                location TEXT NOT NULL DEFAULT '',
                organizer_name TEXT NOT NULL DEFAULT '',
                organizer_email TEXT NOT NULL DEFAULT '',
                is_all_day INTEGER NOT NULL DEFAULT 0,
                response_status TEXT NOT NULL DEFAULT 'none',
                body_preview TEXT NOT NULL DEFAULT '',
                meeting_url TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_events_start
                ON events(start_at ASC);

            CREATE TABLE IF NOT EXISTS contacts (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                remote_id TEXT NOT NULL DEFAULT '',
                display_name TEXT NOT NULL,
                email TEXT NOT NULL,
                phone TEXT NOT NULL DEFAULT '',
                company TEXT NOT NULL DEFAULT '',
                job_title TEXT NOT NULL DEFAULT '',
                notes TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT 'local'
            );

            CREATE INDEX IF NOT EXISTS idx_contacts_email
                ON contacts(email COLLATE NOCASE);
            "#,
        )?;

        // Idempotent column migrations for existing databases
        let _ = self.conn.execute(
            "ALTER TABLE folders ADD COLUMN remote_name TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = self
            .conn
            .execute("ALTER TABLE attachments ADD COLUMN local_path TEXT", []);
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN body_html TEXT", []);
        let _ = self.conn.execute(
            "ALTER TABLE messages ADD COLUMN html_synced INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = self
            .conn
            .execute("ALTER TABLE folders ADD COLUMN uid_validity INTEGER", []);
        // IMAP `STATUS (MESSAGES UIDNEXT)` of the last sync: unchanged secondary folders
        // (custom, spam) are skipped instead of re-SELECTed on every IDLE wake-up.
        let _ = self
            .conn
            .execute("ALTER TABLE folders ADD COLUMN status_key TEXT", []);
        // The folder a folder lies in (Microsoft Graph, where the id says nothing about it;
        // an IMAP folder's place is in its `remote_name`).
        let _ = self
            .conn
            .execute("ALTER TABLE folders ADD COLUMN parent_id TEXT", []);
        // Microsoft Graph: down to which receive time every mail of the folder is cached.
        let _ = self
            .conn
            .execute("ALTER TABLE folders ADD COLUMN loaded_from TEXT", []);
        // Where the flags of a folder's older mails were last brought up to date (IMAP):
        // HIGHESTMODSEQ for CONDSTORE, EXISTS/UIDNEXT to notice expunges, and the time.
        for column in [
            "flag_modseq INTEGER",
            "flag_exists INTEGER",
            "flag_uid_next INTEGER",
            "flags_synced_at INTEGER",
        ] {
            let _ = self
                .conn
                .execute(&format!("ALTER TABLE folders ADD COLUMN {column}"), []);
        }
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN reply_to_json TEXT", []);
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN crypto_json TEXT", []);
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN list_unsubscribe TEXT", []);
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN raw_headers TEXT", []);
        // Mail rules look at each mail once, when it arrives; what was cached before counts
        // as seen.
        if self
            .conn
            .execute(
                "ALTER TABLE messages ADD COLUMN rules_checked INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .is_ok()
        {
            self.conn
                .execute("UPDATE messages SET rules_checked = 1", [])?;
        }
        // How often the attachments of a mail could not be loaded; 0 once they are.
        let _ = self.conn.execute(
            "ALTER TABLE messages ADD COLUMN attachment_failures INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // The states of `FlagChange`, until the server has them.
        for column in ["unsent_unread INTEGER", "unsent_flagged INTEGER"] {
            let _ = self
                .conn
                .execute(&format!("ALTER TABLE messages ADD COLUMN {column}"), []);
        }
        // All fields of a draft (see `drafts`).
        let _ = self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN draft_json TEXT", []);
        let _ = self
            .conn
            .execute("ALTER TABLE events ADD COLUMN reminder_minutes INTEGER", []);
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS outbox (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                draft_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_error TEXT NOT NULL DEFAULT '',
                next_attempt_at TEXT NOT NULL
            )",
            [],
        )?;
        // Older databases told scheduled mails apart by `attempts = 0`; `kind` says it.
        if self
            .conn
            .execute(
                "ALTER TABLE outbox ADD COLUMN kind TEXT NOT NULL DEFAULT 'retry'",
                [],
            )
            .is_ok()
        {
            self.conn.execute(
                "UPDATE outbox SET kind = 'scheduled' WHERE attempts = 0 AND last_error = ''",
                [],
            )?;
        }
        // A process sending a mail claims it until then, so the GUI and the daemon never
        // send the same mail twice.
        let _ = self
            .conn
            .execute("ALTER TABLE outbox ADD COLUMN claimed_until TEXT", []);
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS reminders_fired (
                event_id TEXT NOT NULL,
                start_at TEXT NOT NULL,
                PRIMARY KEY (event_id, start_at)
            )",
            [],
        )?;
        // Without it every list query (attachment count subquery), every upsert and every
        // cascade delete scanned the whole attachments table.
        self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_attachments_message ON attachments(message_id)",
            [],
        )?;
        // RFC 5322 threading ids of received mails, so replies can set In-Reply-To/References.
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS message_thread_headers (
                message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                rfc_message_id TEXT NOT NULL,
                refs TEXT NOT NULL DEFAULT ''
            )",
            [],
        )?;
        // The server's own conversation id (Microsoft Graph), beside the RFC 5322 ids.
        let _ = self.conn.execute(
            "ALTER TABLE message_thread_headers ADD COLUMN conversation_key TEXT",
            [],
        );
        // Which conversation each mail belongs to (see `threads`).
        self.conn.execute_batch(crate::threads::SCHEMA)?;
        self.conn.execute_batch(crate::drafts::SCHEMA)?;
        // CalDAV/CardDAV sync state: the change tag of every collection and the ETag of
        // every object in it, so a sync only downloads what changed. The events and
        // contacts of one object are found by its href (`remote_id` is `<href>#<key>`).
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS dav_collections (
                account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                url TEXT NOT NULL,
                ctag TEXT NOT NULL DEFAULT '',
                window_from TEXT,
                PRIMARY KEY (account_id, kind, url)
            );
            CREATE TABLE IF NOT EXISTS dav_items (
                account_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                collection_url TEXT NOT NULL,
                href TEXT NOT NULL,
                etag TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (account_id, kind, collection_url, href),
                FOREIGN KEY (account_id, kind, collection_url)
                    REFERENCES dav_collections(account_id, kind, url) ON DELETE CASCADE
            );
            -- Addresses whose contact the user removed: not collected from mails again.
            CREATE TABLE IF NOT EXISTS removed_contacts (
                email TEXT PRIMARY KEY COLLATE NOCASE
            );
            CREATE INDEX IF NOT EXISTS idx_events_remote ON events(account_id, remote_id);
            CREATE INDEX IF NOT EXISTS idx_contacts_remote ON contacts(account_id, remote_id);
            "#,
        )?;
        // `messages_fts.message_id` is UNINDEXED, so deleting FTS rows by it scanned the whole
        // FTS table on every upsert/delete (quadratic initial sync). Remember each message's FTS
        // rowid instead; existing databases get their FTS table rebuilt once.
        if self
            .conn
            .execute("ALTER TABLE messages ADD COLUMN fts_rowid INTEGER", [])
            .is_ok()
        {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(
                r#"
                DELETE FROM messages_fts;
                INSERT INTO messages_fts (rowid, message_id, sender_name, sender_email, subject, body_text)
                    SELECT rowid, id, sender_name, sender_email, subject, body_text FROM messages;
                UPDATE messages SET fts_rowid = rowid;
                "#,
            )?;
            tx.commit()?;
        }
        // The window reads the list, the folder tree and the counters again after every change.
        // Without these, each of those queries walked the whole messages table (bodies
        // included) or sorted all of it: most of a second per refresh on a large cache.
        // Best effort: another process may be creating them right now, and `open` must not
        // fail over a missing optimisation (the next start tries again).
        for sql in PERF_INDEXES {
            if let Err(err) = self.conn.execute(sql, []) {
                tracing::warn!(error = %err, "could not create a cache index");
            }
        }
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            self.repair_html_in_plain_bodies()?;
            self.conn.execute_batch("PRAGMA user_version = 1")?;
        }
        if version < 2 {
            // Conversations used to be worked out from subjects when the list was shown; now
            // each mail's conversation is stored. Work them out once for what is cached.
            // The window and the daemon may both get here: the second one waits (a large
            // cache takes a few seconds) and finds it done.
            self.conn
                .busy_timeout(std::time::Duration::from_secs(120))?;
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let current: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current < 2 {
                crate::threads::rebuild(&tx)?;
                tx.execute_batch("PRAGMA user_version = 2")?;
            }
            tx.commit()?;
            self.conn
                .busy_timeout(std::time::Duration::from_millis(5000))?;
        }
        if version < 3 {
            // A start without accounts used to fill the cache with made-up demo accounts,
            // which went away when the first real account was added. Nothing adds or removes
            // them anymore: drop what an earlier version left.
            for id in LEGACY_DEMO_ACCOUNT_IDS {
                self.remove_account(id)?;
            }
            self.conn.execute_batch("PRAGMA user_version = 3")?;
        }

        Ok(())
    }

    /// One-time repair of mails cached while HTML sent as text/plain was stored verbatim
    /// (tags in list snippets, search index, reply quotes) and of raw-HTML snippets.
    fn repair_html_in_plain_bodies(&self) -> Result<()> {
        use crate::mime::{html_to_reader_text, looks_like_html, make_snippet};
        let rows: Vec<(String, String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, body_text, body_html FROM messages
                 WHERE ltrim(body_text, ' ' || char(9, 10, 13)) LIKE '<%' OR snippet LIKE '<%'",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?;
            rows
        };
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for (id, body_text, body_html) in rows {
            let (text, html) = if looks_like_html(&body_text) {
                let html = body_html.unwrap_or_else(|| body_text.clone());
                (html_to_reader_text(&html), Some(html))
            } else {
                (body_text, body_html)
            };
            tx.execute(
                "UPDATE messages SET body_text = ?2, body_html = ?3, snippet = ?4 WHERE id = ?1",
                params![id, text, html, make_snippet(&text)],
            )?;
            tx.execute(
                "DELETE FROM messages_fts WHERE rowid = (SELECT fts_rowid FROM messages WHERE id = ?1)",
                params![id],
            )?;
            tx.execute(
                "INSERT INTO messages_fts (message_id, sender_name, sender_email, subject, body_text)
                 SELECT id, sender_name, sender_email, subject, body_text FROM messages WHERE id = ?1",
                params![id],
            )?;
            let fts_rowid = tx.last_insert_rowid();
            tx.execute(
                "UPDATE messages SET fts_rowid = ?1 WHERE id = ?2",
                params![fts_rowid, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_account(&self, acc: &Account) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO accounts (id, name, email, protocol, host, enabled)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                email = excluded.email,
                protocol = excluded.protocol,
                host = excluded.host,
                enabled = excluded.enabled
            "#,
            params![
                acc.id,
                acc.name,
                acc.email,
                acc.protocol.as_db_str(),
                acc.host,
                i32::from(acc.enabled),
            ],
        )?;
        Ok(())
    }

    pub fn remove_account(&self, account_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT fts_rowid FROM messages WHERE account_id = ?1)",
            params![account_id],
        )?;
        tx.execute("DELETE FROM accounts WHERE id = ?1", params![account_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, email, protocol, host, enabled FROM accounts ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            let proto: String = row.get(3)?;
            Ok(Account {
                id: row.get(0)?,
                name: row.get(1)?,
                email: row.get(2)?,
                protocol: ProtocolKind::from_db_str(&proto),
                host: row.get(4)?,
                enabled: row.get::<_, i32>(5)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_folder(&self, folder: &Folder) -> Result<()> {
        let remote = if folder.remote_name.is_empty() {
            &folder.name
        } else {
            &folder.remote_name
        };
        self.conn.execute(
            r#"
            INSERT INTO folders (id, account_id, name, remote_name, role)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                remote_name = excluded.remote_name,
                role = excluded.role
            "#,
            params![
                folder.id,
                folder.account_id,
                folder.name,
                remote,
                folder.role.as_db_str(),
            ],
        )?;
        Ok(())
    }

    pub fn list_folders(&self) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(SQL_LIST_FOLDERS)?;
        let rows = stmt.query_map([], |row| {
            let role_s: String = row.get(4)?;
            let unread: i64 = row.get(5)?;
            Ok(Folder {
                id: row.get(0)?,
                account_id: row.get(1)?,
                name: row.get(2)?,
                remote_name: row.get(3)?,
                role: FolderRole::from_db_str(&role_s),
                unread_count: unread.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn folder_by_id(&self, folder_id: &str) -> Result<Option<Folder>> {
        self.conn
            .query_row(
                "SELECT id, account_id, name, remote_name, role FROM folders WHERE id = ?1",
                params![folder_id],
                |row| {
                    let role_s: String = row.get(4)?;
                    Ok(Folder {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        name: row.get(2)?,
                        remote_name: row.get(3)?,
                        role: FolderRole::from_db_str(&role_s),
                        unread_count: 0,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn folder_by_role(&self, account_id: &str, role: FolderRole) -> Result<Option<Folder>> {
        self.conn
            .query_row(
                &format!("SELECT id, account_id, name, remote_name, role FROM folders {SQL_FOLDER_OF_ROLE}"),
                params![account_id, role.as_db_str()],
                |row| {
                    let role_s: String = row.get(4)?;
                    Ok(Folder {
                        id: row.get(0)?,
                        account_id: row.get(1)?,
                        name: row.get(2)?,
                        remote_name: row.get(3)?,
                        role: FolderRole::from_db_str(&role_s),
                        unread_count: 0,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Folders whose mails a list selection shows (to load older mails for exactly those).
    pub fn folders_for_selection(&self, selection: &FolderSelection) -> Result<Vec<Folder>> {
        let role = match selection {
            FolderSelection::UnifiedInbox | FolderSelection::AccountInbox(_) => FolderRole::Inbox,
            FolderSelection::UnifiedSent => FolderRole::Sent,
            FolderSelection::UnifiedDrafts => FolderRole::Drafts,
            FolderSelection::UnifiedArchive => FolderRole::Archive,
            FolderSelection::UnifiedTrash => FolderRole::Trash,
            FolderSelection::UnifiedFlagged => return Ok(Vec::new()),
            FolderSelection::CustomFolder { folder_id, .. } => {
                return Ok(self.folder_by_id(folder_id)?.into_iter().collect())
            }
        };
        Ok(self
            .list_folders()?
            .into_iter()
            .filter(|f| f.role == role)
            .filter(|f| match selection {
                FolderSelection::AccountInbox(acc) => &f.account_id == acc,
                _ => true,
            })
            .collect())
    }

    /// Down to which receive time every mail of a folder is cached (Microsoft Graph), so
    /// "load older" goes on from there. Not the oldest cached mail: a server search caches
    /// single old ones. `None`: not known.
    pub fn folder_loaded_from(&self, folder_id: &str) -> Result<Option<DateTime<Utc>>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT loaded_from FROM folders WHERE id = ?1",
                params![folder_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc)))
    }

    pub fn set_folder_loaded_from(
        &self,
        folder_id: &str,
        loaded_from: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET loaded_from = ?1 WHERE id = ?2",
            params![loaded_from.map(|t| t.to_rfc3339()), folder_id],
        )?;
        Ok(())
    }

    pub fn folder_status_key(&self, folder_id: &str) -> Result<Option<String>> {
        let v: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT status_key FROM folders WHERE id = ?1",
                params![folder_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    pub fn set_folder_status_key(&self, folder_id: &str, key: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET status_key = ?1 WHERE id = ?2",
            params![key, folder_id],
        )?;
        Ok(())
    }

    /// Records the folder that `folder_id` lies in (`None`: at the top).
    pub fn set_folder_parent(&self, folder_id: &str, parent_id: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET parent_id = ?1 WHERE id = ?2",
            params![parent_id, folder_id],
        )?;
        Ok(())
    }

    /// `folder id → id of the folder it lies in`, for the folders of an account that are
    /// known to lie in another one.
    pub fn folder_parents(&self, account_id: &str) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, parent_id FROM folders WHERE account_id = ?1 AND parent_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The state of the last flag reconciliation of a folder (all unknown before the first).
    pub fn folder_flag_sync(&self, folder_id: &str) -> Result<FolderFlagSync> {
        Ok(self
            .conn
            .query_row(
                "SELECT flag_modseq, flag_exists, flag_uid_next, flags_synced_at
                 FROM folders WHERE id = ?1",
                params![folder_id],
                |r| {
                    Ok(FolderFlagSync {
                        highest_modseq: r.get::<_, Option<i64>>(0)?.map(|v| v as u64),
                        exists: r.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                        uid_next: r.get::<_, Option<i64>>(2)?.map(|v| v as u32),
                        flags_synced_at: r.get(3)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn set_folder_flag_sync(&self, folder_id: &str, state: &FolderFlagSync) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET flag_modseq = ?1, flag_exists = ?2, flag_uid_next = ?3,
                flags_synced_at = ?4 WHERE id = ?5",
            params![
                state.highest_modseq.map(|v| v as i64),
                state.exists.map(i64::from),
                state.uid_next.map(i64::from),
                state.flags_synced_at,
                folder_id
            ],
        )?;
        Ok(())
    }

    /// Returns `remote_uid -> (message_id, unread, flagged, html_synced)` for a folder so
    /// incremental sync skips already-cached bodies, refreshes changed flags, and one-time
    /// backfills `body_html` for messages cached prior to Rich-HTML support.
    pub fn existing_remote_uids(
        &self,
        account_id: &str,
        folder_id: &str,
    ) -> Result<HashMap<String, (String, bool, bool, bool)>> {
        let mut stmt = self.conn.prepare(
            "SELECT remote_uid, id, unread, flagged, html_synced FROM messages WHERE account_id = ?1 AND folder_id = ?2",
        )?;
        let rows = stmt.query_map(params![account_id, folder_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i32>(2)? != 0,
                row.get::<_, i32>(3)? != 0,
                row.get::<_, i32>(4)? != 0,
            ))
        })?;
        let mut map = HashMap::new();
        for r in rows {
            let (uid, id, unread, flagged, html_synced) = r?;
            map.insert(uid, (id, unread, flagged, html_synced));
        }
        Ok(map)
    }

    /// Takes over the flags the server gives for a mail. What the user has changed here and
    /// the server does not know yet stays (see [`FlagChange`]).
    pub fn update_flags(&self, message_id: &str, unread: bool, flagged: bool) -> Result<()> {
        self.change_flags(message_id, Some(unread), Some(flagged))
    }

    /// Like [`Self::update_flags`]; what is `None` stays as it is.
    pub fn change_flags(
        &self,
        message_id: &str,
        unread: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET unread = COALESCE(unsent_unread, ?1, unread),
                flagged = COALESCE(unsent_flagged, ?2, flagged)
             WHERE id = ?3",
            params![unread.map(i32::from), flagged.map(i32::from), message_id],
        )?;
        Ok(())
    }

    /// The states of an account's mails that are still to be sent to its server. A mail whose
    /// move is under way is left out: it has no valid id there.
    pub fn unsent_flags(&self, account_id: &str) -> Result<Vec<FlagChange>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id, m.folder_id, f.remote_name, m.remote_uid, m.unsent_unread, m.unsent_flagged
             FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.account_id = ?1
               AND (m.unsent_unread IS NOT NULL OR m.unsent_flagged IS NOT NULL)
               AND m.remote_uid NOT LIKE 'PENDING-%'
             ORDER BY m.folder_id, m.id",
        )?;
        let rows = stmt.query_map(params![account_id], |r| {
            Ok(FlagChange {
                message_id: r.get(0)?,
                folder_id: r.get(1)?,
                folder_remote: r.get(2)?,
                remote_uid: r.get(3)?,
                unread: r.get(4)?,
                flagged: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// `(unread, flagged)` of one mail as far as they are still to be sent.
    pub fn unsent_flags_of(&self, message_id: &str) -> Result<(Option<bool>, Option<bool>)> {
        Ok(self
            .conn
            .query_row(
                "SELECT unsent_unread, unsent_flagged FROM messages WHERE id = ?1",
                params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// The server has these states of a mail now. One changed again meanwhile is still to be
    /// sent.
    pub fn flags_sent(
        &self,
        message_id: &str,
        unread: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET unsent_unread = NULLIF(unsent_unread, ?1),
                unsent_flagged = NULLIF(unsent_flagged, ?2)
             WHERE id = ?3",
            params![unread, flagged, message_id],
        )?;
        Ok(())
    }

    /// Notes that the attachments of a stored mail could not be loaded (again).
    pub fn attachments_failed(&self, message_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET attachment_failures = attachment_failures + 1 WHERE id = ?1",
            params![message_id],
        )?;
        Ok(())
    }

    /// `(id, remote id)` of the mails in a folder whose attachments are still to be loaded.
    /// One that failed [`MAX_ATTACHMENT_FAILURES`] times is given up.
    pub fn attachments_missing(&self, folder_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, remote_uid FROM messages
             WHERE folder_id = ?1 AND attachment_failures > 0 AND attachment_failures < ?2",
        )?;
        let rows = stmt.query_map(params![folder_id, MAX_ATTACHMENT_FAILURES], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Adds the attachments of a mail that was stored without them, with what they say about
    /// an invitation or a signature.
    pub fn complete_attachments(
        &self,
        message_id: &str,
        attachments: &[Attachment],
        invite: Option<&MeetingInvite>,
        crypto: Option<&crate::model::CryptoInfo>,
    ) -> Result<()> {
        let invite_json = invite.map(serde_json::to_string).transpose()?;
        let crypto_json = crypto.map(serde_json::to_string).transpose()?;
        let tx = self.conn.unchecked_transaction()?;
        let known = tx.execute(
            "UPDATE messages SET attachment_failures = 0,
                invite_json = COALESCE(?1, invite_json),
                crypto_json = COALESCE(?2, crypto_json)
             WHERE id = ?3",
            params![invite_json, crypto_json, message_id],
        )?;
        if known > 0 {
            replace_attachments(&tx, message_id, attachments)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Deletes the downloaded attachments (`attachments_dir/<mail id>/`) of mails that are not
    /// cached any more: deleted, moved (the mail got a new id and its own copy) or with their
    /// account removed. Returns how many directories went.
    ///
    /// Files that a draft kept here or a mail in the outbox still uses stay, as do those named
    /// in `in_use` (drafts kept elsewhere, as text). So do directories changed within `min_age`:
    /// another process may be storing their mail right now. With `account_id` only the
    /// directories of that account are looked at.
    pub fn remove_unused_attachments(
        &self,
        attachments_dir: &Path,
        account_id: Option<&str>,
        in_use: &[String],
        min_age: std::time::Duration,
    ) -> Result<usize> {
        let prefix = account_id.map(|id| sanitize_filename(&format!("{id}:")));
        let mut dirs = old_dirs(attachments_dir, min_age, |name| match &prefix {
            Some(prefix) => name.starts_with(prefix.as_str()),
            None => name.contains(':'),
        })?;
        self.exclude_attachment_dirs(attachments_dir, &mut dirs)?;
        if dirs.is_empty() {
            return Ok(0);
        }
        // Legacy cache folders can exist without a recorded local path.
        let mut stmt = self.conn.prepare("SELECT id FROM messages")?;
        for id in stmt.query_map([], |r| r.get::<_, String>(0))? {
            dirs.remove(&sanitize_filename(&id?));
            if dirs.is_empty() {
                return Ok(0);
            }
        }
        self.remove_unreferenced_dirs(attachments_dir, dirs, in_use, min_age)
    }

    /// Deletes the copies of attachments (`outbox_dir/<outbox id>/`) of mails that are no longer in
    /// the outbox: taken back for editing, or sent while the program was being ended. What a
    /// draft or a stored mail still uses stays; `in_use` and `min_age` are those of
    /// [`Self::remove_unused_attachments`].
    pub fn remove_unused_outbox_files(
        &self,
        outbox_dir: &Path,
        in_use: &[String],
        min_age: std::time::Duration,
    ) -> Result<usize> {
        let mut dirs = old_dirs(outbox_dir, min_age, |name| {
            // Waiting for a connection, for its send time or for the end of the undo window.
            ["outbox-", "sched-", "undo-"]
                .iter()
                .any(|kind| name.starts_with(kind))
        })?;
        if dirs.is_empty() {
            return Ok(0);
        }
        for id in self.texts("SELECT id FROM outbox")? {
            dirs.remove(&id);
        }
        self.exclude_attachment_dirs(outbox_dir, &mut dirs)?;
        self.remove_unreferenced_dirs(outbox_dir, dirs, in_use, min_age)
    }

    fn texts(&self, sql: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Stream paths once, instead of holding a copy of every path and
    /// searching the entire list for every outbox directory.
    fn exclude_attachment_dirs(&self, base: &Path, dirs: &mut HashSet<String>) -> Result<()> {
        if dirs.is_empty() {
            return Ok(());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT local_path FROM attachments WHERE local_path IS NOT NULL")?;
        for path in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let path = path?;
            if let Some(name) = Path::new(&path)
                .strip_prefix(base)
                .ok()
                .and_then(|rest| rest.components().next())
                .and_then(|dir| dir.as_os_str().to_str())
            {
                dirs.remove(name);
                if dirs.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn remove_unreferenced_dirs(
        &self,
        base: &Path,
        dirs: HashSet<String>,
        in_use: &[String],
        min_age: std::time::Duration,
    ) -> Result<usize> {
        if dirs.is_empty() {
            return Ok(0);
        }
        let drafts = self.draft_texts()?;
        let mut removed = 0;
        for name in dirs {
            if drafts.iter().chain(in_use).any(|text| text.contains(&name)) {
                continue;
            }
            // The directory may have changed while reading the database.
            let path = base.join(name);
            let still_old = path.symlink_metadata().is_ok_and(|m| {
                m.is_dir()
                    && m.modified()
                        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= min_age))
            });
            if !still_old {
                continue;
            }
            match fs::remove_dir_all(&path) {
                Ok(()) => removed += 1,
                Err(err) => {
                    tracing::warn!(dir = %path.display(), error = %err, "could not remove old attachments")
                }
            }
        }
        Ok(removed)
    }

    /// Everything that may name the files of a draft kept here or of a mail in the outbox.
    fn draft_texts(&self) -> Result<Vec<String>> {
        let mut drafts = self.texts("SELECT draft_json FROM outbox")?;
        drafts
            .extend(self.texts("SELECT body_text FROM messages WHERE remote_uid LIKE 'LOCAL-%'")?);
        drafts.extend(self.texts("SELECT draft_json FROM messages WHERE draft_json IS NOT NULL")?);
        Ok(drafts)
    }

    pub fn delete_message(&self, message_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM draft_notes WHERE (account_id, key) IN (
                SELECT account_id, remote_uid FROM messages WHERE id = ?1
                UNION ALL
                SELECT m.account_id, h.rfc_message_id FROM messages m
                JOIN message_thread_headers h ON h.message_id = m.id WHERE m.id = ?1)",
            params![message_id],
        )?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid = (SELECT fts_rowid FROM messages WHERE id = ?1)",
            params![message_id],
        )?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![message_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Whether a folder holds mails that no server has (drafts, sent mails kept only here).
    pub(crate) fn has_local_mails(&self, folder_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE folder_id = ?1 AND remote_uid LIKE 'LOCAL-%')",
            params![folder_id],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn move_local_mails(&self, from: &str, to: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET folder_id = ?2 WHERE folder_id = ?1 AND remote_uid LIKE 'LOCAL-%'",
            params![from, to],
        )?;
        Ok(())
    }

    /// Removes a folder and every cached mail in it (search index included).
    pub fn delete_folder(&self, folder_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT fts_rowid FROM messages WHERE folder_id = ?1)",
            params![folder_id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![folder_id],
        )?;
        tx.execute(
            "DELETE FROM sync_state WHERE folder_id = ?1",
            params![folder_id],
        )?;
        tx.execute("DELETE FROM folders WHERE id = ?1", params![folder_id])?;
        tx.commit()?;
        Ok(())
    }

    /// A folder got a new name (and maybe a new id): keep its cached mails.
    pub fn rename_folder(&self, old_id: &str, renamed: &Folder) -> Result<()> {
        if old_id == renamed.id {
            self.conn.execute(
                "UPDATE folders SET name = ?1, remote_name = ?2 WHERE id = ?3",
                params![renamed.name, renamed.remote_name, old_id],
            )?;
            return Ok(());
        }
        self.upsert_folder(renamed)?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE folders SET uid_validity = (SELECT uid_validity FROM folders WHERE id = ?1)
             WHERE id = ?2",
            params![old_id, renamed.id],
        )?;
        tx.execute(
            "UPDATE messages SET folder_id = ?1 WHERE folder_id = ?2",
            params![renamed.id, old_id],
        )?;
        tx.execute(
            "DELETE FROM sync_state WHERE folder_id = ?1",
            params![old_id],
        )?;
        tx.execute("DELETE FROM folders WHERE id = ?1", params![old_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Move a cached mail and invalidate its remote id in one statement. No other
    /// connection may ever see the old UID as an address in the target folder.
    /// Return the source mailbox as it was when this particular mail was moved.
    pub fn begin_remote_move(
        &self,
        msg: &Message,
        target: &Folder,
    ) -> Result<(String, Option<u32>)> {
        self.conn
            .query_row(
                "UPDATE messages SET folder_id = ?1, remote_uid = 'PENDING-' || remote_uid
             WHERE id = ?2 AND folder_id = ?3 AND remote_uid = ?4
               AND remote_uid NOT LIKE 'LOCAL-%' AND remote_uid NOT LIKE 'PENDING-%'
               AND account_id = (SELECT account_id FROM folders WHERE id = ?1 AND remote_name = ?5)
             RETURNING (SELECT remote_name FROM folders WHERE id = ?3),
                       (SELECT uid_validity FROM folders WHERE id = ?3)",
                params![
                    target.id,
                    msg.id,
                    msg.folder_id,
                    msg.remote_uid,
                    target.remote_name
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
    }

    /// Restores a message's folder and remote id, e.g. after a failed server-side move.
    pub fn restore_message_location(
        &self,
        message_id: &str,
        folder_id: &str,
        remote_uid: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET folder_id = ?1, remote_uid = ?2 WHERE id = ?3",
            params![folder_id, remote_uid, message_id],
        )?;
        Ok(())
    }

    pub fn folder_uid_validity(&self, folder_id: &str) -> Result<Option<u32>> {
        let v: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT uid_validity FROM folders WHERE id = ?1",
                params![folder_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.flatten().map(|v| v as u32))
    }

    pub fn set_folder_uid_validity(&self, folder_id: &str, uid_validity: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET uid_validity = ?1 WHERE id = ?2",
            params![i64::from(uid_validity), folder_id],
        )?;
        Ok(())
    }

    /// Drops every cached message of a folder (e.g. after an IMAP UIDVALIDITY change, when all
    /// cached UIDs became meaningless).
    pub fn clear_folder_messages(&self, folder_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT fts_rowid FROM messages WHERE folder_id = ?1)",
            params![folder_id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![folder_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_delta_link(&self, account_id: &str, folder_id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT delta_link FROM sync_state WHERE account_id = ?1 AND folder_id = ?2",
                params![account_id, folder_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_delta_link(
        &self,
        account_id: &str,
        folder_id: &str,
        delta_link: &str,
    ) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO sync_state (account_id, folder_id, delta_link)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(account_id, folder_id) DO UPDATE SET delta_link = excluded.delta_link
            "#,
            params![account_id, folder_id, delta_link],
        )?;
        Ok(())
    }

    pub fn upsert_message(&self, msg: &Message) -> Result<()> {
        self.upsert_message_linked(msg, None)
    }

    /// Stores a mail together with what its headers say about its conversation (`links`), so
    /// it is put into the right one at once. Without `links` a new mail is threaded by what
    /// is already stored for it, else by the narrow subject rule (see [`crate::threads`]).
    pub fn upsert_message_linked(&self, msg: &Message, links: Option<&ThreadLinks>) -> Result<()> {
        self.upsert_message_details(msg, links, None, false)
    }

    /// Publish the contents of a draft, its recipients and any failed attachment
    /// download together. A reader must never see a half-saved version as complete.
    pub(crate) fn upsert_message_details(
        &self,
        msg: &Message,
        links: Option<&ThreadLinks>,
        draft: Option<&OutgoingDraft>,
        attachments_failed: bool,
    ) -> Result<()> {
        let recipients_json = serde_json::to_string(&msg.recipients)?;
        let invite_json = msg.invite.as_ref().map(serde_json::to_string).transpose()?;
        let reply_to_json = if msg.reply_to.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&msg.reply_to)?)
        };
        let crypto_json = msg.crypto.as_ref().map(serde_json::to_string).transpose()?;

        // One transaction: faster, and a crash can't leave FTS/attachments half-updated.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            r#"
            INSERT INTO messages (
                id, account_id, folder_id, remote_uid, sender_name, sender_email,
                recipients_json, subject, snippet, body_text, body_html, html_synced,
                received_at, unread, flagged, invite_json, reply_to_json, crypto_json,
                list_unsubscribe, raw_headers, attachment_failures
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
            ON CONFLICT(id) DO UPDATE SET
                folder_id = excluded.folder_id,
                sender_name = excluded.sender_name,
                sender_email = excluded.sender_email,
                recipients_json = excluded.recipients_json,
                subject = excluded.subject,
                snippet = excluded.snippet,
                body_text = excluded.body_text,
                body_html = excluded.body_html,
                html_synced = 1,
                received_at = excluded.received_at,
                unread = COALESCE(unsent_unread, excluded.unread),
                flagged = COALESCE(unsent_flagged, excluded.flagged),
                attachment_failures = excluded.attachment_failures,
                -- A sync that could not fetch the invite must not erase a known one.
                invite_json = COALESCE(excluded.invite_json, invite_json),
                reply_to_json = excluded.reply_to_json,
                -- Graph re-syncs don't check signatures: keep a known result.
                crypto_json = COALESCE(excluded.crypto_json, crypto_json),
                list_unsubscribe = COALESCE(excluded.list_unsubscribe, list_unsubscribe),
                raw_headers = COALESCE(excluded.raw_headers, raw_headers)
            "#,
            params![
                msg.id,
                msg.account_id,
                msg.folder_id,
                msg.remote_uid,
                msg.sender_name,
                msg.sender_email,
                recipients_json,
                msg.subject,
                msg.snippet,
                msg.body_text,
                msg.body_html,
                msg.received_at.to_rfc3339(),
                i32::from(msg.unread),
                i32::from(msg.flagged),
                invite_json,
                reply_to_json,
                crypto_json,
                msg.list_unsubscribe,
                msg.raw_headers,
                attachments_failed,
            ],
        )?;

        replace_attachments(&tx, &msg.id, &msg.attachments)?;

        tx.execute(
            "DELETE FROM messages_fts WHERE rowid = (SELECT fts_rowid FROM messages WHERE id = ?1)",
            params![msg.id],
        )?;
        tx.execute(
            "INSERT INTO messages_fts (message_id, sender_name, sender_email, subject, body_text) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![msg.id, msg.sender_name, msg.sender_email, msg.subject, msg.body_text],
        )?;
        let fts_rowid = tx.last_insert_rowid();
        tx.execute(
            "UPDATE messages SET fts_rowid = ?1 WHERE id = ?2",
            params![fts_rowid, msg.id],
        )?;
        let threaded: bool = tx
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM message_threads WHERE message_id = ?1)")?
            .query_row(params![msg.id], |r| r.get(0))?;
        if let Some(links) = links {
            crate::threads::store_links(&tx, &msg.id, links)?;
        }
        if !threaded || links.is_some() {
            crate::threads::assign(&tx, &msg.id)?;
        }
        if let Some(fields) = draft {
            self.set_draft_fields(&msg.id, fields)?;
        }
        tx.commit()?;

        Ok(())
    }

    pub fn get_message(&self, message_id: &str) -> Result<Option<Message>> {
        let row = self
            .conn
            .query_row(
                r#"
                SELECT
                    m.id, m.account_id, a.protocol, m.folder_id, f.role, m.remote_uid,
                    m.sender_name, m.sender_email, m.recipients_json, m.subject,
                    m.snippet, m.body_text, m.body_html, m.received_at, m.unread, m.flagged, m.invite_json,
                    m.reply_to_json, m.crypto_json, m.list_unsubscribe, m.raw_headers
                FROM messages m
                JOIN accounts a ON a.id = m.account_id
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id = ?1
                "#,
                params![message_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                        row.get::<_, Option<String>>(12)?,
                        row.get::<_, String>(13)?,
                        row.get::<_, i32>(14)?,
                        row.get::<_, i32>(15)?,
                        row.get::<_, Option<String>>(16)?,
                        row.get::<_, Option<String>>(17)?,
                        row.get::<_, Option<String>>(18)?,
                        row.get::<_, Option<String>>(19)?,
                        row.get::<_, Option<String>>(20)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            id,
            account_id,
            proto_s,
            folder_id,
            role_s,
            remote_uid,
            sender_name,
            sender_email,
            recipients_json,
            subject,
            snippet,
            body_text,
            body_html,
            received_s,
            unread_i,
            flagged_i,
            invite_json,
            reply_to_json,
            crypto_json,
            list_unsubscribe,
            raw_headers,
        )) = row
        else {
            return Ok(None);
        };
        let reply_to: Vec<String> = reply_to_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let recipients: Vec<String> = serde_json::from_str(&recipients_json).unwrap_or_default();
        let invite: Option<MeetingInvite> = invite_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let received_at = DateTime::parse_from_rfc3339(&received_s)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let attachments = self.list_attachments(&id)?;

        Ok(Some(Message {
            id,
            account_id,
            account_protocol: ProtocolKind::from_db_str(&proto_s),
            folder_id,
            folder_role: FolderRole::from_db_str(&role_s),
            remote_uid,
            sender_name,
            sender_email,
            recipients,
            subject,
            snippet,
            body_text,
            body_html,
            received_at,
            unread: unread_i != 0,
            flagged: flagged_i != 0,
            attachments,
            invite,
            reply_to,
            crypto: crypto_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            list_unsubscribe,
            raw_headers,
        }))
    }

    /// Fast list query that avoids loading giant `body_text` columns and avoids N+1 attachment queries.
    /// Full body & attachment details for the currently open message are loaded via [`Self::get_message`].
    pub fn query_message_headers(
        &self,
        selection: &FolderSelection,
        filter: ListFilter,
        search_query: &str,
    ) -> Result<Vec<(Message, usize)>> {
        self.query_message_headers_limited(selection, filter, search_query, DEFAULT_LIST_LIMIT)
    }

    /// Like [`Self::query_message_headers`] with an explicit row limit ("Ältere laden" raises
    /// it step by step).
    pub fn query_message_headers_limited(
        &self,
        selection: &FolderSelection,
        filter: ListFilter,
        search_query: &str,
        limit: usize,
    ) -> Result<Vec<(Message, usize)>> {
        let (sql, binds) = header_list_sql(selection, filter, search_query, limit);

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |row| {
            let proto_s: String = row.get(2)?;
            let role_s: String = row.get(4)?;
            let received_s: String = row.get(10)?;
            let received_at = DateTime::parse_from_rfc3339(&received_s)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let att_count = row.get::<_, i64>(13)?.max(0) as usize;
            // Only for our own mail: the list shows "An: …" there.
            let recipients: Vec<String> = row
                .get::<_, String>(14)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
            Ok((
                Message {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    account_protocol: ProtocolKind::from_db_str(&proto_s),
                    folder_id: row.get(3)?,
                    folder_role: FolderRole::from_db_str(&role_s),
                    remote_uid: row.get(5)?,
                    sender_name: row.get(6)?,
                    sender_email: row.get(7)?,
                    recipients,
                    subject: row.get(8)?,
                    snippet: row.get(9)?,
                    body_text: String::new(),
                    body_html: None,
                    received_at,
                    unread: row.get::<_, i32>(11)? != 0,
                    flagged: row.get::<_, i32>(12)? != 0,
                    attachments: Vec::new(),
                    invite: None,
                    reply_to: Vec::new(),
                    crypto: None,
                    list_unsubscribe: None,
                    raw_headers: None,
                },
                att_count,
            ))
        })?;

        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn query_messages(
        &self,
        selection: &FolderSelection,
        filter: ListFilter,
        search_query: &str,
    ) -> Result<Vec<Message>> {
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();

        // `in:` names the folder to search: search that one, not the one that is open.
        let folder_named = search_names_folder(search_query);
        match selection {
            _ if folder_named => {}
            FolderSelection::UnifiedInbox => {
                clauses.push("f.role = 'inbox'".into());
            }
            FolderSelection::UnifiedFlagged => {
                clauses.push("m.flagged = 1".into());
                clauses.push("f.role != 'trash'".into());
            }
            FolderSelection::UnifiedSent => {
                clauses.push("f.role = 'sent'".into());
            }
            FolderSelection::UnifiedDrafts => {
                clauses.push("f.role = 'drafts'".into());
            }
            FolderSelection::UnifiedArchive => {
                clauses.push("f.role = 'archive'".into());
            }
            FolderSelection::UnifiedTrash => {
                clauses.push("f.role = 'trash'".into());
            }
            FolderSelection::AccountInbox(acc_id) => {
                clauses.push("m.account_id = ?".into());
                binds.push(acc_id.clone());
                clauses.push("f.role = 'inbox'".into());
            }
            FolderSelection::CustomFolder { folder_id, .. } => {
                clauses.push("m.folder_id = ?".into());
                binds.push(folder_id.clone());
            }
        }

        match filter {
            ListFilter::All => {}
            ListFilter::Unread => clauses.push("m.unread = 1".into()),
            ListFilter::Flagged => clauses.push("m.flagged = 1".into()),
        }

        apply_search_query(search_query, &mut clauses, &mut binds);

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let sql = format!(
            r#"
            SELECT
                m.id, m.account_id, a.protocol, m.folder_id, f.role, m.remote_uid,
                m.sender_name, m.sender_email, m.recipients_json, m.subject,
                m.snippet, m.body_text, m.received_at, m.unread, m.flagged, m.invite_json
            FROM messages m
            JOIN accounts a ON a.id = m.account_id
            JOIN folders f ON f.id = m.folder_id
            {where_sql}
            ORDER BY m.received_at DESC
            LIMIT 250
            "#
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, i32>(13)?,
                row.get::<_, i32>(14)?,
                row.get::<_, Option<String>>(15)?,
            ))
        })?;

        let mut messages = Vec::new();
        for item in raw_rows {
            let (
                id,
                account_id,
                proto_s,
                folder_id,
                role_s,
                remote_uid,
                sender_name,
                sender_email,
                recipients_json,
                subject,
                snippet,
                body_text,
                received_s,
                unread_i,
                flagged_i,
                invite_json,
            ) = item?;

            let recipients: Vec<String> =
                serde_json::from_str(&recipients_json).unwrap_or_default();
            let invite: Option<MeetingInvite> = invite_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let received_at = DateTime::parse_from_rfc3339(&received_s)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let attachments = self.list_attachments(&id)?;

            messages.push(Message {
                id,
                account_id,
                account_protocol: ProtocolKind::from_db_str(&proto_s),
                folder_id,
                folder_role: FolderRole::from_db_str(&role_s),
                remote_uid,
                sender_name,
                sender_email,
                recipients,
                subject,
                snippet,
                body_text,
                body_html: None,
                received_at,
                unread: unread_i != 0,
                flagged: flagged_i != 0,
                attachments,
                invite,
                reply_to: Vec::new(),
                crypto: None,
                list_unsubscribe: None,
                raw_headers: None,
            });
        }

        Ok(messages)
    }

    fn list_attachments(&self, message_id: &str) -> Result<Vec<Attachment>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, filename, mime_type, size_bytes, local_path FROM attachments WHERE message_id = ?1 ORDER BY filename",
        )?;
        let rows = stmt.query_map(params![message_id], |row| {
            Ok(Attachment {
                id: row.get(0)?,
                filename: row.get(1)?,
                mime_type: row.get(2)?,
                size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                local_path: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Whether any of these mails is unread, and whether any is flagged.
    pub fn any_flags(&self, message_ids: &[&str]) -> Result<(bool, bool)> {
        let placeholders = vec!["?"; message_ids.len()].join(",");
        Ok(self.conn.query_row(
            &format!(
                "SELECT COALESCE(MAX(unread), 0), COALESCE(MAX(flagged), 0)
                 FROM messages WHERE id IN ({placeholders})"
            ),
            rusqlite::params_from_iter(message_ids),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Marks a mail read or unread, and notes that for its server (see [`FlagChange`]).
    pub fn set_unread(&self, message_id: &str, unread: bool) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE messages SET unread = ?1,
                unsent_unread = CASE WHEN remote_uid NOT LIKE 'LOCAL-%' THEN ?1 END
             WHERE id = ?2",
            params![i32::from(unread), message_id],
        )?;
        if changed == 0 {
            return Err(CoreError::NotFound(message_id.into()));
        }
        Ok(())
    }

    /// Like [`Self::set_unread`], for the flag.
    pub fn set_flagged(&self, message_id: &str, flagged: bool) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE messages SET flagged = ?1,
                unsent_flagged = CASE WHEN remote_uid NOT LIKE 'LOCAL-%' THEN ?1 END
             WHERE id = ?2",
            params![i32::from(flagged), message_id],
        )?;
        if changed == 0 {
            return Err(CoreError::NotFound(message_id.into()));
        }
        Ok(())
    }

    pub fn toggle_flagged(&self, message_id: &str) -> Result<bool> {
        let current: Option<i32> = self
            .conn
            .query_row(
                "SELECT flagged FROM messages WHERE id = ?1",
                params![message_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(val) = current else {
            return Err(CoreError::NotFound(message_id.into()));
        };
        let next = val == 0;
        self.set_flagged(message_id, next)?;
        Ok(next)
    }

    pub fn move_message_to_role(&self, message_id: &str, target_role: FolderRole) -> Result<()> {
        let account_id: Option<String> = self
            .conn
            .query_row(
                "SELECT account_id FROM messages WHERE id = ?1",
                params![message_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(account_id) = account_id else {
            return Err(CoreError::NotFound(message_id.into()));
        };

        let target_folder: Option<String> = self
            .conn
            .query_row(
                &format!("SELECT id FROM folders {SQL_FOLDER_OF_ROLE}"),
                params![account_id, target_role.as_db_str()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(target_folder) = target_folder else {
            return Err(CoreError::NotFound(format!(
                "folder role {:?} for account {}",
                target_role, account_id
            )));
        };

        self.conn.execute(
            "UPDATE messages SET folder_id = ?1 WHERE id = ?2",
            params![target_folder, message_id],
        )?;
        Ok(())
    }

    /// Ids of the mails mail rules have not looked at yet (arrived since the last pass).
    pub fn rules_unchecked_ids(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare(SQL_RULES_UNCHECKED)?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(ids)
    }

    pub fn mark_rules_checked<'a>(&self, ids: impl IntoIterator<Item = &'a String>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE messages SET rules_checked = 1 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn move_message_to_folder(&self, message_id: &str, target_folder_id: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE messages SET folder_id = ?1 WHERE id = ?2",
            params![target_folder_id, message_id],
        )?;
        if changed == 0 {
            return Err(CoreError::NotFound(message_id.into()));
        }
        Ok(())
    }

    pub fn account_unread_counts(&self) -> Result<HashMap<String, usize>> {
        let mut stmt = self.conn.prepare(SQL_ACCOUNT_UNREAD_COUNTS)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?.max(0) as usize,
            ))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (acc_id, cnt) = r?;
            out.insert(acc_id, cnt);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Calendar Events
    // -----------------------------------------------------------------------

    pub fn upsert_event(&self, ev: &CalendarEvent) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO events (
                id, account_id, remote_id, title, start_at, end_at, location,
                organizer_name, organizer_email, is_all_day, response_status,
                body_preview, meeting_url, reminder_minutes
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            ON CONFLICT(id) DO UPDATE SET
                remote_id = excluded.remote_id,
                title = excluded.title,
                start_at = excluded.start_at,
                end_at = excluded.end_at,
                location = excluded.location,
                organizer_name = excluded.organizer_name,
                organizer_email = excluded.organizer_email,
                is_all_day = excluded.is_all_day,
                response_status = excluded.response_status,
                body_preview = excluded.body_preview,
                meeting_url = excluded.meeting_url,
                reminder_minutes = excluded.reminder_minutes
            "#,
            params![
                ev.id,
                ev.account_id,
                ev.remote_id,
                ev.title,
                ev.start_at.to_rfc3339(),
                ev.end_at.to_rfc3339(),
                ev.location,
                ev.organizer_name,
                ev.organizer_email,
                i32::from(ev.is_all_day),
                ev.response_status.as_db_str(),
                ev.body_preview,
                ev.meeting_url,
                ev.reminder_minutes,
            ],
        )?;
        Ok(())
    }

    /// Removes synced events of an account overlapping `[from, to)` whose id is not in `keep`
    /// (cancelled or deleted on the server). Local events (empty `remote_id`) are kept.
    pub fn prune_remote_events(
        &self,
        account_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        keep: &HashSet<String>,
    ) -> Result<usize> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT id FROM events WHERE account_id = ?1 AND remote_id != ''
                 AND start_at < ?2 AND end_at > ?3",
            )?;
            let rows = stmt.query_map(
                params![account_id, to.to_rfc3339(), from.to_rfc3339()],
                |r| r.get::<_, String>(0),
            )?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut removed = 0;
        for id in ids.iter().filter(|id| !keep.contains(*id)) {
            removed += self
                .conn
                .execute("DELETE FROM events WHERE id = ?1", params![id])?;
        }
        Ok(removed)
    }

    /// The collections of one kind (`"calendar"`, `"addressbook"`) an account was last
    /// synced with.
    pub fn dav_collections(&self, account_id: &str, kind: &str) -> Result<Vec<DavCollection>> {
        let mut stmt = self.conn.prepare(
            "SELECT url, ctag, window_from FROM dav_collections
             WHERE account_id = ?1 AND kind = ?2 ORDER BY url",
        )?;
        let rows = stmt.query_map(params![account_id, kind], |r| {
            Ok(DavCollection {
                url: r.get(0)?,
                ctag: r.get(1)?,
                window_from: r
                    .get::<_, Option<String>>(2)?
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| d.with_timezone(&Utc)),
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// `href → ETag` of the objects a collection held at its last sync.
    pub fn dav_items(
        &self,
        account_id: &str,
        kind: &str,
        collection_url: &str,
    ) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT href, etag FROM dav_items
             WHERE account_id = ?1 AND kind = ?2 AND collection_url = ?3",
        )?;
        let rows = stmt.query_map(params![account_id, kind, collection_url], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Records a collection as synced: its change tag and the objects it holds now
    /// (replacing what was stored for it).
    pub fn save_dav_collection(
        &self,
        account_id: &str,
        kind: &str,
        collection: &DavCollection,
        items: &HashMap<String, String>,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO dav_collections (account_id, kind, url, ctag, window_from)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, kind, url) DO UPDATE SET
                ctag = excluded.ctag, window_from = excluded.window_from",
            params![
                account_id,
                kind,
                collection.url,
                collection.ctag,
                collection.window_from.map(|d| d.to_rfc3339()),
            ],
        )?;
        tx.execute(
            "DELETE FROM dav_items WHERE account_id = ?1 AND kind = ?2 AND collection_url = ?3",
            params![account_id, kind, collection.url],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO dav_items (account_id, kind, collection_url, href, etag)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (href, etag) in items {
                insert.execute(params![account_id, kind, collection.url, href, etag])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets a collection's sync state (its events or contacts are removed by the caller).
    pub fn delete_dav_collection(&self, account_id: &str, kind: &str, url: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dav_collections WHERE account_id = ?1 AND kind = ?2 AND url = ?3",
            params![account_id, kind, url],
        )?;
        Ok(())
    }

    /// Removes the cached events of the calendar object `href` whose id is not in `keep`;
    /// with `ending_after` only those that end after that instant (older ones stay as the
    /// record of what was).
    pub fn delete_events_of_resource(
        &self,
        account_id: &str,
        href: &str,
        keep: &HashSet<String>,
        ending_after: Option<DateTime<Utc>>,
    ) -> Result<usize> {
        let rows: Vec<(String, String)> = {
            // `<href>#…`: '$' is the character after '#'.
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, end_at FROM events
                 WHERE account_id = ?1 AND remote_id >= ?2 || '#' AND remote_id < ?2 || '$'",
            )?;
            let rows = stmt.query_map(params![account_id, href], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut removed = 0;
        for (id, end_at) in rows {
            let old = ending_after.is_some_and(|limit| {
                DateTime::parse_from_rfc3339(&end_at).is_ok_and(|end| end <= limit)
            });
            if !old && !keep.contains(&id) {
                removed += self
                    .conn
                    .execute("DELETE FROM events WHERE id = ?1", params![id])?;
            }
        }
        Ok(removed)
    }

    /// The addresses (`remote_id` up to the '#') of the DAV objects an account has events
    /// (`"calendar"`) or contacts (`"addressbook"`) of.
    pub fn dav_hrefs(&self, account_id: &str, kind: &str) -> Result<HashSet<String>> {
        let sql = if kind == "calendar" {
            "SELECT remote_id FROM events WHERE account_id = ?1"
        } else {
            "SELECT remote_id FROM contacts WHERE account_id = ?1 AND source = 'carddav'"
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(params![account_id], |r| r.get::<_, String>(0))?;
        let mut hrefs = HashSet::new();
        for remote_id in rows {
            if let Some((href, _)) = remote_id?.split_once('#') {
                hrefs.insert(href.to_string());
            }
        }
        Ok(hrefs)
    }

    /// Removes the cached CardDAV contacts of the address object `href` whose id is not in
    /// `keep`.
    pub fn delete_contacts_of_resource(
        &self,
        account_id: &str,
        href: &str,
        keep: &HashSet<String>,
    ) -> Result<usize> {
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id FROM contacts
                 WHERE account_id = ?1 AND source = 'carddav'
                   AND remote_id >= ?2 || '#' AND remote_id < ?2 || '$'",
            )?;
            let rows = stmt.query_map(params![account_id, href], |r| r.get(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut removed = 0;
        for id in ids.iter().filter(|id| !keep.contains(*id)) {
            removed += self
                .conn
                .execute("DELETE FROM contacts WHERE id = ?1", params![id])?;
        }
        Ok(removed)
    }

    /// How many synced events of an account overlap `[from, to)`.
    pub fn count_remote_events(
        &self,
        account_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE account_id = ?1 AND remote_id != ''
             AND start_at < ?2 AND end_at > ?3",
            params![account_id, to.to_rfc3339(), from.to_rfc3339()],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// How many contacts of one source an account has cached.
    pub fn count_contacts(&self, account_id: &str, source: ContactSource) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM contacts WHERE account_id = ?1 AND source = ?2",
            params![account_id, source.as_db_str()],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Removes Graph-synced contacts of an account whose id is not in `keep`.
    pub fn prune_graph_contacts(&self, account_id: &str, keep: &HashSet<String>) -> Result<usize> {
        self.prune_contacts(account_id, ContactSource::Graph, keep)
    }

    /// Removes synced contacts of one source whose id is not in `keep` (deleted on the server).
    pub fn prune_contacts(
        &self,
        account_id: &str,
        source: ContactSource,
        keep: &HashSet<String>,
    ) -> Result<usize> {
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM contacts WHERE account_id = ?1 AND source = ?2")?;
            let rows = stmt.query_map(params![account_id, source.as_db_str()], |r| {
                r.get::<_, String>(0)
            })?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut removed = 0;
        for id in ids.iter().filter(|id| !keep.contains(*id)) {
            removed += self
                .conn
                .execute("DELETE FROM contacts WHERE id = ?1", params![id])?;
        }
        Ok(removed)
    }

    /// Queues a scheduled mail to be sent at `send_at` (`attempts = 0` distinguishes it from
    /// failed offline retries).
    pub fn outbox_schedule(
        &self,
        id: &str,
        draft: &OutgoingDraft,
        send_at: DateTime<Utc>,
    ) -> Result<()> {
        self.store_scheduled(id, draft, send_at, None)
    }

    /// Park and claim a mail in the same statement, even with no undo delay.
    /// The returned deadline identifies this claim when the GUI hands it off.
    pub fn outbox_park(
        &self,
        id: &str,
        draft: &OutgoingDraft,
        send_at: DateTime<Utc>,
        lease: chrono::Duration,
    ) -> Result<DateTime<Utc>> {
        let until = Utc::now() + lease;
        self.store_scheduled(id, draft, send_at, Some(until))?;
        Ok(until)
    }

    fn store_scheduled(
        &self,
        id: &str,
        draft: &OutgoingDraft,
        send_at: DateTime<Utc>,
        claimed_until: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO outbox
                (id, account_id, draft_json, created_at, attempts, last_error, next_attempt_at,
                 kind, claimed_until)
             VALUES (?1, ?2, ?3, ?4, 0, '', ?5, 'scheduled', ?6)",
            params![
                id,
                draft.account_id,
                serde_json::to_string(draft)?,
                Utc::now().to_rfc3339(),
                send_at.to_rfc3339(),
                claimed_until.map(|at| at.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    /// Extend only our own parked claim. Releasing it first could either
    /// open a race or clear a daemon's claim after a long suspend.
    pub fn outbox_renew_parked(
        &self,
        id: &str,
        until: DateTime<Utc>,
        lease: chrono::Duration,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE outbox SET claimed_until = ?1
             WHERE id = ?2 AND kind = 'scheduled' AND claimed_until = ?3",
            params![(Utc::now() + lease).to_rfc3339(), id, until.to_rfc3339()],
        )? == 1)
    }

    /// Undo leaves the mail on hold until its text is safely back in compose.
    pub fn outbox_cancel_parked(
        &self,
        id: &str,
        until: DateTime<Utc>,
        reason: &str,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE outbox SET kind = 'held', claimed_until = NULL, last_error = ?1
             WHERE id = ?2 AND kind = 'scheduled' AND claimed_until = ?3",
            params![reason, id, until.to_rfc3339()],
        )? == 1)
    }

    /// Queues a mail that could not be sent; retried from `next_attempt_at` on.
    pub fn outbox_add(&self, id: &str, draft: &OutgoingDraft, error: &str) -> Result<()> {
        self.add_failed_mail(id, draft, error, OutboxKind::Retry)
    }

    /// A permanent rejection must never be visible as an automatic retry.
    pub fn outbox_add_held(&self, id: &str, draft: &OutgoingDraft, error: &str) -> Result<()> {
        self.add_failed_mail(id, draft, error, OutboxKind::Held)
    }

    fn add_failed_mail(
        &self,
        id: &str,
        draft: &OutgoingDraft,
        error: &str,
        kind: OutboxKind,
    ) -> Result<()> {
        let now = Utc::now();
        self.conn.execute(
            "INSERT OR REPLACE INTO outbox
                (id, account_id, draft_json, created_at, attempts, last_error, next_attempt_at,
                 kind, claimed_until)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, NULL)",
            params![
                id,
                draft.account_id,
                serde_json::to_string(draft)?,
                now.to_rfc3339(),
                error,
                (now + crate::model::outbox_backoff(1)).to_rfc3339(),
                kind.as_db_str(),
            ],
        )?;
        Ok(())
    }

    pub fn outbox_list(&self) -> Result<Vec<OutboxItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, draft_json, created_at, attempts, last_error, next_attempt_at, kind
             FROM outbox ORDER BY created_at ASC",
        )?;
        let parse = |s: String| {
            DateTime::parse_from_rfc3339(&s)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now())
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, json, created, attempts, last_error, next, kind) = row?;
            let Ok(draft) = serde_json::from_str::<OutgoingDraft>(&json) else {
                continue;
            };
            out.push(OutboxItem {
                id,
                draft,
                created_at: parse(created),
                attempts: attempts.max(0) as u32,
                last_error,
                next_attempt_at: parse(next),
                kind: OutboxKind::from_db_str(&kind),
            });
        }
        Ok(out)
    }

    pub fn outbox_count(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// Records another failed attempt and schedules the next one.
    pub fn outbox_failed_again(&self, id: &str, error: &str) -> Result<()> {
        self.retry_outbox_mail(id, error, None)
    }

    /// Keep a single row even if the process dies during the transition
    /// from the undo window to an offline retry with copied attachments.
    pub fn outbox_retry_parked(&self, id: &str, draft: &OutgoingDraft, error: &str) -> Result<()> {
        self.retry_outbox_mail(id, error, Some(serde_json::to_string(draft)?))
    }

    fn retry_outbox_mail(&self, id: &str, error: &str, draft_json: Option<String>) -> Result<()> {
        let attempts: i64 = self
            .conn
            .query_row(
                "SELECT attempts FROM outbox WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0)
            + 1;
        let next = Utc::now() + crate::model::outbox_backoff(attempts.max(0) as u32);
        self.conn.execute(
            "UPDATE outbox SET attempts = ?1, last_error = ?2, next_attempt_at = ?3,
                kind = 'retry', claimed_until = NULL, draft_json = COALESCE(?5, draft_json)
             WHERE id = ?4",
            params![attempts, error, next.to_rfc3339(), id, draft_json],
        )?;
        Ok(())
    }

    /// Claims a mail for sending, editing or deleting. `false` if another process holds a
    /// claim that has not expired yet (or the mail is gone). The claim lapses after `lease`,
    /// so a process that died mid-send does not block the mail forever.
    pub fn outbox_claim(&self, id: &str, lease: chrono::Duration) -> Result<bool> {
        self.claim_outbox_row(id, lease, None)
    }

    /// The GUI and daemon may both have listed the same due mail. Between
    /// listing and claiming it, the other process could have put it on hold
    /// for editing or already made an attempt. Do not send a stale snapshot.
    pub fn outbox_claim_current(&self, item: &OutboxItem, lease: chrono::Duration) -> Result<bool> {
        self.claim_outbox_row(&item.id, lease, Some(item))
    }

    fn claim_outbox_row(
        &self,
        id: &str,
        lease: chrono::Duration,
        item: Option<&OutboxItem>,
    ) -> Result<bool> {
        let now = Utc::now();
        let n = self.conn.execute(
            "UPDATE outbox SET claimed_until = ?1
             WHERE id = ?2 AND (claimed_until IS NULL OR claimed_until < ?3)
               AND (?4 IS NULL OR (kind = ?4 AND attempts = ?5
                   AND julianday(next_attempt_at) = julianday(?6)
                   AND julianday(created_at) = julianday(?7)))",
            params![
                (now + lease).to_rfc3339(),
                id,
                now.to_rfc3339(),
                item.map(|i| i.kind.as_db_str()),
                item.map(|i| i.attempts),
                item.map(|i| i.next_attempt_at.to_rfc3339()),
                item.map(|i| i.created_at.to_rfc3339()),
            ],
        )?;
        Ok(n == 1)
    }

    /// Gives up a claim without changing anything else.
    pub fn outbox_release(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE outbox SET claimed_until = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Keeps a mail the server rejected until the user edits or deletes it.
    pub fn outbox_hold(&self, id: &str, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE outbox SET kind = 'held', last_error = ?1, attempts = attempts + 1,
                claimed_until = NULL
             WHERE id = ?2",
            params![error, id],
        )?;
        Ok(())
    }

    /// Makes a scheduled or waiting mail due right away.
    pub fn outbox_due_now(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE outbox SET next_attempt_at = ?1, kind = CASE kind WHEN 'held' THEN 'retry'
                ELSE kind END
             WHERE id = ?2",
            params![Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    pub fn outbox_remove(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Whether the reminder for this occurrence (event id + start) was already shown, also in
    /// an earlier session.
    pub fn reminder_fired(&self, event_id: &str, start_at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM reminders_fired WHERE event_id = ?1 AND start_at = ?2",
                params![event_id, start_at.to_rfc3339()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Records the reminder of this occurrence as shown and says whether this call did it:
    /// whoever claims it shows it, so the window and the daemon never both notify.
    pub fn claim_reminder(&self, event_id: &str, start_at: DateTime<Utc>) -> Result<bool> {
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO reminders_fired (event_id, start_at) VALUES (?1, ?2)",
            params![event_id, start_at.to_rfc3339()],
        )?;
        // Old entries are useless: keep the table small.
        let cutoff = (Utc::now() - chrono::Duration::days(14)).to_rfc3339();
        self.conn.execute(
            "DELETE FROM reminders_fired WHERE start_at < ?1",
            params![cutoff],
        )?;
        Ok(inserted == 1)
    }

    pub fn list_events(&self, search: &str) -> Result<Vec<CalendarEvent>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, account_id, remote_id, title, start_at, end_at, location,
                   organizer_name, organizer_email, is_all_day, response_status,
                   body_preview, meeting_url, reminder_minutes
            FROM events
            WHERE end_at >= ?1
            ORDER BY start_at ASC
            "#,
        )?;
        // Recent + upcoming events; the old `LIMIT 300` returned the 300 *oldest* ones, so
        // upcoming events disappeared once enough history had piled up.
        let since = (Utc::now() - chrono::Duration::days(62)).to_rfc3339();
        let rows = stmt.query_map(params![since], |row| {
            let start_s: String = row.get(4)?;
            let end_s: String = row.get(5)?;
            let status_s: String = row.get(10)?;
            Ok(CalendarEvent {
                id: row.get(0)?,
                account_id: row.get(1)?,
                remote_id: row.get(2)?,
                title: row.get(3)?,
                start_at: DateTime::parse_from_rfc3339(&start_s)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                end_at: DateTime::parse_from_rfc3339(&end_s)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                location: row.get(6)?,
                organizer_name: row.get(7)?,
                organizer_email: row.get(8)?,
                is_all_day: row.get::<_, i32>(9)? != 0,
                response_status: EventResponseStatus::from_db_str(&status_s),
                body_preview: row.get(11)?,
                meeting_url: row.get(12)?,
                reminder_minutes: row.get(13)?,
            })
        })?;
        let needle = search.trim().to_lowercase();
        let mut out = Vec::new();
        for r in rows {
            let ev = r?;
            if needle.is_empty()
                || ev.title.to_lowercase().contains(&needle)
                || ev.location.to_lowercase().contains(&needle)
                || ev.organizer_name.to_lowercase().contains(&needle)
                || ev.body_preview.to_lowercase().contains(&needle)
            {
                out.push(ev);
                if out.len() >= 1000 {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn update_event_response(&self, event_id: &str, status: EventResponseStatus) -> Result<()> {
        self.conn.execute(
            "UPDATE events SET response_status = ?1 WHERE id = ?2",
            params![status.as_db_str(), event_id],
        )?;
        Ok(())
    }

    pub fn delete_event(&self, event_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM events WHERE id = ?1", params![event_id])?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Contacts (Graph + Local + Auto-Harvested from Messages)
    // -----------------------------------------------------------------------

    pub fn upsert_contact(&self, ct: &Contact) -> Result<()> {
        self.conn.execute(
            r#"
            INSERT INTO contacts (
                id, account_id, remote_id, display_name, email, phone,
                company, job_title, notes, source
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(id) DO UPDATE SET
                remote_id = excluded.remote_id,
                display_name = excluded.display_name,
                email = excluded.email,
                phone = excluded.phone,
                company = excluded.company,
                job_title = excluded.job_title,
                notes = excluded.notes,
                source = excluded.source
            "#,
            params![
                ct.id,
                ct.account_id,
                ct.remote_id,
                ct.display_name,
                ct.email,
                ct.phone,
                ct.company,
                ct.job_title,
                ct.notes,
                ct.source.as_db_str(),
            ],
        )?;
        // Back by the user's own doing (or from the address book).
        self.conn
            .prepare_cached("DELETE FROM removed_contacts WHERE email = ?1")?
            .execute(params![ct.email.trim()])?;
        Ok(())
    }

    /// [`contact_key`] of every contact there is ([`Self::list_contacts`] stops at some point).
    pub fn contact_keys(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT display_name, email FROM contacts")?;
        let rows = stmt.query_map([], |r| {
            let (name, email): (String, String) = (r.get(0)?, r.get(1)?);
            Ok(contact_key(&name, &email))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn list_contacts(&self, query: &str) -> Result<Vec<Contact>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT id, account_id, remote_id, display_name, email, phone,
                   company, job_title, notes, source
            FROM contacts
            ORDER BY
                CASE source WHEN 'graph' THEN 0 WHEN 'local' THEN 1 ELSE 2 END,
                LOWER(display_name),
                LOWER(email)
            "#,
        )?;
        let rows = stmt.query_map([], contact_from_row)?;
        // Filter first, then cap: limiting in SQL before filtering made contacts beyond the
        // first 400 unfindable by search and autocomplete.
        let needle = query.trim().to_lowercase();
        let mut out = Vec::new();
        for r in rows {
            let ct = r?;
            if needle.is_empty()
                || ct.display_name.to_lowercase().contains(&needle)
                || ct.email.to_lowercase().contains(&needle)
                || ct.company.to_lowercase().contains(&needle)
                || ct.phone.to_lowercase().contains(&needle)
            {
                out.push(ct);
                if out.len() >= 2000 {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// One contact, however many there are ([`Self::list_contacts`] ends at 2000).
    pub fn contact_by_id(&self, contact_id: &str) -> Result<Option<Contact>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, account_id, remote_id, display_name, email, phone,
                        company, job_title, notes, source
                 FROM contacts WHERE id = ?1",
                params![contact_id],
                contact_from_row,
            )
            .optional()?)
    }

    /// Removes a contact. Its address is not collected from mails again
    /// ([`Self::harvest_contacts_from_messages`]) unless it is added anew.
    pub fn delete_contact(&self, contact_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO removed_contacts (email)
             SELECT TRIM(email) FROM contacts WHERE id = ?1 AND TRIM(email) != ''",
            params![contact_id],
        )?;
        tx.execute("DELETE FROM contacts WHERE id = ?1", params![contact_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Populates `Harvested` contacts from synced mail senders so Contacts & Compose Autocomplete
    /// work immediately even on IMAP-only accounts or without Graph `Contacts.Read` consent.
    pub fn harvest_contacts_from_messages(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT DISTINCT m.account_id, m.sender_name, m.sender_email
            FROM messages m
            JOIN folders f ON f.id = m.folder_id
            WHERE m.sender_email LIKE '%@%'
              -- No spammers, and not ourselves (Sent/Drafts are written by the user).
              AND f.role NOT IN ('spam', 'trash', 'sent', 'drafts')
              AND LOWER(m.sender_email) NOT IN (SELECT LOWER(email) FROM accounts)
              AND LOWER(m.sender_email) NOT LIKE 'noreply%'
              AND LOWER(m.sender_email) NOT LIKE 'no-reply%'
              AND LOWER(m.sender_email) NOT LIKE 'do-not-reply%'
              AND LOWER(m.sender_email) NOT LIKE 'donotreply%'
              AND LOWER(m.sender_email) NOT LIKE 'mailer-daemon%'
              AND NOT EXISTS (SELECT 1 FROM removed_contacts r WHERE r.email = TRIM(m.sender_email))
            ORDER BY m.received_at DESC
            LIMIT 200
            "#,
        )?;
        let candidates: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(|r| r.ok())
            .collect();

        let mut added = 0usize;
        for (account_id, name, email) in candidates {
            let clean_email = email.trim().to_ascii_lowercase();
            if clean_email.is_empty() {
                continue;
            }
            let exists: bool = self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM contacts WHERE email = ?1 COLLATE NOCASE)",
                    params![clean_email],
                    |r| r.get::<_, i32>(0),
                )
                .unwrap_or(0)
                != 0;
            if exists {
                continue;
            }
            let display_name = if name.trim().is_empty() {
                clean_email
                    .split('@')
                    .next()
                    .unwrap_or(&clean_email)
                    .to_string()
            } else {
                name.trim().to_string()
            };
            let id = format!("harvest-{clean_email}");
            self.upsert_contact(&Contact {
                id,
                account_id,
                remote_id: String::new(),
                display_name,
                email: clean_email,
                phone: String::new(),
                company: String::new(),
                job_title: String::new(),
                notes: crate::i18n::t("mail.core.contact_harvested_note"),
                source: ContactSource::Harvested,
            })?;
            added += 1;
        }
        Ok(added)
    }

    pub fn record_sent_draft(&self, draft: &OutgoingDraft) -> Result<Message> {
        self.record_local_copy(draft, FolderRole::Sent)
    }

    /// Keeps a draft only in the local cache (the server was unreachable).
    /// Its attachments stay as references to the local files so the draft can be reopened.
    pub fn record_local_draft(&self, draft: &OutgoingDraft) -> Result<Message> {
        self.record_local_copy(draft, FolderRole::Drafts)
    }

    fn record_local_copy(&self, draft: &OutgoingDraft, role: FolderRole) -> Result<Message> {
        let account = self
            .list_accounts()?
            .into_iter()
            .find(|a| a.id == draft.account_id)
            .ok_or_else(|| CoreError::NotFound(draft.account_id.clone()))?;

        let (suffix, remote) = match role {
            FolderRole::Drafts => ("drafts", "Drafts"),
            _ => ("sent", "Sent"),
        };
        let sent_folder = match self.folder_by_role(&account.id, role)? {
            Some(f) => f.id,
            None => {
                let id = format!("{}-{suffix}", account.id);
                self.upsert_folder(&Folder {
                    id: id.clone(),
                    account_id: account.id.clone(),
                    name: remote.into(),
                    remote_name: remote.into(),
                    role,
                    unread_count: 0,
                })?;
                id
            }
        };
        let msg_uuid = Uuid::new_v4();
        let attachments = if role == FolderRole::Drafts {
            draft
                .attachments
                .iter()
                .enumerate()
                .map(|(idx, path)| {
                    let p = Path::new(path);
                    Attachment {
                        id: format!("msg-{msg_uuid}:att:{idx}"),
                        filename: p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                            .unwrap_or_else(|| crate::i18n::t("mail.core.attachment_name")),
                        mime_type: "application/octet-stream".into(),
                        size_bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                        local_path: Some(path.clone()),
                    }
                })
                .collect()
        } else {
            vec![]
        };

        let snippet: String = draft
            .body_text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(140)
            .collect();

        let msg = Message {
            id: format!("msg-{suffix}-{msg_uuid}"),
            account_id: account.id,
            account_protocol: account.protocol,
            folder_id: sent_folder,
            folder_role: role,
            remote_uid: format!("LOCAL-{}", Uuid::new_v4()),
            sender_name: account.name,
            sender_email: account.email,
            recipients: draft.to.clone(),
            subject: if draft.subject.trim().is_empty() {
                crate::model::no_subject_label()
            } else {
                draft.subject.trim().to_string()
            },
            snippet,
            body_text: draft.body_text.clone(),
            body_html: None,
            received_at: Utc::now(),
            unread: false,
            flagged: false,
            attachments,
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        };
        self.upsert_message_details(
            &msg,
            None,
            (role == FolderRole::Drafts).then_some(draft),
            false,
        )?;
        // Our reply belongs to the mail it answers, whatever its subject became.
        if let Some(orig) = draft.in_reply_to.clone() {
            let orig = self.local_reply_ref(&msg.account_id, orig)?;
            crate::threads::join(&self.conn, &msg.id, &orig)?;
        }
        Ok(msg)
    }

    pub fn counts(&self) -> Result<MailboxCounts> {
        let count = |sql: &str| self.conn.query_row(sql, [], |r| r.get::<_, i64>(0));
        let unread_inbox = count(SQL_COUNT_UNREAD_INBOX)?;
        let flagged_total = count(SQL_COUNT_FLAGGED)?;
        let drafts_total = count(SQL_COUNT_DRAFTS)?;
        let sent_total = count(SQL_COUNT_SENT)?;

        Ok(MailboxCounts {
            unread_inbox: unread_inbox.max(0) as usize,
            flagged_total: flagged_total.max(0) as usize,
            drafts_total: drafts_total.max(0) as usize,
            sent_total: sent_total.max(0) as usize,
        })
    }
}

/// How often loading the attachments of a mail is tried.
const MAX_ATTACHMENT_FAILURES: i64 = 50;

fn replace_attachments(
    conn: &Connection,
    message_id: &str,
    attachments: &[Attachment],
) -> Result<()> {
    conn.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![message_id],
    )?;
    for att in attachments {
        conn.execute(
            "INSERT INTO attachments (id, message_id, filename, mime_type, size_bytes, local_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                att.id,
                message_id,
                att.filename,
                att.mime_type,
                att.size_bytes as i64,
                att.local_path,
            ],
        )?;
    }
    Ok(())
}

/// The mail list query of [`MailStore::query_message_headers_limited`] and its parameters.
fn header_list_sql(
    selection: &FolderSelection,
    filter: ListFilter,
    search_query: &str,
    limit: usize,
) -> (String, Vec<String>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();

    // `in:` names the folder to search: search that one, not the one that is open.
    let folder_named = search_names_folder(search_query);
    match selection {
        _ if folder_named => {}
        FolderSelection::UnifiedInbox => {
            clauses.push("f.role = 'inbox'".into());
        }
        FolderSelection::UnifiedFlagged => {
            clauses.push("m.flagged = 1".into());
            clauses.push("f.role != 'trash'".into());
        }
        FolderSelection::UnifiedSent => {
            clauses.push("f.role = 'sent'".into());
        }
        FolderSelection::UnifiedDrafts => {
            clauses.push("f.role = 'drafts'".into());
        }
        FolderSelection::UnifiedArchive => {
            clauses.push("f.role = 'archive'".into());
        }
        FolderSelection::UnifiedTrash => {
            clauses.push("f.role = 'trash'".into());
        }
        FolderSelection::AccountInbox(acc_id) => {
            clauses.push("m.account_id = ?".into());
            binds.push(acc_id.clone());
            clauses.push("f.role = 'inbox'".into());
        }
        FolderSelection::CustomFolder { folder_id, .. } => {
            clauses.push("m.folder_id = ?".into());
            binds.push(folder_id.clone());
        }
    }

    match filter {
        ListFilter::All => {}
        ListFilter::Unread => clauses.push("m.unread = 1".into()),
        ListFilter::Flagged => clauses.push("m.flagged = 1".into()),
    }

    apply_search_query(search_query, &mut clauses, &mut binds);

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };

    let sql = format!(
        r#"
        SELECT
            m.id, m.account_id, a.protocol, m.folder_id, f.role, m.remote_uid,
            m.sender_name, m.sender_email, m.subject, m.snippet,
            m.received_at, m.unread, m.flagged,
            (SELECT COUNT(*) FROM attachments att WHERE att.message_id = m.id),
            CASE WHEN f.role IN ('sent', 'drafts') THEN m.recipients_json ELSE '[]' END
        FROM messages m
        JOIN accounts a ON a.id = m.account_id
        JOIN folders f ON f.id = m.folder_id
        {where_sql}
        ORDER BY m.received_at DESC
        LIMIT {limit}
        "#
    );
    (sql, binds)
}

/// A search operator: the lower-cased key (German aliases mapped) and its value.
fn search_operator(tok: &str) -> Option<(&'static str, &str)> {
    let (key, val) = tok.split_once(':')?;
    let key = match key.to_lowercase().as_str() {
        "from" | "von" => "from",
        "to" | "an" => "to",
        "subject" | "betreff" => "subject",
        "has" | "hat" => "has",
        "is" | "ist" => "is",
        "before" | "vor" => "before",
        "after" | "nach" => "after",
        "in" | "folder" | "ordner" => "in",
        _ => return None,
    };
    let v = val.trim_matches('"').trim();
    // "Re:" or "An:" alone is text, not an operator without a value.
    (!v.is_empty()).then_some((key, v))
}

/// True when the search names a folder (`in:`), which then replaces the open folder.
fn search_names_folder(raw: &str) -> bool {
    split_search_tokens(raw.trim())
        .iter()
        .any(|t| matches!(search_operator(t), Some(("in", _))))
}

/// `%value%` for `LIKE … ESCAPE '\'`, Unicode-folded, with `%`, `_` and `\` matched literally.
fn like_pattern(v: &str) -> String {
    let mut out = String::from("%");
    for c in v.to_lowercase().chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// Parses structured search operators (`from:`, `to:`, `subject:`, `has:attachment`,
/// `is:unread`, `is:read`, `is:flagged`, `before:`, `after:`, `in:`/`folder:`) plus free-text
/// FTS5 terms into SQL WHERE clauses + bound parameters. Dates are local days: `after:` from
/// the start of that day, `before:` up to (not including) it. A date that cannot be read
/// matches nothing rather than being ignored.
fn apply_search_query(raw: &str, clauses: &mut Vec<String>, binds: &mut Vec<String>) {
    let tokens = split_search_tokens(raw.trim());
    let mut free_terms: Vec<String> = Vec::new();
    for tok in tokens {
        let Some((key, v)) = search_operator(&tok) else {
            free_terms.push(tok);
            continue;
        };
        match key {
            "from" => {
                clauses.push(
                    "vx_fold(m.sender_name || ' ' || m.sender_email) LIKE ? ESCAPE '\\'".into(),
                );
                binds.push(like_pattern(v));
            }
            "to" => {
                clauses.push("vx_fold(m.recipients_json) LIKE ? ESCAPE '\\'".into());
                binds.push(like_pattern(v));
            }
            "subject" => {
                clauses.push("vx_fold(m.subject) LIKE ? ESCAPE '\\'".into());
                binds.push(like_pattern(v));
            }
            "has" => match v.to_lowercase().as_str() {
                "attachment" | "attachments" | "anhang" | "file" => clauses.push(
                    "EXISTS (SELECT 1 FROM attachments att WHERE att.message_id = m.id)".into(),
                ),
                "invite" | "termin" => clauses.push("m.invite_json IS NOT NULL".into()),
                _ => free_terms.push(tok),
            },
            "is" => match v.to_lowercase().as_str() {
                "unread" | "ungelesen" => clauses.push("m.unread = 1".into()),
                "read" | "gelesen" => clauses.push("m.unread = 0".into()),
                "flagged" | "starred" | "stern" | "markiert" => {
                    clauses.push("m.flagged = 1".into())
                }
                _ => free_terms.push(tok),
            },
            "before" | "after" => match parse_search_date(v).and_then(local_day_start) {
                Some(iso) => {
                    clauses.push(if key == "before" {
                        "m.received_at < ?".into()
                    } else {
                        "m.received_at >= ?".into()
                    });
                    binds.push(iso);
                }
                None => clauses.push("0".into()),
            },
            _ => {
                clauses.push("(vx_fold(f.name) LIKE ? ESCAPE '\\' OR f.role = ?)".into());
                binds.push(like_pattern(v));
                binds.push(v.to_lowercase());
            }
        }
    }
    if let Some(q) = build_fts_query(&free_terms.join(" ")) {
        clauses.push(
            "m.id IN (SELECT message_id FROM messages_fts WHERE messages_fts MATCH ?)".into(),
        );
        binds.push(q);
    }
}

/// What a server-side search can use of a search: its free text and the sender, recipient
/// and subject operators (the others only narrow the local list).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ServerSearchTerms {
    pub text: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub subject: Vec<String>,
}

impl ServerSearchTerms {
    pub fn parse(raw: &str) -> Self {
        let mut out = Self::default();
        let mut text = Vec::new();
        for tok in split_search_tokens(raw.trim()) {
            match search_operator(&tok) {
                Some(("from", v)) => out.from.push(v.to_string()),
                Some(("to", v)) => out.to.push(v.to_string()),
                Some(("subject", v)) => out.subject.push(v.to_string()),
                Some(_) => {}
                None => text.push(tok.trim_matches('"').to_string()),
            }
        }
        out.text = text.join(" ");
        out
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().chars().count() < 2
            && self.from.is_empty()
            && self.to.is_empty()
            && self.subject.is_empty()
    }
}

/// Splits search input into tokens, keeping quoted strings (`from:"Anna Weber"`) intact.
fn split_search_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_search_date(raw: &str) -> Option<chrono::NaiveDate> {
    ["%Y-%m-%d", "%d.%m.%Y", "%Y/%m/%d", "%d.%m.%y"]
        .iter()
        .find_map(|f| chrono::NaiveDate::parse_from_str(raw, f).ok())
}

/// The UTC instant (as stored) at which `date` starts in local time.
fn local_day_start(date: chrono::NaiveDate) -> Option<String> {
    use chrono::TimeZone;
    let local = chrono::Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0)?)
        .earliest()?;
    Some(local.with_timezone(&Utc).to_rfc3339())
}

/// Converts user search text into a safe FTS5 prefix query (e.g. `anna roadmap` -> `"anna"* AND "roadmap"*`).
/// The index splits words at punctuation, so a word with some in it is searched as a phrase
/// (`10,50` -> `"10 50"*`).
fn build_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|tok| {
            let clean: String = tok
                .chars()
                // Loose accents (`u` + U+0308) belong to the letter; the index drops them.
                .filter(|c| !matches!(c, '\u{300}'..='\u{36F}'))
                .map(|c| if c.is_alphanumeric() { c } else { ' ' })
                .collect();
            let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
            // A token without letters/digits ("-", "…") tokenizes to nothing in FTS5 and
            // would make the whole AND query match nothing.
            if clean.is_empty() {
                None
            } else {
                Some(format!("\"{clean}\"*"))
            }
        })
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fixtures::seed_mailbox;

    #[test]
    fn cached_html_in_plain_bodies_is_repaired_once() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let (msg, _) = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap()
            .first()
            .cloned()
            .unwrap();
        let mut full = store.get_message(&msg.id).unwrap().unwrap();
        full.body_text =
            "  <div class=\"x\"><table><tr><td>Passkeyzauber</td></tr></table></div>".into();
        full.body_html = None;
        full.snippet = full.body_text.clone();
        store.upsert_message(&full).unwrap();
        store.conn.execute_batch("PRAGMA user_version = 0").unwrap();
        store.init_schema().unwrap();

        let fixed = store.get_message(&msg.id).unwrap().unwrap();
        assert_eq!(fixed.body_text.trim(), "Passkeyzauber");
        assert_eq!(fixed.snippet, "Passkeyzauber");
        assert!(fixed.body_html.unwrap().contains("<table>"));
        let hits = |q: &str| {
            store
                .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, q)
                .unwrap()
                .len()
        };
        assert_eq!(hits("Passkeyzauber"), 1);
        assert_eq!(hits("acr"), 0);
        let fts_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        let msg_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_rows, msg_rows);
    }

    /// The steps of `EXPLAIN QUERY PLAN` for `sql`, one per line.
    fn query_plan(store: &MailStore, sql: &str, binds: &[String]) -> String {
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let steps: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(3))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        steps.join("\n")
    }

    /// A step that reads every row of the messages table itself (not one of its indexes).
    fn scans_messages_table(plan: &str) -> bool {
        plan.lines()
            .any(|l| matches!(l.trim(), "SCAN m" | "SCAN messages"))
    }

    #[test]
    fn refresh_queries_use_indexes_instead_of_walking_the_cache() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        for (selection, filter) in [
            (FolderSelection::UnifiedInbox, ListFilter::All),
            (FolderSelection::UnifiedInbox, ListFilter::Unread),
            (FolderSelection::UnifiedSent, ListFilter::All),
            (FolderSelection::UnifiedDrafts, ListFilter::All),
            (FolderSelection::UnifiedFlagged, ListFilter::All),
            (
                FolderSelection::AccountInbox("fx-imap".into()),
                ListFilter::All,
            ),
        ] {
            let (sql, binds) = header_list_sql(&selection, filter, "", DEFAULT_LIST_LIMIT);
            let plan = query_plan(&store, &sql, &binds);
            assert!(
                !plan.contains("TEMP B-TREE FOR ORDER BY") && !scans_messages_table(&plan),
                "{selection:?}/{filter:?} sorts or scans all mails:\n{plan}"
            );
        }
        for sql in [
            SQL_LIST_FOLDERS,
            SQL_ACCOUNT_UNREAD_COUNTS,
            SQL_COUNT_UNREAD_INBOX,
            SQL_COUNT_FLAGGED,
            SQL_COUNT_DRAFTS,
            SQL_COUNT_SENT,
            SQL_RULES_UNCHECKED,
        ] {
            let plan = query_plan(&store, sql, &[]);
            assert!(
                !scans_messages_table(&plan),
                "{sql}\nscans all mails:\n{plan}"
            );
            // Counting must not have to open the rows (they hold the bodies).
            assert!(
                plan.lines()
                    .filter(|l| l.contains(" m ") || l.contains(" messages "))
                    .all(|l| l.contains("COVERING INDEX")),
                "{sql}\nreads mail rows:\n{plan}"
            );
        }

        // The counters still say what the mails say.
        let inbox = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::Unread, "")
            .unwrap();
        let mut expected: HashMap<String, usize> = HashMap::new();
        for (m, _) in &inbox {
            *expected.entry(m.account_id.clone()).or_default() += 1;
        }
        assert!(!expected.is_empty());
        assert_eq!(store.account_unread_counts().unwrap(), expected);
        assert_eq!(store.counts().unwrap().unread_inbox, inbox.len());
        let unread_by_folder: usize = store
            .list_folders()
            .unwrap()
            .iter()
            .filter(|f| f.role == FolderRole::Inbox)
            .map(|f| f.unread_count)
            .sum();
        assert_eq!(unread_by_folder, inbox.len());
    }

    #[test]
    fn folders_for_selection_and_their_sync_state() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let inboxes = store
            .folders_for_selection(&FolderSelection::UnifiedInbox)
            .unwrap();
        assert!(inboxes.len() >= 2);
        assert!(inboxes.iter().all(|f| f.role == FolderRole::Inbox));
        let one = store
            .folders_for_selection(&FolderSelection::AccountInbox(
                inboxes[0].account_id.clone(),
            ))
            .unwrap();
        assert_eq!(one.len(), 1);
        assert!(store
            .folders_for_selection(&FolderSelection::UnifiedFlagged)
            .unwrap()
            .is_empty());
        assert_eq!(store.folder_loaded_from(&inboxes[0].id).unwrap(), None);
        let from = parse_search_date("2026-03-01")
            .and_then(|d| d.and_hms_opt(8, 0, 0))
            .map(|d| d.and_utc());
        store.set_folder_loaded_from(&inboxes[0].id, from).unwrap();
        assert_eq!(store.folder_loaded_from(&inboxes[0].id).unwrap(), from);
        let limited = store
            .query_message_headers_limited(&FolderSelection::UnifiedInbox, ListFilter::All, "", 1)
            .unwrap();
        assert_eq!(limited.len(), 1);
        store.set_folder_status_key(&inboxes[0].id, "3:17").unwrap();
        assert_eq!(
            store.folder_status_key(&inboxes[0].id).unwrap().as_deref(),
            Some("3:17")
        );
    }

    #[test]
    fn conversation_links_replies_by_subject_and_headers() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let inbox = store
            .query_message_headers(
                &FolderSelection::AccountInbox("fx-imap".into()),
                ListFilter::All,
                "",
            )
            .unwrap();
        let orig = inbox[0].0.clone();
        assert!(store.conversation_of(&orig.id, 30).unwrap().is_empty());

        // Our reply lands in "Gesendet", linked to the mail it answers whatever its subject.
        let reply = OutgoingDraft {
            account_id: orig.account_id.clone(),
            to: vec![orig.sender_email.clone()],
            subject: "Kurze Rückfrage".into(),
            body_text: "Danke!".into(),
            in_reply_to: Some(orig.id.clone()),
            ..Default::default()
        };
        store.record_sent_draft(&reply).unwrap();
        let conv = store.conversation_of(&orig.id, 30).unwrap();
        assert_eq!(conv.len(), 1);
        assert_eq!(conv[0].folder_role, FolderRole::Sent);
        let back = store.conversation_of(&conv[0].id, 30).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].id, orig.id);

        // Header link even with a changed subject.
        store.set_thread_headers(&orig.id, "root@x.de", "").unwrap();
        let other = inbox[1].0.clone();
        assert!(store.conversation_of(&other.id, 30).unwrap().is_empty());
        store
            .set_thread_headers(&other.id, "child@x.de", "root@x.de")
            .unwrap();
        let conv = store.conversation_of(&orig.id, 30).unwrap();
        assert_eq!(conv.len(), 2);
        assert!(conv.iter().any(|m| m.id == other.id));
    }

    #[test]
    fn outbox_queue_round_trip() {
        let store = MailStore::open_in_memory().unwrap();
        let draft = OutgoingDraft {
            account_id: "acc".into(),
            to: vec!["a@b.de".into()],
            subject: "Hallo".into(),
            ..Default::default()
        };
        assert_eq!(store.outbox_count().unwrap(), 0);
        store.outbox_add("o1", &draft, "offline").unwrap();
        let items = store.outbox_list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].draft, draft);
        assert_eq!(items[0].attempts, 1);
        assert!(items[0].next_attempt_at > Utc::now());
        store.outbox_failed_again("o1", "still offline").unwrap();
        let item = store.outbox_list().unwrap().remove(0);
        assert_eq!(item.attempts, 2);
        assert_eq!(item.last_error, "still offline");
        store.outbox_remove("o1").unwrap();
        assert_eq!(store.outbox_count().unwrap(), 0);
    }

    #[test]
    fn scheduled_mails_wait_for_their_time_even_when_forced() {
        let store = MailStore::open_in_memory().unwrap();
        let draft = OutgoingDraft {
            account_id: "acc".into(),
            to: vec!["a@b.de".into()],
            subject: "Später".into(),
            ..Default::default()
        };
        let now = Utc::now();
        store
            .outbox_schedule("sched", &draft, now + chrono::Duration::days(7))
            .unwrap();
        store.outbox_add("retry", &draft, "offline").unwrap();
        let items = store.outbox_list().unwrap();
        let get = |id: &str| items.iter().find(|i| i.id == id).unwrap();
        assert_eq!(get("sched").kind, OutboxKind::Scheduled);
        assert_eq!(get("retry").kind, OutboxKind::Retry);
        // "Send now" retries the offline mail early, but not next week's.
        assert!(get("retry").should_send(now, true));
        assert!(!get("retry").should_send(now, false));
        assert!(!get("sched").should_send(now, true));
        assert!(get("sched").should_send(now + chrono::Duration::days(8), false));

        // A rejection keeps it, out of the automatic runs; "send" on it makes it due again.
        store.outbox_hold("sched", "550 mailbox unknown").unwrap();
        let held = store
            .outbox_list()
            .unwrap()
            .into_iter()
            .find(|i| i.id == "sched")
            .unwrap();
        assert_eq!(held.kind, OutboxKind::Held);
        assert_eq!(held.last_error, "550 mailbox unknown");
        assert!(!held.should_send(now + chrono::Duration::days(8), true));
        store.outbox_due_now("sched").unwrap();
        let again = store
            .outbox_list()
            .unwrap()
            .into_iter()
            .find(|i| i.id == "sched")
            .unwrap();
        assert!(again.should_send(Utc::now(), false));
    }

    #[test]
    fn search_folds_umlauts_escapes_like_and_reads_operators() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let mut msg = store.get_message("msg-1").unwrap().unwrap();
        msg.id = "m-umlaut".into();
        msg.remote_uid = "u-umlaut".into();
        msg.sender_name = "JÖRG MÜLLER".into();
        msg.subject = "Rabatt 100% sicher".into();
        msg.attachments.clear();
        store.upsert_message(&msg).unwrap();
        let q = |query: &str| {
            store
                .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, query)
                .unwrap()
                .into_iter()
                .map(|(m, _)| m.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(q("from:müller"), vec!["m-umlaut"]);
        assert_eq!(q("subject:100%"), vec!["m-umlaut"]);
        assert!(
            q("subject:1_0").is_empty(),
            "_ is a character, not a wildcard"
        );
        assert!(
            q("before:gestern").is_empty(),
            "an unreadable date matches nothing"
        );
        // "Re:" alone is text, not an empty operator that is dropped.
        assert_eq!(
            ServerSearchTerms::parse("Re: von:anna betreff:Q1 is:unread"),
            ServerSearchTerms {
                text: "Re:".into(),
                from: vec!["anna".into()],
                to: Vec::new(),
                subject: vec!["Q1".into()],
            }
        );
        // in: searches the named folder even while another one is open.
        let in_sent = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "in:sent")
            .unwrap();
        assert!(in_sent
            .iter()
            .all(|(m, _)| m.folder_role == FolderRole::Sent));
        // before: is exclusive, after: inclusive, both in local days.
        let day = msg.received_at.with_timezone(&chrono::Local).date_naive();
        let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
        assert!(q(&format!("from:müller after:{}", fmt(day))).contains(&"m-umlaut".to_string()));
        assert!(q(&format!("from:müller before:{}", fmt(day))).is_empty());
        let next = day + chrono::Duration::days(1);
        assert!(q(&format!("from:müller before:{}", fmt(next))).contains(&"m-umlaut".to_string()));
    }

    #[test]
    fn rules_see_each_mail_once() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let fresh = store.rules_unchecked_ids().unwrap();
        assert!(!fresh.is_empty(), "mails cached on a new database are new");
        store.mark_rules_checked(&fresh).unwrap();
        assert!(store.rules_unchecked_ids().unwrap().is_empty());
        // Re-syncing a known mail does not make it new again.
        let msg = store.get_message("msg-1").unwrap().unwrap();
        store.set_unread(&msg.id, true).unwrap();
        assert!(store.rules_unchecked_ids().unwrap().is_empty());
    }

    #[test]
    fn an_expired_undo_window_cannot_steal_a_daemons_claim() {
        let store = MailStore::open_in_memory().unwrap();
        let draft = OutgoingDraft::default();
        let lease = chrono::Duration::minutes(10);
        let until = store
            .outbox_park("mail", &draft, Utc::now(), lease)
            .unwrap();
        assert!(!store.outbox_claim("mail", lease).unwrap());
        assert!(store.outbox_cancel_parked("mail", until, "undo").unwrap());
        assert!(!store.outbox_renew_parked("mail", until, lease).unwrap());
        assert_eq!(store.outbox_list().unwrap()[0].kind, OutboxKind::Held);

        let expired = store
            .outbox_park("other", &draft, Utc::now(), chrono::Duration::seconds(-1))
            .unwrap();
        assert!(store.outbox_claim("other", lease).unwrap());
        assert!(!store.outbox_renew_parked("other", expired, lease).unwrap());
        assert!(!store
            .outbox_cancel_parked("other", expired, "undo")
            .unwrap());
        assert!(!store.outbox_claim("other", lease).unwrap());
    }

    #[test]
    fn stale_outbox_snapshots_cannot_send_mail_held_for_editing_or_rescheduled() {
        let store = MailStore::open_in_memory().unwrap();
        let draft = OutgoingDraft::default();
        let lease = chrono::Duration::minutes(10);
        store.outbox_schedule("mail", &draft, Utc::now()).unwrap();
        let old = store.outbox_list().unwrap().remove(0);
        assert!(store.outbox_claim_current(&old, lease).unwrap());
        store.outbox_hold("mail", "editing").unwrap();
        assert!(!store.outbox_claim_current(&old, lease).unwrap());
        store
            .outbox_schedule("mail", &draft, Utc::now() + chrono::Duration::hours(2))
            .unwrap();
        assert!(!store.outbox_claim_current(&old, lease).unwrap());

        let current = store.outbox_list().unwrap().remove(0);
        assert!(store.outbox_claim_current(&current, lease).unwrap());
        store.outbox_failed_again("mail", "offline").unwrap();
        assert!(!store.outbox_claim_current(&current, lease).unwrap());
    }

    #[test]
    fn an_outbox_claim_is_exclusive_until_released_or_expired() {
        let store = MailStore::open_in_memory().unwrap();
        let draft = OutgoingDraft {
            account_id: "acc".into(),
            to: vec!["a@b.de".into()],
            ..Default::default()
        };
        store.outbox_add("o1", &draft, "offline").unwrap();
        let lease = chrono::Duration::minutes(10);
        assert!(store.outbox_claim("o1", lease).unwrap());
        assert!(
            !store.outbox_claim("o1", lease).unwrap(),
            "second sender must back off"
        );
        store.outbox_release("o1").unwrap();
        assert!(store.outbox_claim("o1", lease).unwrap());
        // A failed attempt frees it for the next run.
        store.outbox_failed_again("o1", "offline").unwrap();
        assert!(store
            .outbox_claim("o1", chrono::Duration::seconds(-1))
            .unwrap());
        // An expired claim (its holder died) can be taken over.
        assert!(store.outbox_claim("o1", lease).unwrap());
        assert!(!store.outbox_claim("missing", lease).unwrap());
    }

    #[test]
    fn old_outbox_rows_are_migrated_to_kinds() {
        let path = std::env::temp_dir().join(format!("vexel-outbox-{}.db", uuid::Uuid::new_v4()));
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE outbox (
                    id TEXT PRIMARY KEY, account_id TEXT NOT NULL, draft_json TEXT NOT NULL,
                    created_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT NOT NULL DEFAULT '', next_attempt_at TEXT NOT NULL);",
            )
            .unwrap();
            let json = serde_json::to_string(&OutgoingDraft {
                account_id: "a".into(),
                ..Default::default()
            })
            .unwrap();
            for (id, attempts, err) in [("s", 0, ""), ("r", 2, "offline")] {
                conn.execute(
                    "INSERT INTO outbox VALUES (?1, 'a', ?2, '2026-01-01T00:00:00Z', ?3, ?4,
                        '2030-01-01T00:00:00Z')",
                    params![id, json, attempts, err],
                )
                .unwrap();
            }
        }
        let store = MailStore::open(&path).unwrap();
        let items = store.outbox_list().unwrap();
        let kind = |id: &str| items.iter().find(|i| i.id == id).map(|i| i.kind);
        assert_eq!(kind("s"), Some(OutboxKind::Scheduled));
        assert_eq!(kind("r"), Some(OutboxKind::Retry));
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// The schema of a cache written before conversations, flag sync state and DAV sync
    /// state were stored (`user_version = 1`), as `init_schema` built it then.
    pub(crate) const SCHEMA_V1: &str = r#"
        CREATE TABLE accounts (id TEXT PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL,
            protocol TEXT NOT NULL, host TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1);
        CREATE TABLE folders (id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            name TEXT NOT NULL, remote_name TEXT NOT NULL DEFAULT '', role TEXT NOT NULL,
            uid_validity INTEGER, status_key TEXT);
        CREATE TABLE messages (id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            folder_id TEXT NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
            remote_uid TEXT NOT NULL, sender_name TEXT NOT NULL, sender_email TEXT NOT NULL,
            recipients_json TEXT NOT NULL, subject TEXT NOT NULL, snippet TEXT NOT NULL,
            body_text TEXT NOT NULL, body_html TEXT, html_synced INTEGER NOT NULL DEFAULT 0,
            received_at TEXT NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
            flagged INTEGER NOT NULL DEFAULT 0, invite_json TEXT, reply_to_json TEXT,
            crypto_json TEXT, list_unsubscribe TEXT, raw_headers TEXT,
            rules_checked INTEGER NOT NULL DEFAULT 0, fts_rowid INTEGER);
        CREATE INDEX idx_messages_folder_time ON messages(folder_id, received_at DESC);
        CREATE INDEX idx_messages_account_time ON messages(account_id, received_at DESC);
        CREATE INDEX idx_messages_remote_uid ON messages(account_id, folder_id, remote_uid);
        CREATE TABLE attachments (id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            filename TEXT NOT NULL, mime_type TEXT NOT NULL, size_bytes INTEGER NOT NULL,
            local_path TEXT);
        CREATE INDEX idx_attachments_message ON attachments(message_id);
        CREATE VIRTUAL TABLE messages_fts USING fts5(message_id UNINDEXED, sender_name,
            sender_email, subject, body_text);
        CREATE TABLE sync_state (
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            folder_id TEXT NOT NULL, delta_link TEXT NOT NULL,
            PRIMARY KEY (account_id, folder_id));
        CREATE TABLE events (id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            remote_id TEXT NOT NULL, title TEXT NOT NULL, start_at TEXT NOT NULL,
            end_at TEXT NOT NULL, location TEXT NOT NULL DEFAULT '',
            organizer_name TEXT NOT NULL DEFAULT '', organizer_email TEXT NOT NULL DEFAULT '',
            is_all_day INTEGER NOT NULL DEFAULT 0, response_status TEXT NOT NULL DEFAULT 'none',
            body_preview TEXT NOT NULL DEFAULT '', meeting_url TEXT, reminder_minutes INTEGER);
        CREATE INDEX idx_events_start ON events(start_at ASC);
        CREATE TABLE contacts (id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            remote_id TEXT NOT NULL DEFAULT '', display_name TEXT NOT NULL, email TEXT NOT NULL,
            phone TEXT NOT NULL DEFAULT '', company TEXT NOT NULL DEFAULT '',
            job_title TEXT NOT NULL DEFAULT '', notes TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT 'local');
        CREATE INDEX idx_contacts_email ON contacts(email COLLATE NOCASE);
        CREATE TABLE outbox (id TEXT PRIMARY KEY, account_id TEXT NOT NULL,
            draft_json TEXT NOT NULL, created_at TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT NOT NULL DEFAULT '',
            next_attempt_at TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'retry',
            claimed_until TEXT);
        CREATE TABLE reminders_fired (event_id TEXT NOT NULL, start_at TEXT NOT NULL,
            PRIMARY KEY (event_id, start_at));
        CREATE TABLE message_thread_headers (
            message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
            rfc_message_id TEXT NOT NULL, refs TEXT NOT NULL DEFAULT '');
        PRAGMA user_version = 1;
    "#;

    /// A cache file as the version before wrote it, with one IMAP account, its folders and
    /// `mails` (`(id, folder, uid, sender, subject, received, unread, flagged)`).
    #[allow(clippy::type_complexity)]
    pub(crate) fn v1_cache(
        mails: &[(&str, &str, &str, &str, &str, &str, bool, bool)],
    ) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("vexel-v1-{}.db", uuid::Uuid::new_v4()));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts VALUES ('a', 'Me', 'me@example.org', 'imap',
                'imap.example.org:993', 1);
             INSERT INTO folders VALUES ('a:inbox', 'a', 'INBOX', 'INBOX', 'inbox', 7, NULL);
             INSERT INTO folders VALUES ('a:sent', 'a', 'Sent', 'Sent', 'sent', 7, NULL);
             INSERT INTO folders VALUES ('a:kunden', 'a', 'Kunden', 'Kunden', 'custom', 3,
                '4:9:1');",
        )
        .unwrap();
        for (i, (id, folder, uid, sender, subject, received, unread, flagged)) in
            mails.iter().enumerate()
        {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_id, remote_uid, sender_name,
                    sender_email, recipients_json, subject, snippet, body_text, html_synced,
                    received_at, unread, flagged, rules_checked, fts_rowid)
                 VALUES (?1, 'a', ?2, ?3, ?4, ?4, '[\"me@example.org\"]', ?5, 'snip', 'body', 1,
                    ?6, ?7, ?8, 1, ?9)",
                params![
                    id,
                    folder,
                    uid,
                    sender,
                    subject,
                    received,
                    i32::from(*unread),
                    i32::from(*flagged),
                    i as i64 + 1
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages_fts (rowid, message_id, sender_name, sender_email, subject,
                    body_text) VALUES (?1, ?2, ?3, ?3, ?4, 'body')",
                params![i as i64 + 1, id, sender, subject],
            )
            .unwrap();
        }
        path
    }

    /// Every table and index with its columns, to compare a migrated cache with a new one.
    fn schema_of(store: &MailStore) -> Vec<(String, Vec<String>)> {
        let names: Vec<String> = {
            let mut stmt = store
                .conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type IN ('table', 'index')
                     AND name NOT LIKE 'messages_fts_%' AND name NOT LIKE 'sqlite_%'
                     ORDER BY name",
                )
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.collect::<std::result::Result<_, _>>().unwrap()
        };
        names
            .into_iter()
            .map(|name| {
                let mut cols: Vec<String> = Vec::new();
                for pragma in ["table_info", "index_info"] {
                    let mut stmt = store
                        .conn
                        .prepare(&format!("SELECT name FROM pragma_{pragma}(?1)"))
                        .unwrap();
                    let rows = stmt
                        .query_map(params![name], |r| r.get::<_, Option<String>>(0))
                        .unwrap();
                    cols.extend(rows.map(|r| r.unwrap().unwrap_or_default()));
                }
                cols.sort();
                (name, cols)
            })
            .collect()
    }

    #[test]
    fn a_cache_of_the_previous_version_gets_its_conversations_worked_out_once() {
        let path = v1_cache(&[
            // Monthly invoices of two shops: one conversation by the old subject rule.
            (
                "i1",
                "a:inbox",
                "1",
                "billing@shop-one.example",
                "Rechnung",
                "2026-10-01T08:00:00+00:00",
                false,
                false,
            ),
            (
                "i2",
                "a:inbox",
                "2",
                "rechnung@shop-two.example",
                "Rechnung",
                "2026-10-03T08:00:00+00:00",
                true,
                false,
            ),
            (
                "i3",
                "a:inbox",
                "3",
                "billing@shop-one.example",
                "Rechnung",
                "2026-11-01T08:00:00+00:00",
                true,
                true,
            ),
            // A reply chain by headers, the middle mail not cached, the subject changed.
            (
                "t1",
                "a:inbox",
                "4",
                "anna@example.com",
                "Angebot",
                "2026-11-02T08:00:00+00:00",
                false,
                false,
            ),
            (
                "t3",
                "a:kunden",
                "9",
                "anna@example.com",
                "Neuer Betreff",
                "2026-11-04T08:00:00+00:00",
                true,
                false,
            ),
            // Only In-Reply-To, which the old version did not read; the raw headers have it.
            (
                "t4",
                "a:inbox",
                "5",
                "bob@example.net",
                "Noch einer",
                "2026-11-05T08:00:00+00:00",
                true,
                false,
            ),
            // No headers at all (cached before they were stored): a reply by its subject.
            (
                "t5",
                "a:sent",
                "LOCAL-1",
                "me@example.org",
                "AW: Angebot",
                "2026-11-06T08:00:00+00:00",
                false,
                false,
            ),
        ]);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO message_thread_headers VALUES ('i1', 'i1@shop-one.example', '');
                 INSERT INTO message_thread_headers VALUES ('i3', 'i3@shop-one.example', '');
                 INSERT INTO message_thread_headers VALUES ('t1', 't1@x', '');
                 INSERT INTO message_thread_headers VALUES ('t3', 't3@x', 't1@x t2@x');
                 INSERT INTO message_thread_headers VALUES ('t4', 't4@x', '');
                 UPDATE messages SET raw_headers =
                    'Message-ID: <t4@x>' || char(13, 10) || 'In-Reply-To: <t2@x>' || char(13, 10)
                    WHERE id = 't4';
                 UPDATE messages SET recipients_json = '[\"anna@example.com\"]' WHERE id = 't5';",
            )
            .unwrap();
        }

        for round in 0..2 {
            let store = MailStore::open(&path).unwrap();
            let ids = ["i1", "i2", "i3", "t1", "t3", "t4", "t5"];
            let roots = store.thread_roots(&ids).unwrap();
            assert_eq!(roots.len(), ids.len(), "every mail has a conversation");
            let invoices: HashSet<&String> =
                ["i1", "i2", "i3"].iter().map(|i| &roots[*i]).collect();
            assert_eq!(invoices.len(), 3, "round {round}: invoices are separate");
            for id in ["t3", "t4", "t5"] {
                assert_eq!(roots[id], roots["t1"], "round {round}: {id}");
            }
            assert!(!invoices.contains(&roots["t1"]));
            // Nothing else changed: mails, flags, folders and their sync state.
            let i3 = store.get_message("i3").unwrap().unwrap();
            assert!(i3.unread && i3.flagged);
            assert!(!store.get_message("i1").unwrap().unwrap().unread);
            assert_eq!(
                store.get_message("t3").unwrap().unwrap().folder_id,
                "a:kunden"
            );
            assert_eq!(store.folder_uid_validity("a:kunden").unwrap(), Some(3));
            assert_eq!(
                store.folder_status_key("a:kunden").unwrap().as_deref(),
                Some("4:9:1")
            );
            assert_eq!(
                store
                    .query_message_headers(
                        &FolderSelection::UnifiedInbox,
                        ListFilter::All,
                        "Rechnung"
                    )
                    .unwrap()
                    .len(),
                3
            );
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert!(version >= 2);
            // The migrated cache has the schema of a new one.
            assert_eq!(
                schema_of(&store),
                schema_of(&MailStore::open_in_memory().unwrap())
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn folders_can_be_renamed_and_deleted() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let inbox = store
            .folders_for_selection(&FolderSelection::UnifiedInbox)
            .unwrap()
            .remove(0);
        let custom = Folder {
            id: format!("{}:projekte", inbox.account_id),
            account_id: inbox.account_id.clone(),
            name: "Projekte".into(),
            remote_name: "Projekte".into(),
            role: FolderRole::Custom,
            unread_count: 0,
        };
        store.upsert_folder(&custom).unwrap();
        let msg_id = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap()
            .into_iter()
            .find(|(m, _)| m.folder_id == inbox.id)
            .unwrap()
            .0
            .id;
        store.move_message_to_folder(&msg_id, &custom.id).unwrap();

        let renamed = Folder {
            id: format!("{}:kunden", inbox.account_id),
            name: "Kunden".into(),
            remote_name: "Kunden".into(),
            ..custom.clone()
        };
        store.rename_folder(&custom.id, &renamed).unwrap();
        assert!(store.folder_by_id(&custom.id).unwrap().is_none());
        assert_eq!(
            store.get_message(&msg_id).unwrap().unwrap().folder_id,
            renamed.id,
            "cached mails follow the renamed folder"
        );

        store.delete_folder(&renamed.id).unwrap();
        assert!(store.folder_by_id(&renamed.id).unwrap().is_none());
        assert!(store.get_message(&msg_id).unwrap().is_none());
        assert!(store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .is_ok());
    }

    #[test]
    fn the_folder_of_a_role_is_the_servers_main_one() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let account_id = store.list_accounts().unwrap()[0].id.clone();
        let by_role = |store: &MailStore| {
            store
                .folder_by_role(&account_id, FolderRole::Spam)
                .unwrap()
                .map(|f| f.id)
        };
        for (id, remote) in [
            (format!("{account_id}-spam"), "Spam"),
            (format!("{account_id}:inbox-junk"), "INBOX/Junk"),
            (format!("{account_id}:junk"), "Junk"),
        ] {
            store
                .upsert_folder(&Folder {
                    id: id.clone(),
                    account_id: account_id.clone(),
                    name: remote.into(),
                    remote_name: remote.into(),
                    role: FolderRole::Spam,
                    unread_count: 0,
                })
                .unwrap();
            assert_eq!(by_role(&store), Some(id));
        }
    }

    #[test]
    fn fts_rows_follow_upserts_and_deletes() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let all = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap();
        let (msg, _) = all.first().cloned().unwrap();
        let mut full = store.get_message(&msg.id).unwrap().unwrap();
        full.subject = "Zebrastreifen Quartalsbericht".into();
        store.upsert_message(&full).unwrap();
        store.upsert_message(&full).unwrap();
        let fts_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        let msg_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_rows, msg_rows, "one FTS row per message");

        let hits = |q: &str| {
            store
                .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, q)
                .unwrap()
                .len()
        };
        assert_eq!(hits("Zebrastreifen"), 1);
        // A punctuation-only token must not turn the AND query into "match nothing".
        assert_eq!(hits("Zebrastreifen - Quartalsbericht"), 1);

        store.delete_message(&full.id).unwrap();
        assert_eq!(hits("Zebrastreifen"), 0);
        let fts_rows_after: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_rows_after, msg_rows - 1);
    }

    /// Earlier versions seeded demo accounts into an empty cache; the first open by this
    /// version removes them with everything they hold and leaves real accounts alone.
    #[test]
    fn demo_accounts_of_earlier_versions_are_removed_once() {
        let store = MailStore::open_in_memory().unwrap();
        let account = |id: &str| Account {
            id: id.into(),
            name: id.into(),
            email: format!("{id}@example.org"),
            protocol: ProtocolKind::Imap,
            host: "imap.example.org:993".into(),
            enabled: true,
        };
        for id in ["acc-m365", "acc-imap", "acc-ews", "real"] {
            store.upsert_account(&account(id)).unwrap();
            store
                .upsert_folder(&Folder {
                    id: format!("{id}-inbox"),
                    account_id: id.into(),
                    name: "Inbox".into(),
                    remote_name: "INBOX".into(),
                    role: FolderRole::Inbox,
                    unread_count: 0,
                })
                .unwrap();
        }
        store.conn.execute_batch("PRAGMA user_version = 2").unwrap();
        store.init_schema().unwrap();

        let ids = |store: &MailStore| -> Vec<String> {
            let accounts = store.list_accounts().unwrap();
            accounts.into_iter().map(|a| a.id).collect()
        };
        assert_eq!(ids(&store), ["real"]);
        let folders = store.list_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "real-inbox");

        // Only once: an account with such an id added later stays.
        store.upsert_account(&account("acc-imap")).unwrap();
        store.init_schema().unwrap();
        assert_eq!(ids(&store), ["acc-imap", "real"]);
    }

    #[test]
    fn the_fixture_mailbox_fills_the_unified_inbox() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();

        let accounts = store.list_accounts().unwrap();
        assert_eq!(accounts.len(), 3);

        let inbox = store
            .query_messages(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap();
        assert_eq!(inbox.len(), 5);

        let unread = store
            .query_messages(&FolderSelection::UnifiedInbox, ListFilter::Unread, "")
            .unwrap();
        assert_eq!(unread.len(), 2);
    }

    #[test]
    fn fts5_search_matches_sender_subject_and_body() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();

        let hits = store
            .query_messages(&FolderSelection::UnifiedInbox, ListFilter::All, "Hetzner")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].sender_name, "Hetzner Billing");

        let body_hits = store
            .query_messages(
                &FolderSelection::UnifiedInbox,
                ListFilter::All,
                "Thunderbird",
            )
            .unwrap();
        assert_eq!(body_hits.len(), 1);
        assert_eq!(body_hits[0].sender_name, "Lukas Hartmann");
    }

    #[test]
    fn words_with_punctuation_are_found() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let id = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap()[0]
            .0
            .id
            .clone();
        let mut msg = store.get_message(&id).unwrap().unwrap();
        msg.body_text =
            "Rechnung RE2026/1234 über 10,50 € von Müller/Schmidt & AT&T, wie geht's? a_b@c-d.example"
                .into();
        store.upsert_message(&msg).unwrap();
        for query in [
            "RE2026/1234",
            "RE2026/12",
            "10,50",
            "müller/schmidt",
            "mu\u{308}ller",
            "AT&T",
            "geht's",
            "geht’s",
            "a_b@c-d.example",
            "(Rechnung) - 10,50",
        ] {
            let hits = store
                .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, query)
                .unwrap();
            assert!(hits.iter().any(|(m, _)| m.id == id), "{query}");
        }
        let hits = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "50,10")
            .unwrap();
        assert!(hits.iter().all(|(m, _)| m.id != id));
    }

    #[test]
    fn cleaning_an_empty_or_fully_referenced_cache_skips_the_messages_table() {
        // A missing table catches even an attempted scan on the fast path.
        let store = MailStore {
            conn: Connection::open_in_memory().unwrap(),
        };
        let dir = std::env::temp_dir().join(format!("vexel-no-scan-{}", Uuid::new_v4()));
        let sweep = || {
            store
                .remove_unused_attachments(&dir, None, &[], std::time::Duration::ZERO)
                .unwrap()
        };
        assert_eq!(sweep(), 0);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            store
                .remove_unused_outbox_files(&dir, &[], std::time::Duration::ZERO)
                .unwrap(),
            0
        );
        let file = dir.join("a:inbox:1").join("0").join("plan.pdf");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"preserved").unwrap();
        store
            .conn
            .execute_batch("CREATE TABLE attachments (local_path TEXT)")
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO attachments VALUES (?1)",
                [file.to_string_lossy()],
            )
            .unwrap();
        assert_eq!(sweep(), 0);
        assert_eq!(fs::read(&file).unwrap(), b"preserved");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attachments_go_with_their_mail_unless_a_draft_uses_them() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let base = std::env::temp_dir().join(format!("vexel-att-{}", Uuid::new_v4()));
        let file_of = |id: &str| base.join(sanitize_filename(id)).join("0-a.pdf");
        let headers = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap();
        let template = store.get_message(&headers[0].0.id).unwrap().unwrap();
        let account = template.account_id.clone();
        let ids: Vec<String> = ["kept", "gone", "draft", "outbox", "window"]
            .iter()
            .map(|n| format!("{account}:{account}:inbox:{n}"))
            .collect();
        for id in &ids {
            let file = file_of(id);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, b"%PDF").unwrap();
            let mut msg = template.clone();
            msg.id = id.clone();
            msg.attachments = vec![Attachment {
                id: format!("{id}:att:0"),
                filename: "a.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 4,
                local_path: Some(file.to_string_lossy().into_owned()),
            }];
            store.upsert_message(&msg).unwrap();
        }
        let draft_with = |id: &str| OutgoingDraft {
            account_id: account.clone(),
            subject: "Weiter".into(),
            attachments: vec![file_of(id).to_string_lossy().into_owned()],
            ..Default::default()
        };
        store.record_local_draft(&draft_with(&ids[2])).unwrap();
        store.outbox_add("o1", &draft_with(&ids[3]), "").unwrap();
        let window = [serde_json::to_string(&draft_with(&ids[4])).unwrap()];
        fs::create_dir_all(base.join("not-ours")).unwrap();
        for id in &ids[1..] {
            store.delete_message(id).unwrap();
        }

        let sweep = |account: Option<&str>, in_use: &[String], secs| {
            store
                .remove_unused_attachments(
                    &base,
                    account,
                    in_use,
                    std::time::Duration::from_secs(secs),
                )
                .unwrap()
        };
        assert_eq!(sweep(None, &window, 3600), 0, "just written");
        assert_eq!(sweep(Some("other"), &window, 0), 0);
        assert_eq!(sweep(None, &window, 0), 1);
        let there: Vec<bool> = ids.iter().map(|id| file_of(id).exists()).collect();
        assert_eq!(there, [true, false, true, true, true]);
        assert!(base.join("not-ours").exists());

        // The account goes, and with it what is not in the outbox.
        store.remove_account(&account).unwrap();
        assert_eq!(sweep(Some(&account), &[], 0), 3);
        let there: Vec<bool> = ids.iter().map(|id| file_of(id).exists()).collect();
        assert_eq!(there, [false, false, false, true, false]);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn copies_of_attachments_go_with_their_outbox_mail() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let account = store.list_accounts().unwrap().remove(0);
        let base = std::env::temp_dir().join(format!("vexel-outbox-{}", Uuid::new_v4()));
        let draft_with = |dir: &str| {
            let file = base.join(dir).join("0").join("a.pdf");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, b"%PDF").unwrap();
            OutgoingDraft {
                account_id: account.id.clone(),
                subject: "Weiter".into(),
                attachments: vec![file.to_string_lossy().into_owned()],
                ..Default::default()
            }
        };
        draft_with("outbox-gone");
        draft_with("sched-gone");
        store
            .outbox_add("outbox-waiting", &draft_with("outbox-waiting"), "")
            .unwrap();
        // Taken back and saved as a draft, or still open in the window.
        store
            .record_local_draft(&draft_with("outbox-draft"))
            .unwrap();
        let window = [serde_json::to_string(&draft_with("outbox-window")).unwrap()];
        draft_with("something else");

        let sweep = |secs| {
            let min_age = std::time::Duration::from_secs(secs);
            store
                .remove_unused_outbox_files(&base, &window, min_age)
                .unwrap()
        };
        assert_eq!(sweep(3600), 0, "just written");
        assert_eq!(sweep(0), 2);
        assert!(!base.join("outbox-gone").exists());
        assert_eq!(fs::read_dir(&base).unwrap().count(), 4);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn mutates_read_flag_archive_and_records_sent() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();

        store.set_unread("msg-1", false).unwrap();
        assert_eq!(store.counts().unwrap().unread_inbox, 1);

        let flagged = store.toggle_flagged("msg-2").unwrap();
        assert!(flagged);

        store
            .move_message_to_role("msg-5", FolderRole::Archive)
            .unwrap();
        let archive = store
            .query_messages(&FolderSelection::UnifiedArchive, ListFilter::All, "")
            .unwrap();
        assert_eq!(archive.len(), 1);
        assert_eq!(archive[0].id, "msg-5");

        let sent = store
            .record_sent_draft(&OutgoingDraft {
                account_id: "fx-m365".into(),
                to: vec!["a.weber@acme-corp.example".into()],
                cc: vec![],
                subject: "Re: Architektur-Review".into(),
                body_text: "Passt, bis Donnerstag!".into(),
                in_reply_to: Some("msg-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sent.folder_role, FolderRole::Sent);
        assert_eq!(store.counts().unwrap().sent_total, 1);

        let drafts_before = store.counts().unwrap().drafts_total;
        let draft = store
            .record_local_draft(&OutgoingDraft {
                account_id: "fx-m365".into(),
                subject: "Halbfertig".into(),
                body_text: "Noch nicht fertig".into(),
                attachments: vec!["/tmp/vexel-test-anhang.pdf".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(draft.folder_role, FolderRole::Drafts);
        assert!(draft.remote_uid.starts_with("LOCAL-"));
        assert_eq!(store.counts().unwrap().drafts_total, drafts_before + 1);
        let reopened = store.get_message(&draft.id).unwrap().unwrap();
        assert_eq!(
            reopened.attachments[0].local_path.as_deref(),
            Some("/tmp/vexel-test-anhang.pdf")
        );

        // Events & Contacts roundtrip
        let events = store.list_events("").unwrap();
        assert_eq!(events.len(), 3);
        store
            .update_event_response("evt-fx-1", EventResponseStatus::Tentative)
            .unwrap();
        assert_eq!(
            store.list_events("Architektur").unwrap()[0].response_status,
            EventResponseStatus::Tentative
        );

        let harvested = store.harvest_contacts_from_messages().unwrap();
        assert!(harvested >= 1);
        let contacts = store.list_contacts("lukas").unwrap();
        assert!(!contacts.is_empty());
    }

    #[test]
    fn an_import_knows_every_contact_there_is() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        store.harvest_contacts_from_messages().unwrap();
        let some = store.list_contacts("lukas").unwrap().remove(0);
        for i in 0..2005 {
            let ct = Contact {
                id: format!("ct-{i}"),
                display_name: format!("Person {i}"),
                email: String::new(),
                ..some.clone()
            };
            store.upsert_contact(&ct).unwrap();
        }
        let known = store.contact_keys().unwrap();
        assert!(known.contains(&contact_key(
            "X",
            &format!(" {} ", some.email.to_uppercase())
        )));
        assert!((0..2005).all(|i| known.contains(&contact_key(&format!("PERSON {i} "), ""))));
    }

    #[test]
    fn a_contact_after_the_first_2000_is_found_by_its_id() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let account = store.list_accounts().unwrap().remove(0);
        for i in 0..2005 {
            let contact = Contact {
                id: format!("c{i:04}"),
                account_id: account.id.clone(),
                remote_id: format!("r{i:04}"),
                display_name: format!("Person {i:04}"),
                email: format!("p{i}@example.org"),
                phone: String::new(),
                company: String::new(),
                job_title: String::new(),
                notes: String::new(),
                source: ContactSource::CardDav,
            };
            store.upsert_contact(&contact).unwrap();
        }
        let listed = store.list_contacts("").unwrap();
        assert!(listed.iter().all(|c| c.id != "c2004"));
        let found = store.contact_by_id("c2004").unwrap().unwrap();
        assert_eq!(found.remote_id, "r2004");
        assert!(store.contact_by_id("c9999").unwrap().is_none());
    }

    #[test]
    fn a_removed_contact_is_not_collected_again() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        store.harvest_contacts_from_messages().unwrap();
        let contact = store.list_contacts("lukas").unwrap().remove(0);
        store.delete_contact(&contact.id).unwrap();
        assert_eq!(store.harvest_contacts_from_messages().unwrap(), 0);
        assert!(store.list_contacts("lukas").unwrap().is_empty());
        // Added by hand: a contact like any other, and its removal counts again.
        let by_hand = Contact {
            id: "local-1".into(),
            email: contact.email.to_uppercase(),
            source: ContactSource::Local,
            ..contact
        };
        store.upsert_contact(&by_hand).unwrap();
        let noted = |store: &MailStore| -> i64 {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM removed_contacts", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(noted(&store), 0);
        store.delete_contact("local-1").unwrap();
        assert_eq!(noted(&store), 1);
        assert_eq!(store.harvest_contacts_from_messages().unwrap(), 0);
    }

    #[test]
    fn search_operators_filter_sender_attachments_flags_dates_and_scheduled_outbox() {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();

        let from_anna = store
            .query_message_headers(
                &FolderSelection::UnifiedInbox,
                ListFilter::All,
                "from:\"Anna Weber\"",
            )
            .unwrap();
        assert_eq!(from_anna.len(), 1);
        assert_eq!(from_anna[0].0.id, "msg-1");

        let with_att = store
            .query_message_headers(
                &FolderSelection::UnifiedInbox,
                ListFilter::All,
                "has:attachment",
            )
            .unwrap();
        assert!(with_att.iter().all(|(_, n)| *n > 0));
        assert!(with_att.len() >= 2);

        let unread_subj = store
            .query_message_headers(
                &FolderSelection::UnifiedInbox,
                ListFilter::All,
                "is:unread subject:CI",
            )
            .unwrap();
        assert_eq!(unread_subj.len(), 1);
        assert_eq!(unread_subj[0].0.id, "msg-2");

        let flagged = store
            .query_message_headers(
                &FolderSelection::UnifiedInbox,
                ListFilter::All,
                "is:flagged",
            )
            .unwrap();
        assert!(flagged.iter().all(|(m, _)| m.flagged));

        let future = Utc::now() + chrono::Duration::hours(2);
        let draft = OutgoingDraft {
            account_id: "fx-imap".into(),
            to: vec!["a@b.de".into()],
            subject: "Später".into(),
            body_text: "Hallo".into(),
            ..Default::default()
        };
        store.outbox_schedule("sched-1", &draft, future).unwrap();
        let items = store.outbox_list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, OutboxKind::Scheduled);

        // Local MailRule matching
        let rule = crate::config::MailRule {
            name: "CI".into(),
            enabled: true,
            account_id: None,
            from_contains: Some("github.com".into()),
            subject_contains: Some("CI passed".into()),
            mark_read: true,
            flag: false,
            move_to_folder: Some("archive".into()),
        };
        let m2 = store.get_message("msg-2").unwrap().unwrap();
        let m1 = store.get_message("msg-1").unwrap().unwrap();
        assert!(rule.matches(&m2));
        assert!(!rule.matches(&m1));
    }
}
