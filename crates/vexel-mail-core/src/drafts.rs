//! Saved drafts with everything the compose window knows: who gets it as To, Cc or Bcc, which
//! mail it answers, whether it is to be signed or encrypted. A [`Message`] alone has none of
//! that apart.
//!
//! - A draft kept only here ([`MailStore::record_local_draft`]) is stored whole.
//! - A draft on the server is read back from its headers (IMAP) or fields (Graph), so one
//!   that was changed on another device opens as it is now. What the server does not say is
//!   noted here when the draft is saved ([`MailStore::note_server_draft`]).

use rusqlite::{params, OptionalExtension};

use crate::error::Result;
use crate::mime::DraftHeaders;
use crate::model::{is_no_subject_label, FolderRole, Message, OutgoingDraft};
use crate::store::MailStore;

pub(crate) const SCHEMA: &str = r#"
    -- `key` is what the server knows the draft by: its Message-ID (IMAP), its id (Graph).
    CREATE TABLE IF NOT EXISTS draft_notes (
        account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        key TEXT NOT NULL,
        draft_json TEXT NOT NULL,
        PRIMARY KEY (account_id, key)
    );
    CREATE INDEX IF NOT EXISTS idx_thread_headers_rfc
        ON message_thread_headers(rfc_message_id);
"#;

impl MailStore {
    /// The saved draft `message_id` as it was written. `None` if there is no such mail or it
    /// is not a draft. An incomplete draft has no `draft_id`, to preserve the original.
    ///
    /// `attachments` are the files as stored; one that was deleted meanwhile is still listed.
    /// `in_reply_to` is the local id of the mail being answered, or its Message-ID in angle
    /// brackets if that mail is not cached (sending understands both).
    pub fn saved_draft(&self, message_id: &str) -> Result<Option<OutgoingDraft>> {
        Ok(self
            .saved_draft_with_attachment_count(message_id)?
            .map(|(draft, _)| draft))
    }

