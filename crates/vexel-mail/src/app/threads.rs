//! Grouping the mail list into conversations.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use vexel_mail_core::model::is_no_subject_label;
use vexel_mail_core::{conversation_subject, Message};

/// Subject-only matches further apart than this are different conversations ("Rechnung").
const SUBJECT_WINDOW_DAYS: i64 = 90;

/// The grouped list: one row per conversation (its newest mail, with the unread/flag state of
/// the whole conversation for display), and for each row the ids of the mails it hides.
pub(crate) struct Grouped {
    pub rows: Vec<(Message, usize)>,
    pub members: HashMap<String, Vec<String>>,
}

/// Groups `messages` (newest first) by conversation: mails linked by their thread headers
/// (`roots`: message id → conversation root), else mails with the same subject without
/// Re:/AW:/WG: in the same account within 90 days of each other. Very short or missing
/// subjects are not grouped by subject.
pub(crate) fn group(messages: Vec<(Message, usize)>, roots: &HashMap<String, String>) -> Grouped {
    let mut rows: Vec<(Message, usize)> = Vec::with_capacity(messages.len());
    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut oldest: Vec<DateTime<Utc>> = Vec::new();
    let mut by_root: HashMap<(String, String), usize> = HashMap::new();
    let mut by_subject: HashMap<(String, String), usize> = HashMap::new();
    for (msg, att_count) in messages {
        let root_key = roots
            .get(&msg.id)
            .map(|r| (msg.account_id.clone(), r.clone()));
        let core = conversation_subject(&msg.subject);
        let subject_key = (core.chars().count() >= 4 && !is_no_subject_label(&core))
            .then(|| (msg.account_id.clone(), core.to_lowercase()));
        let found = root_key
            .as_ref()
            .and_then(|k| by_root.get(k).copied())
            .or_else(|| {
                subject_key
                    .as_ref()
                    .and_then(|k| by_subject.get(k).copied())
                    .filter(|&i| oldest[i] - msg.received_at <= Duration::days(SUBJECT_WINDOW_DAYS))
            });
        let idx = match found {
            Some(i) => {
                let (rep, rep_att) = &mut rows[i];
                rep.unread |= msg.unread;
                rep.flagged |= msg.flagged;
                *rep_att += att_count;
                oldest[i] = oldest[i].min(msg.received_at);
                members.entry(rep.id.clone()).or_default().push(msg.id);
                i
            }
            None => {
                oldest.push(msg.received_at);
                rows.push((msg, att_count));
                rows.len() - 1
            }
        };
        if let Some(k) = root_key {
            by_root.entry(k).or_insert(idx);
        }
        if let Some(k) = subject_key {
            by_subject.insert(k, idx);
        }
    }
    Grouped { rows, members }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Message {
        let store = vexel_mail_core::MailStore::open_in_memory().unwrap();
        vexel_mail_core::seed_demo_data_if_empty(&store).unwrap();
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
    fn groups_by_headers_then_by_guarded_subject() {
        let list = vec![
            mail("1", "Re: Angebot Q1", 0, true),
            mail("2", "Hi", 1, false),
            mail("3", "Angebot Q1", 2, false),
            mail("4", "Hi", 3, false),
            mail("5", "Andere Sache", 4, false),
            mail("6", "Rechnung", 5, false),
            mail("7", "Rechnung", 400, false),
        ];
        let roots = HashMap::from([
            ("1".to_string(), "<r1>".to_string()),
            ("5".to_string(), "<r1>".to_string()),
        ]);
        let g = group(list, &roots);
        let ids: Vec<&str> = g.rows.iter().map(|(m, _)| m.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2", "4", "6", "7"]);
        assert_eq!(g.members["1"], vec!["3", "5"]);
        assert!(
            g.rows[0].0.unread,
            "a conversation with an unread mail shows unread"
        );
        assert!(
            !g.members.contains_key("2"),
            "short subjects are not grouped"
        );
        assert!(
            !g.members.contains_key("6"),
            "same subject a year apart is another matter"
        );
    }
}
