//! A small made-up mailbox for tests: three accounts (Exchange 365, IMAP, EWS) with folders,
//! mails, an invitation, calendar events and contacts. Tests of this crate use it directly,
//! tests of the window through the `test-fixtures` feature; it is not part of the program.

use chrono::{DateTime, Datelike, Duration, DurationRound, Local, Utc};

use crate::error::Result;
use crate::model::{
    Account, Attachment, CalendarEvent, Contact, ContactSource, EventResponseStatus, Folder,
    FolderRole, MeetingInvite, Message, ProtocolKind,
};
use crate::store::MailStore;

/// "Sa, 19.12. · 12:00 – 12:45" in local time, as an invite in a mail shows it.
fn when_label(start: DateTime<Utc>, end: DateTime<Utc>) -> String {
    const DAYS: [&str; 7] = ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"];
    let (s, e) = (start.with_timezone(&Local), end.with_timezone(&Local));
    format!(
        "{}, {} · {} – {}",
        DAYS[s.weekday().num_days_from_monday() as usize],
        s.format("%d.%m."),
        s.format("%H:%M"),
        e.format("%H:%M")
    )
}

/// Writes the fixture mailbox into `store`.
pub fn seed_mailbox(store: &MailStore) -> Result<()> {
    let accounts = [
        Account {
            id: "fx-m365".into(),
            name: "Arbeit".into(),
            email: "jb@firma.example".into(),
            protocol: ProtocolKind::Exchange365,
            host: "graph.microsoft.com".into(),
            enabled: true,
        },
        Account {
            id: "fx-imap".into(),
            name: "Privat".into(),
            email: "privat@example.org".into(),
            protocol: ProtocolKind::Imap,
            host: "imap.mailbox.org:993".into(),
            enabled: true,
        },
        Account {
            id: "fx-ews".into(),
            name: "Archiv (Firma)".into(),
            email: "archiv@intern.local".into(),
            protocol: ProtocolKind::ExchangeOnPrem,
            host: "mail.intern.local/EWS/Exchange.asmx".into(),
            enabled: true,
        },
    ];

    for acc in &accounts {
        store.upsert_account(acc)?;
        for (suffix, name, role) in [
            ("inbox", "INBOX", FolderRole::Inbox),
            ("sent", "Sent", FolderRole::Sent),
            ("drafts", "Drafts", FolderRole::Drafts),
            ("archive", "Archive", FolderRole::Archive),
            ("trash", "Trash", FolderRole::Trash),
        ] {
            store.upsert_folder(&Folder {
                id: format!("{}-{suffix}", acc.id),
                account_id: acc.id.clone(),
                name: name.into(),
                remote_name: name.into(),
                role,
                unread_count: 0,
            })?;
        }
    }

    // Custom folders
    store.upsert_folder(&Folder {
        id: "fx-imap-invoices".into(),
        account_id: "fx-imap".into(),
        name: "Rechnungen".into(),
        remote_name: "Rechnungen".into(),
        role: FolderRole::Custom,
        unread_count: 0,
    })?;
    store.upsert_folder(&Folder {
        id: "fx-imap-github".into(),
        account_id: "fx-imap".into(),
        name: "GitHub / CI".into(),
        remote_name: "GitHub".into(),
        role: FolderRole::Custom,
        unread_count: 0,
    })?;

    let now = Utc::now();
    // The events start on full hours; the invite in Anna's mail is the first of them.
    let hour = now.duration_trunc(Duration::hours(1)).unwrap_or(now);
    let review_start = hour + Duration::hours(2);
    let review_end = review_start + Duration::minutes(45);
    let messages = [
        Message {
            id: "msg-1".into(),
            account_id: "fx-m365".into(),
            account_protocol: ProtocolKind::Exchange365,
            folder_id: "fx-m365-inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "AAMkAD1001".into(),
            sender_name: "Anna Weber".into(),
            sender_email: "a.weber@acme-corp.example".into(),
            recipients: vec!["jb@firma.example".into()],
            subject: "Architektur-Review: Q1 Release & Exchange Migration".into(),
            snippet: "Hi! Kannst du vor dem Termin kurz drüberschauen? Ich habe die Agenda angehängt.".into(),
            body_text: concat!(
                "Moin,\n\n",
                "kurzes Update vor unserem Review: Die Postfächer für das Core-Team laufen bereits sauber über Microsoft 365 (Graph API + OAuth2), der Legacy-Exchange-Server bleibt für das Archiv-Team noch bis Q2 online.\n\n",
                "Schau dir gerne schon mal die Checkliste im Anhang an — besonders Punkt 3 (schlanker Delta-Sync ohne Electron-Overhead) passt perfekt zu vexel-mail.\n\n",
                "Viele Grüße\nAnna"
            ).into(),
            body_html: Some(concat!(
                "<h2>Architektur-Review Q1</h2>",
                "<p>Moin,</p>",
                "<p>kurzes Update vor unserem Review: Die Postfächer für das Core-Team laufen bereits sauber über <b>Microsoft 365 (Graph API + OAuth2)</b>, der Legacy-Exchange-Server bleibt für das Archiv-Team noch bis Q2 online.</p>",
                "<blockquote>Hinweis: Punkt 3 (schlanker Delta-Sync ohne Electron-Overhead) passt perfekt zu vexel-mail.</blockquote>",
                "<ul><li>M365 Graph Delta-Sync testen</li><li>Entra ID App-Registration prüfen</li></ul>",
                "<p><a href=\"https://learn.microsoft.com/graph/api/resources/mail-api-overview\">Microsoft Graph Mail API Doku öffnen</a></p>",
                "<hr/><p>Viele Grüße, Anna</p>"
            ).into()),
            received_at: now - Duration::minutes(18),
            unread: true,
            flagged: true,
            attachments: vec![
                Attachment {
                    id: "att-1".into(),
                    filename: "Q1-Roadmap-2027.pdf".into(),
                    mime_type: "application/pdf".into(),
                    size_bytes: 1_468_006,
                    local_path: None,
                },
                Attachment {
                    id: "att-2".into(),
                    filename: "Migration-Checklist.md".into(),
                    mime_type: "text/markdown".into(),
                    size_bytes: 18_432,
                    local_path: None,
                },
            ],
            invite: Some(MeetingInvite {
                title: "Architektur-Review Q1 · Teams Meeting".into(),
                when_label: when_label(review_start, review_end),
                location: "Raum B2 / Microsoft Teams".into(),
                event_id: Some("evt-fx-1".into()),
                meeting_url: Some("https://teams.microsoft.com/l/meetup-join/demo".into()),
                status: EventResponseStatus::None,
            }),
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        },
        Message {
            id: "msg-2".into(),
            account_id: "fx-imap".into(),
            account_protocol: ProtocolKind::Imap,
            folder_id: "fx-imap-inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "41802".into(),
            sender_name: "GitHub Actions".into(),
            sender_email: "notifications@github.com".into(),
            recipients: vec!["privat@example.org".into()],
            subject: "[vexel-mail] CI passed: feat/milestone-1-ui (#12)".into(),
            snippet: "All 28 tests passed in 3.2s · clippy clean · release binary 5.8 MB".into(),
            body_text: concat!(
                "Workflow Run #12 auf Branch main wurde erfolgreich abgeschlossen.\n\n",
                "Zusammenfassung:\n",
                "  cargo test --workspace    PASS (28 passed, 0 failed)\n",
                "  cargo clippy -D warnings  CLEAN\n",
                "  vexel-mail (release)      5.8 MB · RSS idle ~34 MB\n\n",
                "Alle Checks grün."
            ).into(),
            body_html: None,
            received_at: now - Duration::hours(2),
            unread: true,
            flagged: false,
            attachments: vec![],
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: Some("https://github.com/notifications/unsubscribe-demo".into()),
            raw_headers: None,
        },
        Message {
            id: "msg-3".into(),
            account_id: "fx-imap".into(),
            account_protocol: ProtocolKind::Imap,
            folder_id: "fx-imap-inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "41799".into(),
            sender_name: "Lukas Hartmann".into(),
            sender_email: "lukas@example.org".into(),
            recipients: vec!["privat@example.org".into()],
            subject: "Re: Kaffee nächste Woche + NixOS Flake".into(),
            snippet: "Klingt super! Dienstag ab 15 Uhr passt mir perfekt. Schick mir gerne dein Home-Manager Modul.".into(),
            body_text: concat!(
                "Hey!\n\n",
                "Klingt super — Dienstag ab 15 Uhr passt mir perfekt. Bin echt gespannt auf deinen neuen Mail-Client, Thunderbird zieht bei mir gerade wieder 1,1 GB RAM nur fürs Rumliegen.\n\n",
                "Wenn vexel-mail auch außerhalb von vexel-de auf Hyprland/KDE läuft, teste ich das direkt mit meinem mailbox.org IMAP-Postfach!\n\n",
                "Bis Dienstag,\nLukas"
            ).into(),
            body_html: None,
            received_at: now - Duration::hours(5),
            unread: false,
            flagged: false,
            attachments: vec![],
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        },
        Message {
            id: "msg-4".into(),
            account_id: "fx-ews".into(),
            account_protocol: ProtocolKind::ExchangeOnPrem,
            folder_id: "fx-ews-inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "EWS-99142".into(),
            sender_name: "IT-Betrieb (On-Prem)".into(),
            sender_email: "exchange-admin@intern.local".into(),
            recipients: vec!["archiv@intern.local".into()],
            subject: "Wartungsfenster Exchange 2019 CU14 am Samstag".into(),
            snippet: "Zwischen 02:00 und 04:00 Uhr wird das Sicherheitsupdate eingespielt. EWS kurz nicht erreichbar.".into(),
            body_text: concat!(
                "Hallo zusammen,\n\n",
                "am kommenden Samstag zwischen 02:00 und 04:00 Uhr spielen wir das aktuelle Cumulative Update auf unserem On-Premises Exchange Server ein.\n\n",
                "EWS- und IMAP-Verbindungen werden in diesem Zeitraum kurzzeitig unterbrochen. Dank lokalem SQLite-Cache in vexel-mail bleiben alle bisherigen Mails natürlich offline lesbar.\n\n",
                "Viele Grüße\nIT-Betrieb"
            ).into(),
            body_html: None,
            received_at: now - Duration::days(1),
            unread: false,
            flagged: true,
            attachments: vec![Attachment {
                id: "att-3".into(),
                filename: "Wartungsplan_KW51.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 319_488,
                local_path: None,
            }],
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        },
        Message {
            id: "msg-5".into(),
            account_id: "fx-imap".into(),
            account_protocol: ProtocolKind::Imap,
            folder_id: "fx-imap-inbox".into(),
            folder_role: FolderRole::Inbox,
            remote_uid: "41750".into(),
            sender_name: "Hetzner Billing".into(),
            sender_email: "billing@hetzner.com".into(),
            recipients: vec!["privat@example.org".into()],
            subject: "Rechnung #2026-12-88412 verfügbar (CX32)".into(),
            snippet: "Ihre monatliche Rechnung über 8,21 EUR liegt im PDF-Format als Anhang bei.".into(),
            body_text: concat!(
                "Sehr geehrter Kunde,\n\n",
                "anbei erhalten Sie Ihre aktuelle Rechnung für Dezember 2026 (Cloud Server CX32 + Backup-Snapshot).\n",
                "Der Betrag von 8,21 EUR wird automatisch per SEPA-Lastschrift eingezogen.\n\n",
                "Mit freundlichen Grüßen\nIhr Hetzner Online Team"
            ).into(),
            body_html: None,
            received_at: now - Duration::days(2),
            unread: false,
            flagged: false,
            attachments: vec![Attachment {
                id: "att-4".into(),
                filename: "Hetzner_2026-12-88412.pdf".into(),
                mime_type: "application/pdf".into(),
                size_bytes: 96_256,
                local_path: None,
            }],
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        },
        Message {
            id: "msg-draft-1".into(),
            account_id: "fx-m365".into(),
            account_protocol: ProtocolKind::Exchange365,
            folder_id: "fx-m365-drafts".into(),
            folder_role: FolderRole::Drafts,
            remote_uid: "DRAFT-1".into(),
            sender_name: "Ich (Entwurf)".into(),
            sender_email: "jb@firma.example".into(),
            recipients: vec!["a.weber@acme-corp.example".into()],
            subject: "Entwurf: Entra ID App-Registration für vexel-mail".into(),
            snippet: "Redirect URI http://127.0.0.1/callback mit PKCE + Mail.ReadWrite, Mail.Send, User.Read und offline_access.".into(),
            body_text: "Redirect URI http://127.0.0.1/callback mit PKCE + Mail.ReadWrite, Mail.Send, User.Read und offline_access.".into(),
            body_html: None,
            received_at: now - Duration::minutes(45),
            unread: false,
            flagged: false,
            attachments: vec![],
            invite: None,
            reply_to: Vec::new(),
            crypto: None,
            list_unsubscribe: None,
            raw_headers: None,
        },
    ];

    for msg in &messages {
        store.upsert_message(msg)?;
    }

    let events = [
        CalendarEvent {
            id: "evt-fx-1".into(),
            account_id: "fx-m365".into(),
            remote_id: "AAMkEVT1".into(),
            title: "Architektur-Review Q1 · Teams Meeting".into(),
            start_at: review_start,
            end_at: review_end,
            location: "Raum B2 / Microsoft Teams".into(),
            organizer_name: "Anna Weber".into(),
            organizer_email: "a.weber@acme-corp.example".into(),
            is_all_day: false,
            response_status: EventResponseStatus::Accepted,
            body_preview: "Agenda: M365 Graph Delta-Sync, Entra ID Scopes & Release Q1.".into(),
            meeting_url: Some("https://teams.microsoft.com/l/meetup-join/demo".into()),
            reminder_minutes: None,
        },
        CalendarEvent {
            id: "evt-fx-2".into(),
            account_id: "fx-m365".into(),
            remote_id: "AAMkEVT2".into(),
            title: "Sprint Planning & VEXEL DE Sync".into(),
            start_at: hour + Duration::days(1) + Duration::hours(1),
            end_at: hour + Duration::days(1) + Duration::hours(2),
            location: "Online (Teams)".into(),
            organizer_name: "Jonas Brandt".into(),
            organizer_email: "jb@firma.example".into(),
            is_all_day: false,
            response_status: EventResponseStatus::Organizer,
            body_preview: "Planung der nächsten Meilensteine für vexel-mail und vexel-de.".into(),
            meeting_url: Some("https://teams.microsoft.com/l/meetup-join/demo-2".into()),
            reminder_minutes: None,
        },
        CalendarEvent {
            id: "evt-fx-3".into(),
            account_id: "fx-imap".into(),
            remote_id: "LOCAL-EVT-3".into(),
            title: "Kaffee mit Lukas (NixOS Flake)".into(),
            start_at: hour + Duration::days(3) + Duration::hours(4),
            end_at: hour + Duration::days(3) + Duration::hours(5),
            location: "Rösterei Mitte".into(),
            organizer_name: "Lukas Hartmann".into(),
            organizer_email: "lukas@example.org".into(),
            is_all_day: false,
            response_status: EventResponseStatus::Tentative,
            body_preview: "Home-Manager Modul & Wayland Desktop-Integration besprechen.".into(),
            meeting_url: None,
            reminder_minutes: None,
        },
    ];
    for ev in &events {
        store.upsert_event(ev)?;
    }

    let contacts = [
        Contact {
            id: "ct-fx-1".into(),
            account_id: "fx-m365".into(),
            remote_id: "AAMkCT1".into(),
            display_name: "Anna Weber".into(),
            email: "a.weber@acme-corp.example".into(),
            phone: "+49 30 555 0192".into(),
            company: "ACME Corp GmbH".into(),
            job_title: "Principal Architect".into(),
            notes: "Exchange 365 & Cloud-Migration".into(),
            source: ContactSource::Graph,
        },
        Contact {
            id: "ct-fx-2".into(),
            account_id: "fx-imap".into(),
            remote_id: "LOCAL-CT2".into(),
            display_name: "Lukas Hartmann".into(),
            email: "lukas@example.org".into(),
            phone: "+49 170 555 4210".into(),
            company: "Open Source".into(),
            job_title: "Systems Engineer".into(),
            notes: "NixOS & Wayland".into(),
            source: ContactSource::Local,
        },
    ];
    for ct in &contacts {
        store.upsert_contact(ct)?;
    }

    Ok(())
}