    /// Reads the draft and its attachment count in one snapshot. When downloading
    /// the attachment list failed, even the number of missing files is unknown.
    pub fn saved_draft_with_attachment_count(
        &self,
        message_id: &str,
    ) -> Result<Option<(OutgoingDraft, Option<usize>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(msg) = self
            .get_message(message_id)?
            .filter(|m| m.folder_role == FolderRole::Drafts)
        else {
            return Ok(None);
        };
        let (json, failed): (Option<String>, bool) = tx.query_row(
            "SELECT draft_json, attachment_failures > 0 FROM messages WHERE id = ?1",
            params![message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let stored: Option<OutgoingDraft> = json.and_then(|json| serde_json::from_str(&json).ok());

        let mut draft = if msg.remote_uid.starts_with("LOCAL-") {
            stored.unwrap_or_else(|| OutgoingDraft {
                to: msg.recipients.clone(),
                ..Default::default()
            })
        } else {
            self.server_draft(&msg, stored)?
        };
        if let Some(reply_to) = draft.in_reply_to.take() {
            draft.in_reply_to = Some(self.local_reply_ref(&msg.account_id, reply_to)?);
        }
        draft.account_id = msg.account_id;
        draft.subject = if is_no_subject_label(&msg.subject) {
            String::new()
        } else {
            msg.subject.trim().to_string()
        };
        draft.body_text = msg.body_text;
        let count = (!failed).then_some(msg.attachments.len());
        draft.attachments = msg
            .attachments
            .into_iter()
            .filter_map(|a| a.local_path)
            .collect();
        draft.draft_id = (count == Some(draft.attachments.len())).then_some(msg.id);
        tx.commit()?;
        Ok(Some((draft, count)))
    }

    /// The recipients and the rest of a draft on the server: `fields` as the server gave them
    /// (Graph), else what its headers say.
    fn server_draft(&self, msg: &Message, fields: Option<OutgoingDraft>) -> Result<OutgoingDraft> {
        let message_id = self.thread_headers(&msg.id)?.map(|(id, _)| id);
        let note = |key: &str| -> Result<Option<OutgoingDraft>> {
            Ok(self
                .conn
                .query_row(
                    "SELECT draft_json FROM draft_notes WHERE account_id = ?1 AND key = ?2",
                    params![msg.account_id, key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|json| serde_json::from_str(&json).ok()))
        };
        let note = match (note(&msg.remote_uid)?, &message_id) {
            (None, Some(id)) => note(id)?,
            (found, _) => found,
        };
        let mut draft = match (fields, &msg.raw_headers) {
            (Some(fields), _) => fields,
            (None, Some(raw)) => {
                let h = DraftHeaders::parse(raw);
                OutgoingDraft {
                    to: h.to,
                    cc: h.cc,
                    bcc: h.bcc,
                    reply_to: h.reply_to,
                    in_reply_to: h.in_reply_to.map(|id| format!("<{id}>")),
                    ..Default::default()
                }
            }
            (None, None) => OutgoingDraft {
                // Cached before the fields were read: at least what we put there ourselves.
                cc: note.as_ref().map(|n| n.cc.clone()).unwrap_or_default(),
                bcc: note.as_ref().map(|n| n.bcc.clone()).unwrap_or_default(),
                reply_to: note.as_ref().and_then(|n| n.reply_to.clone()),
                ..Default::default()
            },
        };
        // Nobody who is shown as a recipient may be missing (headers are stored up to a limit).
        for rcpt in &msg.recipients {
            let known = |list: &[String]| list.iter().any(|a| a.eq_ignore_ascii_case(rcpt));
            if !known(&draft.to) && !known(&draft.cc) {
                draft.to.push(rcpt.clone());
            }
        }
        if let Some(note) = note {
            draft.in_reply_to = draft.in_reply_to.or(note.in_reply_to);
            draft.sign = note.sign;
            draft.html_signature = note.html_signature;
            draft.schedule_input = note.schedule_input;
        }
        Ok(draft)
    }

    /// Remembers what a server does not keep of a draft just saved there. `key` is what the
    /// backend's `save_draft` returned.
    pub fn note_server_draft(
        &self,
        account_id: &str,
        key: &str,
        draft: &OutgoingDraft,
    ) -> Result<()> {
        if key.is_empty() {
            return Ok(());
        }
        let note = OutgoingDraft {
            // On the server, and nothing here should be kept for them.
            subject: String::new(),
            body_text: String::new(),
            attachments: Vec::new(),
            ..self.storable(draft)?
        };
        self.conn.execute(
            "INSERT OR REPLACE INTO draft_notes (account_id, key, draft_json) VALUES (?1, ?2, ?3)",
            params![account_id, key, serde_json::to_string(&note)?],
        )?;
        Ok(())
    }

    /// The cached draft that `key` (as given to [`Self::note_server_draft`]) stands for, once
    /// it has been fetched from the server.
    pub fn draft_by_key(&self, account_id: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT m.id FROM messages m
                 LEFT JOIN message_thread_headers h ON h.message_id = m.id
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.account_id = ?1 AND f.role = ?2
                   AND (m.remote_uid = ?3 OR h.rfc_message_id = ?3)
                 LIMIT 1",
                params![account_id, FolderRole::Drafts.as_db_str(), key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stores the fields of a cached draft (`message_id`) beside it.
    pub(crate) fn set_draft_fields(&self, message_id: &str, draft: &OutgoingDraft) -> Result<()> {
        let json = serde_json::to_string(&self.storable(draft)?)?;
        self.conn.execute(
            "UPDATE messages SET draft_json = ?1 WHERE id = ?2",
            params![json, message_id],
        )?;
        Ok(())
    }

    /// `draft` as it is stored: local ids change when a mail is moved, so the mail being
    /// answered is named by its Message-ID where that is known.
    fn storable(&self, draft: &OutgoingDraft) -> Result<OutgoingDraft> {
        let mut out = draft.clone();
        out.draft_id = None;
        if let Some(id) = draft
            .in_reply_to
            .as_deref()
            .filter(|id| !id.starts_with('<'))
        {
            if let Some((rfc_id, _)) = self.thread_headers(id)? {
                out.in_reply_to = Some(format!("<{rfc_id}>"));
            }
        }
        Ok(out)
    }

    /// The local id for a Message-ID in angle brackets, if that mail is cached.
    pub(crate) fn local_reply_ref(&self, account_id: &str, reply_to: String) -> Result<String> {
        let Some(rfc_id) = rfc_id(&reply_to) else {
            return Ok(reply_to);
        };
        let local: Option<String> = self
            .conn
            .query_row(
                "SELECT m.id FROM message_thread_headers h
                 JOIN messages m ON m.id = h.message_id
                 WHERE h.rfc_message_id = ?1 AND m.account_id = ?2
                 ORDER BY m.id LIMIT 1",
                params![rfc_id, account_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(local.unwrap_or(reply_to))
    }
}

/// The Message-ID in a reference given as `<id>`; `None` for a local message id.
pub(crate) fn rfc_id(reference: &str) -> Option<&str> {
    reference.strip_prefix('<')?.strip_suffix('>')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::seed_mailbox;
    use crate::model::{Folder, FolderSelection, ListFilter};

    fn store_with_mail() -> (MailStore, Message) {
        let store = MailStore::open_in_memory().unwrap();
        seed_mailbox(&store).unwrap();
        let id = store
            .query_message_headers(&FolderSelection::UnifiedInbox, ListFilter::All, "")
            .unwrap()[0]
            .0
            .id
            .clone();
        let msg = store.get_message(&id).unwrap().unwrap();
        store
            .set_thread_headers(&id, "orig@x.de", "first@x.de")
            .unwrap();
        (store, msg)
    }

    fn drafts_folder(store: &MailStore, account_id: &str) -> Folder {
        if let Some(f) = store
            .folder_by_role(account_id, FolderRole::Drafts)
            .unwrap()
        {
            return f;
        }
        let folder = Folder {
            id: format!("{account_id}:drafts"),
            account_id: account_id.into(),
            name: "Drafts".into(),
            remote_name: "Drafts".into(),
            role: FolderRole::Drafts,
            unread_count: 0,
        };
        store.upsert_folder(&folder).unwrap();
        folder
    }

    fn full_draft(orig: &Message) -> OutgoingDraft {
        OutgoingDraft {
            account_id: orig.account_id.clone(),
            to: vec!["Anna Weber <anna@x.de>".into()],
            cc: vec!["cc@x.de".into()],
            bcc: vec!["bcc@x.de".into()],
            subject: "Re: Plan".into(),
            body_text: "Hallo\n\n**fett**".into(),
            in_reply_to: Some(orig.id.clone()),
            attachments: vec!["/tmp/a.pdf".into()],
            draft_id: None,
            reply_to: Some("team@x.de".into()),
            sign: true,
            encrypt: true,
            html_signature: Some("/home/x/sig.html".into()),
            schedule_input: Some("29.12.2026 10:15".into()),
        }
    }

    #[test]
    fn a_draft_never_appears_without_its_fields_or_attachment_state() {
        let (store, orig) = store_with_mail();
        let folder = drafts_folder(&store, &orig.account_id);
        let msg = Message {
            id: "server-draft".into(),
            remote_uid: "d1".into(),
            folder_id: folder.id.clone(),
            folder_role: FolderRole::Drafts,
            attachments: vec![],
            ..orig.clone()
        };
        let draft = full_draft(&orig);
        store
            .upsert_message_details(&msg, None, Some(&draft), true)
            .unwrap();
        let (back, count) = store
            .saved_draft_with_attachment_count(&msg.id)
            .unwrap()
            .unwrap();
        assert_eq!((back.draft_id, count), (None, None));
        assert_eq!(back.bcc, draft.bcc);
        assert_eq!(store.attachments_missing(&folder.id).unwrap().len(), 1);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_draft BEFORE UPDATE OF draft_json ON messages
             BEGIN SELECT RAISE(FAIL, 'test'); END;",
            )
            .unwrap();
        let changed = Message {
            subject: "new subject".into(),
            ..msg.clone()
        };
        assert!(store
            .upsert_message_details(&changed, None, Some(&draft), false)
            .is_err());
        assert_eq!(store.get_message(&msg.id).unwrap().unwrap(), msg);
        assert_eq!(store.attachments_missing(&folder.id).unwrap().len(), 1);
    }

    #[test]
    fn a_local_draft_comes_back_whole() {
        let (store, orig) = store_with_mail();
        let draft = full_draft(&orig);
        let saved = store.record_local_draft(&draft).unwrap();
        let expected = OutgoingDraft {
            draft_id: Some(saved.id.clone()),
            ..draft.clone()
        };
        assert_eq!(store.saved_draft(&saved.id).unwrap().unwrap(), expected);
        // The mail being answered is gone from the cache: its Message-ID stays known, and a
        // reply can still name it.
        store.delete_message(&orig.id).unwrap();
        let back = store.saved_draft(&saved.id).unwrap().unwrap();
        assert_eq!(back.in_reply_to.as_deref(), Some("<orig@x.de>"));
        assert_eq!(
            store.thread_headers("<orig@x.de>").unwrap(),
            Some(("orig@x.de".into(), String::new()))
        );
        // Continued and saved again.
        let again = store.record_local_draft(&back).unwrap();
        let back = store.saved_draft(&again.id).unwrap().unwrap();
        assert_eq!(back.in_reply_to.as_deref(), Some("<orig@x.de>"));
        assert!(back.encrypt && back.sign);

        // One stored by an earlier version has no more than the mail itself.
        store
            .conn
            .execute("UPDATE messages SET draft_json = NULL", [])
            .unwrap();
        let old = store.saved_draft(&saved.id).unwrap().unwrap();
        assert_eq!(old.to, draft.to);
        assert_eq!(old.body_text, draft.body_text);
        assert!(old.cc.is_empty() && !old.encrypt);
        // Not a draft.
        assert!(store.saved_draft(&orig.id).unwrap().is_none());
    }

    #[test]
    fn a_server_draft_is_read_from_its_headers_and_our_note() {
        let (store, orig) = store_with_mail();
        let folder = drafts_folder(&store, &orig.account_id);
        let mut msg = Message {
            id: format!("{}:7", folder.id),
            folder_id: folder.id.clone(),
            folder_role: FolderRole::Drafts,
            remote_uid: "7".into(),
            recipients: vec!["anna@x.de".into(), "cc@x.de".into(), "late@x.de".into()],
            subject: crate::model::no_subject_label(),
            raw_headers: Some(
                "Message-ID: <draft@x.de>\nTo: \"Weber, Anna\" <anna@x.de>\nCc: cc@x.de\nBcc: b1@x.de,\n b2@x.de\nReply-To: team@x.de\nIn-Reply-To: <orig@x.de>\nReferences: <first@x.de> <orig@x.de>".into(),
            ),
            attachments: Vec::new(),
            ..orig.clone()
        };
        store.upsert_message(&msg).unwrap();
        store.set_thread_headers(&msg.id, "draft@x.de", "").unwrap();
        store
            .note_server_draft(&orig.account_id, "draft@x.de", &full_draft(&orig))
            .unwrap();
        let back = store.saved_draft(&msg.id).unwrap().unwrap();
        // The server's word counts, not our older note.
        assert_eq!(back.to, ["anna@x.de", "late@x.de"]);
        assert_eq!(back.cc, ["cc@x.de"]);
        assert_eq!(back.bcc, ["b1@x.de", "b2@x.de"]);
        assert_eq!(back.reply_to.as_deref(), Some("team@x.de"));
        assert_eq!(back.in_reply_to.as_deref(), Some(orig.id.as_str()));
        assert_eq!(back.subject, "");
        assert_eq!(back.body_text, msg.body_text);
        assert!(back.sign);
        assert_eq!(back.html_signature.as_deref(), Some("/home/x/sig.html"));
        assert_eq!(back.schedule_input.as_deref(), Some("29.12.2026 10:15"));
        assert_eq!(back.draft_id.as_deref(), Some(msg.id.as_str()));

        let found = store.draft_by_key(&orig.account_id, "draft@x.de").unwrap();
        assert_eq!(found.as_deref(), Some(msg.id.as_str()));
        // The mail being answered is no draft.
        let other = store.draft_by_key(&orig.account_id, "orig@x.de").unwrap();
        assert_eq!(other, None);

        // The note goes with the draft.
        store.delete_message(&msg.id).unwrap();
        let notes: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM draft_notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(notes, 0);

        // Without headers (Graph, cached before the fields were read) everyone is in To.
        msg.raw_headers = None;
        store.upsert_message(&msg).unwrap();
        let back = store.saved_draft(&msg.id).unwrap().unwrap();
        assert_eq!(back.to, msg.recipients);
    }
}
