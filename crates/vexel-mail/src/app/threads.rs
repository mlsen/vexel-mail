//! Grouping the mail list into conversations.

use std::collections::HashMap;

use vexel_mail_core::{MailStore, Message};

/// The grouped list: one row per conversation (its newest mail, with the unread/flag state of
/// the whole conversation for display), and for each row the ids of the mails it hides.
pub(crate) struct Grouped {
    pub rows: Vec<(Message, usize)>,
    pub members: HashMap<String, Vec<String>>,
}

/// Groups `messages` (newest first) by conversation: `threads` maps a message id to the
/// conversation the cache worked out for it (`MailStore::thread_roots`: by the mails'
/// reference headers, the subject only for replies that name no other mail). Nothing is
/// grouped by subject here: what one row hides is what an action on it changes.
pub(crate) fn group(messages: Vec<(Message, usize)>, threads: &HashMap<String, String>) -> Grouped {
    let mut rows: Vec<(Message, usize)> = Vec::with_capacity(messages.len());
    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut by_thread: HashMap<(String, String), usize> = HashMap::new();
    for (msg, att_count) in messages {
        let key = threads
            .get(&msg.id)
            .map(|t| (msg.account_id.clone(), t.clone()));
        match key.as_ref().and_then(|k| by_thread.get(k).copied()) {
            Some(i) => {
                let (rep, rep_att) = &mut rows[i];
                rep.unread |= msg.unread;
                rep.flagged |= msg.flagged;
                *rep_att += att_count;
                members.entry(rep.id.clone()).or_default().push(msg.id);
            }
            None => {
                if let Some(k) = key {
                    by_thread.insert(k, rows.len());
                }
                rows.push((msg, att_count));
            }
        }
    }
    Grouped { rows, members }
}

/// Sets a row's unread/flag state to that of its conversation as it is stored now.
pub(crate) fn refresh_row(
    store: &MailStore,
    row: &mut Message,
    members: &HashMap<String, Vec<String>>,
) -> vexel_mail_core::Result<()> {
    let hidden = members.get(&row.id).into_iter().flatten();
    let ids: Vec<&str> = std::iter::once(&row.id)
        .chain(hidden)
        .map(String::as_str)
        .collect();
    (row.unread, row.flagged) = store.any_flags(&ids)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, Utc};

    fn base() -> Message {
        let store = vexel_mail_core::MailStore::open_in_memory().unwrap();
        vexel_mail_core::fixtures::seed_mailbox(&store).unwrap();
        store.get_message("msg-1").unwrap().unwrap()
    }

    fn mail(id: &str, subject: &str, days_ago: i64, unread: bool) -> (Message, usize) {
        let received_at = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            - Duration::days(days_ago);
        (
            Message {
                id: id.into(),
                account_id: "a".into(),
                subject: subject.into(),
                received_at,
                unread,
                flagged: false,
                ..base()
            },
            0,
        )
    }

    #[test]
    fn a_row_stays_unread_until_the_last_mail_behind_it_is_read() {
        let store = MailStore::open_in_memory().unwrap();
        vexel_mail_core::fixtures::seed_mailbox(&store).unwrap();
        let mut row = store.get_message("msg-1").unwrap().unwrap();
        store.set_unread("msg-1", true).unwrap();
        store.set_unread("msg-2", true).unwrap();
        store.set_flagged("msg-1", false).unwrap();
        store.set_flagged("msg-2", true).unwrap();
        let members = HashMap::from([("msg-1".to_string(), vec!["msg-2".to_string()])]);

        store.set_unread("msg-1", false).unwrap();
        refresh_row(&store, &mut row, &members).unwrap();
        assert!(row.unread && row.flagged, "msg-2 is still both");
        store.set_unread("msg-2", false).unwrap();
        refresh_row(&store, &mut row, &members).unwrap();
        assert!(!row.unread);
        refresh_row(&store, &mut row, &HashMap::new()).unwrap();
        assert!(!row.flagged, "without grouping a row is one mail");
    }

    #[test]
    fn groups_by_the_stored_conversation_and_never_by_subject() {
        let list = vec![
            mail("1", "Re: Angebot Q1", 0, true),
            mail("2", "Rechnung", 1, false),
            mail("3", "Angebot Q1", 2, false),
            mail("4", "Rechnung", 3, false),
            mail("5", "Andere Sache", 4, false),
            mail("6", "Ohne Eintrag", 5, false),
            mail("7", "Ohne Eintrag", 6, false),
        ];
        let threads: HashMap<String, String> = [
            ("1", "t1"),
            ("2", "t2"),
            ("3", "t1"),
            ("4", "t4"),
            ("5", "t1"),
        ]
        .into_iter()
        .map(|(id, t)| (id.to_string(), t.to_string()))
        .collect();
        let g = group(list, &threads);
        let ids: Vec<&str> = g.rows.iter().map(|(m, _)| m.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2", "4", "6", "7"]);
        assert_eq!(g.members["1"], vec!["3", "5"]);
        assert_eq!(g.members.len(), 1, "only the linked mails are hidden");
        assert!(
            g.rows[0].0.unread,
            "a conversation with an unread mail shows unread"
        );
        assert!(
            !g.members.contains_key("2"),
            "two invoices with the same subject are two rows"
        );
        assert!(
            !g.members.contains_key("6"),
            "mails the cache has no conversation for stand alone"
        );
    }
}
