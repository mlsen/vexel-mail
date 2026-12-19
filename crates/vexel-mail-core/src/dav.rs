//! CalDAV / CardDAV for IMAP accounts (Nextcloud, mailbox.org, Posteo, Fastmail, iCloud with
//! an app password, …): same login as IMAP, Basic auth over HTTPS.
//!
//! The configured URL may be a calendar/address book itself, the collection home that lists
//! them, or the DAV root (the principal is then discovered via `current-user-principal`).

use std::collections::HashSet;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use tracing::{debug, info};

use crate::config::AccountConfig;
use crate::error::{CoreError, Result};
use crate::graph_auth::https_agent;
use crate::i18n::{t, tf};
use crate::model::{CalendarEvent, Contact, ContactSource, EventResponseStatus, NewEventDraft};
use crate::rich_html::parse_ics_events;
use crate::secrets::CredentialStore;
use crate::store::MailStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Collection {
    Calendar,
    AddressBook,
}

pub struct DavClient {
    account_id: String,
    auth: String,
}

impl DavClient {
    pub fn from_config(cfg: &AccountConfig, secrets: &CredentialStore) -> Result<Self> {
        let password = secrets.resolve_password(&cfg.id, cfg.password_cmd.as_deref())?;
        Ok(Self::with_password(cfg, &password))
    }

    pub fn with_password(cfg: &AccountConfig, password: &str) -> Self {
        let user = cfg.effective_username();
        Self {
            account_id: cfg.id.clone(),
            auth: format!("Basic {}", BASE64_STD.encode(format!("{user}:{password}"))),
        }
    }

    fn request(&self, method: &str, url: &str, depth: Option<&str>, body: &str) -> Result<String> {
        if !url.starts_with("https://") && !url.starts_with("http://localhost") {
            return Err(CoreError::Backend(tf(
                "mail.core.dav.needs_https",
                &[("url", url)],
            )));
        }
        let mut req = https_agent()?
            .request(method, url)
            .set("Authorization", &self.auth)
            .set("Content-Type", "application/xml; charset=utf-8");
        if let Some(d) = depth {
            req = req.set("Depth", d);
        }
        match req.send_string(body) {
            Ok(resp) => resp.into_string().map_err(|e| {
                CoreError::Backend(tf(
                    "mail.core.dav.unreadable_response",
                    &[("err", &e.to_string())],
                ))
            }),
            Err(ureq::Error::Status(401, _)) => {
                Err(CoreError::Backend(t("mail.core.dav.login_rejected")))
            }
            Err(ureq::Error::Status(code, _)) => Err(CoreError::Backend(format!(
                "DAV {method} {url}: HTTP {code}"
            ))),
            Err(err) => Err(CoreError::Backend(tf(
                "mail.core.dav.network_error",
                &[("err", &err.to_string())],
            ))),
        }
    }

    /// Calendars / address books at or below `url` (see module docs).
    fn find_collections(&self, url: &str, kind: Collection) -> Result<Vec<String>> {
        let found = self.list_collections(url, kind)?;
        if !found.is_empty() {
            return Ok(found);
        }
        // DAV root or principal URL: principal → home set → its collections.
        let home_prop = match kind {
            Collection::Calendar => "<c:calendar-home-set/>",
            Collection::AddressBook => "<card:addressbook-home-set/>",
        };
        let home_name = match kind {
            Collection::Calendar => "calendar-home-set",
            Collection::AddressBook => "addressbook-home-set",
        };
        let propfind = |props: &str| {
            format!(
                r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:prop>{props}</d:prop></d:propfind>"#
            )
        };
        let xml = self.request(
            "PROPFIND",
            url,
            Some("0"),
            &propfind(&format!("<d:current-user-principal/>{home_prop}")),
        )?;
        let mut home = first_href_in(&xml, home_name);
        if home.is_none() {
            if let Some(principal) = first_href_in(&xml, "current-user-principal") {
                let principal = resolve(url, &principal)?;
                let xml = self.request("PROPFIND", &principal, Some("0"), &propfind(home_prop))?;
                home = first_href_in(&xml, home_name);
            }
        }
        match home {
            Some(h) => self.list_collections(&resolve(url, &h)?, kind),
            None => Ok(Vec::new()),
        }
    }

    fn list_collections(&self, url: &str, kind: Collection) -> Result<Vec<String>> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let xml = self.request("PROPFIND", url, Some("1"), body)?;
        let marker = match kind {
            Collection::Calendar => "calendar",
            Collection::AddressBook => "addressbook",
        };
        let mut out = Vec::new();
        for resp in xml_elements(&xml, "response") {
            let Some(href) = xml_elements(resp, "href").first().map(|h| xml_unescape(h)) else {
                continue;
            };
            let is_kind = xml_elements(resp, "resourcetype")
                .first()
                .is_some_and(|rt| xml_has_element(rt, marker));
            if is_kind {
                let abs = resolve(url, href.trim())?;
                if !out.contains(&abs) {
                    out.push(abs);
                }
            }
        }
        Ok(out)
    }

    /// `(href, iCalendar)` of all events in `[from, to)`, series expanded by the server.
    fn calendar_objects(
        &self,
        calendar: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(String, String)>> {
        let f = from.format("%Y%m%dT%H%M%SZ");
        let t = to.format("%Y%m%dT%H%M%SZ");
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data><c:expand start="{f}" end="{t}"/></c:calendar-data></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="{f}" end="{t}"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#
        );
        let xml = self.request("REPORT", calendar, Some("1"), &body)?;
        Ok(multistatus_data(&xml, "calendar-data"))
    }

    fn address_objects(&self, book: &str) -> Result<Vec<(String, String)>> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><card:addressbook-query xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><card:address-data/></d:prop></card:addressbook-query>"#;
        let xml = self.request("REPORT", book, Some("1"), body)?;
        Ok(multistatus_data(&xml, "address-data"))
    }

    /// Syncs the events of all calendars at `url` for `[now - 60d, now + 365d]`.
    pub fn sync_calendar(&self, store: &MailStore, url: &str) -> Result<usize> {
        let from = (Utc::now() - Duration::days(60))
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc();
        let to = from + Duration::days(60 + 366);
        let calendars = self.find_collections(url, Collection::Calendar)?;
        if calendars.is_empty() {
            return Err(CoreError::Backend(tf(
                "mail.core.dav.no_calendar",
                &[("url", url)],
            )));
        }
        let mut seen = HashSet::new();
        let mut complete = true;
        for cal in &calendars {
            let objects = match self.calendar_objects(cal, from, to) {
                Ok(o) => o,
                Err(err) => {
                    debug!(calendar = %cal, error = %err, "CalDAV calendar skipped");
                    complete = false;
                    continue;
                }
            };
            for (href, ics) in objects {
                for ev in parse_ics_events(&ics) {
                    if ev.cancelled {
                        continue;
                    }
                    let key = format!(
                        "{href}#{}",
                        ev.recurrence_id
                            .clone()
                            .unwrap_or_else(|| ev.start.to_rfc3339())
                    );
                    let event = CalendarEvent {
                        id: format!("dav-{}-{:016x}", self.account_id, fnv(&key)),
                        account_id: self.account_id.clone(),
                        remote_id: key,
                        title: if ev.summary.trim().is_empty() {
                            t("mail.core.untitled")
                        } else {
                            ev.summary.trim().to_string()
                        },
                        start_at: ev.start,
                        end_at: ev.end,
                        location: ev.location,
                        organizer_name: ev.organizer_name,
                        organizer_email: ev.organizer_email,
                        is_all_day: ev.all_day,
                        response_status: EventResponseStatus::None,
                        body_preview: ev.description.chars().take(2000).collect(),
                        meeting_url: ev.url,
                        reminder_minutes: None,
                    };
                    seen.insert(event.id.clone());
                    store.upsert_event(&event)?;
                }
            }
        }
        if complete {
            store.prune_remote_events(&self.account_id, from, to, &seen)?;
        }
        info!(account = %self.account_id, events = seen.len(), "synced CalDAV calendar");
        Ok(seen.len())
    }

    /// Syncs the contacts of all address books at `url`.
    pub fn sync_contacts(&self, store: &MailStore, url: &str) -> Result<usize> {
        let books = self.find_collections(url, Collection::AddressBook)?;
        if books.is_empty() {
            return Err(CoreError::Backend(tf(
                "mail.core.dav.no_address_book",
                &[("url", url)],
            )));
        }
        let mut seen = HashSet::new();
        let mut complete = true;
        for book in &books {
            let objects = match self.address_objects(book) {
                Ok(o) => o,
                Err(err) => {
                    debug!(book = %book, error = %err, "CardDAV address book skipped");
                    complete = false;
                    continue;
                }
            };
            for (href, vcf) in objects {
                for card in parse_vcards(&vcf) {
                    let email = card.emails.first().cloned().unwrap_or_default();
                    let name = if card.full_name.trim().is_empty() {
                        email.clone()
                    } else {
                        card.full_name.trim().to_string()
                    };
                    if name.is_empty() {
                        continue;
                    }
                    let key = format!("{href}#{}", card.uid);
                    let ct = Contact {
                        id: format!("carddav-{}-{:016x}", self.account_id, fnv(&key)),
                        account_id: self.account_id.clone(),
                        remote_id: key,
                        display_name: name,
                        email,
                        phone: card.phones.first().cloned().unwrap_or_default(),
                        company: card.org,
                        job_title: card.title,
                        notes: card.note,
                        source: ContactSource::CardDav,
                    };
                    seen.insert(ct.id.clone());
                    store.upsert_contact(&ct)?;
                }
            }
        }
        if complete {
            store.prune_contacts(&self.account_id, ContactSource::CardDav, &seen)?;
        }
        info!(account = %self.account_id, contacts = seen.len(), "synced CardDAV contacts");
        Ok(seen.len())
    }

    /// Creates an event in the first calendar at `url`; returns it for the local cache.
    pub fn create_event(
        &self,
        url: &str,
        draft: &NewEventDraft,
        organizer: (&str, &str),
    ) -> Result<CalendarEvent> {
        let calendar = self
            .find_collections(url, Collection::Calendar)?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Backend(tf("mail.core.dav.no_calendar", &[("url", url)])))?;
        let uid = format!("{}@vexel-mail", uuid::Uuid::new_v4());
        let ics = event_ics(&uid, draft, organizer);
        let target = resolve(
            &format!("{}/", calendar.trim_end_matches('/')),
            &format!("{uid}.ics"),
        )?;
        let resp = https_agent()?
            .request("PUT", &target)
            .set("Authorization", &self.auth)
            .set("Content-Type", "text/calendar; charset=utf-8")
            .set("If-None-Match", "*")
            .send_string(&ics);
        match resp {
            Ok(_) => {}
            Err(ureq::Error::Status(code, _)) => {
                return Err(CoreError::Backend(format!("CalDAV PUT: HTTP {code}")))
            }
            Err(err) => {
                return Err(CoreError::Backend(tf(
                    "mail.core.dav.network_error",
                    &[("err", &err.to_string())],
                )))
            }
        }
        let href = url::Url::parse(&target)
            .map(|u| u.path().to_string())
            .unwrap_or(target);
        let key = format!("{href}#{}", draft.start_at.to_rfc3339());
        Ok(CalendarEvent {
            id: format!("dav-{}-{:016x}", self.account_id, fnv(&key)),
            account_id: self.account_id.clone(),
            remote_id: key,
            title: draft.title.trim().to_string(),
            start_at: draft.start_at,
            end_at: draft.end_at,
            location: draft.location.trim().to_string(),
            organizer_name: organizer.0.to_string(),
            organizer_email: organizer.1.to_string(),
            is_all_day: false,
            response_status: EventResponseStatus::Organizer,
            body_preview: draft.body.clone(),
            meeting_url: None,
            reminder_minutes: None,
        })
    }

    /// Updates an existing CalDAV event at its resource href (the part of `remote_id` before `#`).
    pub fn update_event(
        &self,
        base_url: &str,
        remote_id: &str,
        draft: &NewEventDraft,
        organizer: (&str, &str),
    ) -> Result<CalendarEvent> {
        let href = remote_id.split('#').next().unwrap_or(remote_id);
        let target = resolve(base_url, href)?;
        let uid = href
            .rsplit('/')
            .next()
            .and_then(|s| s.strip_suffix(".ics"))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("{}@vexel-mail", uuid::Uuid::new_v4()));
        let ics = event_ics(&uid, draft, organizer);
        let resp = https_agent()?
            .request("PUT", &target)
            .set("Authorization", &self.auth)
            .set("Content-Type", "text/calendar; charset=utf-8")
            .send_string(&ics);
        match resp {
            Ok(_) => {}
            Err(ureq::Error::Status(code, _)) => {
                return Err(CoreError::Backend(format!("CalDAV PUT: HTTP {code}")))
            }
            Err(err) => {
                return Err(CoreError::Backend(tf(
                    "mail.core.dav.network_error",
                    &[("err", &err.to_string())],
                )))
            }
        }
        let key = format!("{href}#{}", draft.start_at.to_rfc3339());
        Ok(CalendarEvent {
            id: format!("dav-{}-{:016x}", self.account_id, fnv(&key)),
            account_id: self.account_id.clone(),
            remote_id: key,
            title: draft.title.trim().to_string(),
            start_at: draft.start_at,
            end_at: draft.end_at,
            location: draft.location.trim().to_string(),
            organizer_name: organizer.0.to_string(),
            organizer_email: organizer.1.to_string(),
            is_all_day: false,
            response_status: EventResponseStatus::Organizer,
            body_preview: draft.body.clone(),
            meeting_url: None,
            reminder_minutes: None,
        })
    }

    /// Deletes a CalDAV event at its resource href (HTTP DELETE).
    pub fn delete_event(&self, base_url: &str, remote_id: &str) -> Result<()> {
        let href = remote_id.split('#').next().unwrap_or(remote_id);
        if href.is_empty() || !href.contains('/') {
            return Ok(());
        }
        let target = resolve(base_url, href)?;
        let resp = https_agent()?
            .request("DELETE", &target)
            .set("Authorization", &self.auth)
            .call();
        match resp {
            Ok(_) | Err(ureq::Error::Status(404 | 410, _)) => Ok(()),
            Err(ureq::Error::Status(code, _)) => {
                Err(CoreError::Backend(format!("CalDAV DELETE: HTTP {code}")))
            }
            Err(err) => Err(CoreError::Backend(tf(
                "mail.core.dav.network_error",
                &[("err", &err.to_string())],
            ))),
        }
    }

    /// Creates or updates a contact via CardDAV (`PUT <uid>.vcf`).
    pub fn upsert_contact(&self, url: &str, ct: &Contact) -> Result<Contact> {
        let (target, uid, href) = if !ct.remote_id.is_empty() && ct.remote_id.contains('/') {
            let target = resolve(url, &ct.remote_id)?;
            let uid = ct
                .remote_id
                .rsplit('/')
                .next()
                .and_then(|s| s.strip_suffix(".vcf"))
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("{}@vexel-mail", uuid::Uuid::new_v4()));
            (target, uid, ct.remote_id.clone())
        } else {
            let book = self
                .find_collections(url, Collection::AddressBook)?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    CoreError::Backend(tf("mail.core.dav.no_address_book", &[("url", url)]))
                })?;
            let uid = format!("{}@vexel-mail", uuid::Uuid::new_v4());
            let target = resolve(
                &format!("{}/", book.trim_end_matches('/')),
                &format!("{uid}.vcf"),
            )?;
            let href = url::Url::parse(&target)
                .map(|u| u.path().to_string())
                .unwrap_or_else(|_| target.clone());
            (target, uid, href)
        };
        let vcard = contact_to_vcard(ct, &uid);
        let resp = https_agent()?
            .request("PUT", &target)
            .set("Authorization", &self.auth)
            .set("Content-Type", "text/vcard; charset=utf-8")
            .send_string(&vcard);
        match resp {
            Ok(_) => {}
            Err(ureq::Error::Status(code, _)) => {
                return Err(CoreError::Backend(format!("CardDAV PUT: HTTP {code}")))
            }
            Err(err) => {
                return Err(CoreError::Backend(tf(
                    "mail.core.dav.network_error",
                    &[("err", &err.to_string())],
                )))
            }
        }
        Ok(Contact {
            id: if ct.source == ContactSource::CardDav && !ct.id.is_empty() {
                ct.id.clone()
            } else {
                format!("carddav-{}-{:016x}", self.account_id, fnv(&href))
            },
            account_id: self.account_id.clone(),
            remote_id: href,
            source: ContactSource::CardDav,
            ..ct.clone()
        })
    }

    /// Deletes a CardDAV contact resource (HTTP DELETE).
    pub fn delete_contact(&self, base_url: &str, remote_id: &str) -> Result<()> {
        if remote_id.is_empty() || !remote_id.contains('/') {
            return Ok(());
        }
        let target = resolve(base_url, remote_id)?;
        let resp = https_agent()?
            .request("DELETE", &target)
            .set("Authorization", &self.auth)
            .call();
        match resp {
            Ok(_) | Err(ureq::Error::Status(404 | 410, _)) => Ok(()),
            Err(ureq::Error::Status(code, _)) => {
                Err(CoreError::Backend(format!("CardDAV DELETE: HTTP {code}")))
            }
            Err(err) => Err(CoreError::Backend(tf(
                "mail.core.dav.network_error",
                &[("err", &err.to_string())],
            ))),
        }
    }
}

/// Serializes one `Contact` to vCard 3.0.
pub fn contact_to_vcard(ct: &Contact, uid: &str) -> String {
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace(';', "\\;")
            .replace(',', "\\,")
            .replace('\n', "\\n")
    };
    let mut out = String::from("BEGIN:VCARD\r\nVERSION:3.0\r\n");
    out.push_str(&format!("UID:{uid}\r\n"));
    let fn_val = if ct.display_name.trim().is_empty() {
        ct.email.trim()
    } else {
        ct.display_name.trim()
    };
    out.push_str(&format!("FN:{}\r\n", esc(fn_val)));
    let mut parts = fn_val.split_whitespace();
    let first = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        out.push_str(&format!("N:{};;;;\r\n", esc(first)));
    } else {
        out.push_str(&format!("N:{};{};;;\r\n", esc(&rest.join(" ")), esc(first)));
    }
    if !ct.email.trim().is_empty() {
        out.push_str(&format!("EMAIL;TYPE=INTERNET:{}\r\n", ct.email.trim()));
    }
    if !ct.phone.trim().is_empty() {
        out.push_str(&format!("TEL;TYPE=CELL:{}\r\n", ct.phone.trim()));
    }
    if !ct.company.trim().is_empty() {
        out.push_str(&format!("ORG:{}\r\n", esc(ct.company.trim())));
    }
    if !ct.job_title.trim().is_empty() {
        out.push_str(&format!("TITLE:{}\r\n", esc(ct.job_title.trim())));
    }
    if !ct.notes.trim().is_empty() {
        out.push_str(&format!("NOTE:{}\r\n", esc(ct.notes.trim())));
    }
    out.push_str("END:VCARD\r\n");
    out
}

/// Serializes a list of contacts into a multi-card `.vcf` string.
pub fn contacts_to_vcards(contacts: &[Contact]) -> String {
    let mut out = String::new();
    for ct in contacts {
        let uid = if !ct.id.is_empty() {
            ct.id.as_str()
        } else {
            ct.email.as_str()
        };
        out.push_str(&contact_to_vcard(ct, uid));
    }
    out
}

/// iCalendar object for a new event (times in UTC, attendees invited by the server if it
/// does scheduling).
fn event_ics(uid: &str, draft: &NewEventDraft, organizer: (&str, &str)) -> String {
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace(';', "\\;")
            .replace(',', "\\,")
            .replace('\n', "\\n")
    };
    let t = |d: DateTime<Utc>| d.format("%Y%m%dT%H%M%SZ").to_string();
    let mut out = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//VEXEL//vexel-mail//DE\r\nBEGIN:VEVENT\r\n",
    );
    out.push_str(&format!("UID:{uid}\r\n"));
    out.push_str(&format!("DTSTAMP:{}\r\n", t(Utc::now())));
    out.push_str(&format!("DTSTART:{}\r\n", t(draft.start_at)));
    out.push_str(&format!("DTEND:{}\r\n", t(draft.end_at)));
    if let Some(rrule) = draft.recurrence.rrule_str() {
        out.push_str(&format!("RRULE:{rrule}\r\n"));
    }
    out.push_str(&format!("SUMMARY:{}\r\n", esc(draft.title.trim())));
    if !draft.location.trim().is_empty() {
        out.push_str(&format!("LOCATION:{}\r\n", esc(draft.location.trim())));
    }
    if !draft.body.trim().is_empty() {
        out.push_str(&format!("DESCRIPTION:{}\r\n", esc(draft.body.trim())));
    }
    if !draft.attendees.is_empty() {
        out.push_str(&format!(
            "ORGANIZER;CN={}:mailto:{}\r\n",
            esc(organizer.0),
            organizer.1
        ));
        for a in &draft.attendees {
            out.push_str(&format!(
                "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{a}\r\n"
            ));
        }
    }
    out.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    out
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn resolve(base: &str, href: &str) -> Result<String> {
    url::Url::parse(base)
        .and_then(|b| b.join(href))
        .map(|u| u.to_string())
        .map_err(|e| {
            CoreError::Backend(tf(
                "mail.core.dav.invalid_address",
                &[("href", href), ("err", &e.to_string())],
            ))
        })
}

/// `(href, data)` of every response of a multistatus that carries `data_name`.
fn multistatus_data(xml: &str, data_name: &str) -> Vec<(String, String)> {
    xml_elements(xml, "response")
        .into_iter()
        .filter_map(|resp| {
            let href = xml_unescape(xml_elements(resp, "href").first()?.trim());
            let data = xml_unescape(xml_elements(resp, data_name).first()?);
            (!data.trim().is_empty()).then_some((href, data))
        })
        .collect()
}

fn first_href_in(xml: &str, prop: &str) -> Option<String> {
    let inner = xml_elements(xml, prop).into_iter().next()?;
    xml_elements(inner, "href")
        .first()
        .map(|h| xml_unescape(h.trim()))
}

/// Contents of every `<p:name …>…</p:name>` (any namespace prefix), outermost first.
fn xml_elements<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = xml[i..].find('<') {
        let start = i + off;
        let rest = &xml[start + 1..];
        let tag_end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        let full = &rest[..tag_end];
        let local = full.rsplit(':').next().unwrap_or(full);
        if full.starts_with(['/', '?', '!']) || local != name {
            i = start + 1;
            continue;
        }
        let Some(gt) = rest.find('>') else {
            break;
        };
        let open_end = start + 1 + gt + 1;
        if rest[..gt].ends_with('/') {
            out.push("");
            i = open_end;
            continue;
        }
        let close = format!("</{full}>");
        match xml[open_end..].find(&close) {
            Some(c) => {
                out.push(&xml[open_end..open_end + c]);
                i = open_end + c + close.len();
            }
            None => break,
        }
    }
    out
}

fn xml_has_element(xml: &str, name: &str) -> bool {
    !xml_elements(xml, name).is_empty()
}

fn xml_unescape(s: &str) -> String {
    let s = s.trim_start();
    if let Some(cdata) = s
        .strip_prefix("<![CDATA[")
        .and_then(|r| r.rsplit_once("]]>").map(|(a, _)| a))
    {
        return cdata.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';').filter(|n| *n <= 10) else {
            out.push('&');
            rest = after;
            continue;
        };
        let ent = &after[..semi];
        let ch = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VCard {
    pub uid: String,
    pub full_name: String,
    pub emails: Vec<String>,
    pub phones: Vec<String>,
    pub org: String,
    pub title: String,
    pub note: String,
}

/// Parses the vCards (3.0/4.0) of a text: name, mail addresses, phones, organisation.
pub fn parse_vcards(text: &str) -> Vec<VCard> {
    let unfolded = text
        .replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "")
        .replace("\n\t", "");
    let unescape = |v: &str| {
        v.replace("\\n", "\n")
            .replace("\\N", "\n")
            .replace("\\,", ",")
            .replace("\\;", ";")
            .replace("\\\\", "\\")
    };
    let mut out = Vec::new();
    let mut cur: Option<(VCard, String)> = None;
    for raw in unfolded.lines() {
        let line = raw.trim_end_matches('\r');
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VCARD" {
            cur = Some((VCard::default(), String::new()));
            continue;
        }
        if upper == "END:VCARD" {
            if let Some((mut card, n)) = cur.take() {
                if card.full_name.trim().is_empty() {
                    // N:Family;Given;… → "Given Family"
                    let parts: Vec<&str> = n.split(';').collect();
                    card.full_name = [parts.get(1), parts.first()]
                        .into_iter()
                        .flatten()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                }
                out.push(card);
            }
            continue;
        }
        let Some((card, n)) = cur.as_mut() else {
            continue;
        };
        let Some((head, value)) = line.split_once(':') else {
            continue;
        };
        let name = head.split(';').next().unwrap_or(head);
        // Apple groups: "item1.EMAIL"
        let name = name.rsplit('.').next().unwrap_or(name).to_ascii_uppercase();
        let value = unescape(value.trim());
        match name.as_str() {
            "UID" => card.uid = value,
            "FN" => card.full_name = value,
            "N" => *n = value,
            "EMAIL" if !value.is_empty() => card.emails.push(value),
            "TEL" if !value.is_empty() => card
                .phones
                .push(value.trim_start_matches("tel:").to_string()),
            "ORG" => card.org = value.split(';').next().unwrap_or("").trim().to_string(),
            "TITLE" => card.title = value,
            "NOTE" => card.note = value,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_elements_ignore_prefixes() {
        let xml = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/cal/a.ics</d:href><d:propstat><d:prop><cal:calendar-data>BEGIN:VCALENDAR&#13;
X&amp;Y</cal:calendar-data></d:prop></d:propstat></d:response><D:response xmlns:D="DAV:"><D:href>/cal/b.ics</D:href><D:propstat><D:prop><D:resourcetype><D:collection/><C:calendar xmlns:C="urn:ietf:params:xml:ns:caldav"/></D:resourcetype></D:prop></D:propstat></D:response></d:multistatus>"#;
        let data = multistatus_data(xml, "calendar-data");
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].0, "/cal/a.ics");
        assert_eq!(data[0].1, "BEGIN:VCALENDAR\r\nX&Y");
        let resps = xml_elements(xml, "response");
        assert_eq!(resps.len(), 2);
        assert!(xml_has_element(
            xml_elements(resps[1], "resourcetype")[0],
            "calendar"
        ));
        assert!(!xml_has_element(resps[0], "resourcetype"));
        assert_eq!(xml_unescape("<![CDATA[a<b]]>"), "a<b");
    }

    #[test]
    fn vcards_are_parsed() {
        let vcf = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:u1\r\nN:Weber;Anna;;;\r\nitem1.EMAIL;TYPE=INTERNET:anna@x.de\r\nTEL;TYPE=CELL:+49 170 1\r\nORG:ACME GmbH;IT\r\nTITLE:CTO\r\nNOTE:Zeile 1\\nZeile 2\r\nEND:VCARD\r\nBEGIN:VCARD\r\nFN:Bob\r\nEND:VCARD\r\n";
        let cards = parse_vcards(vcf);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].full_name, "Anna Weber");
        assert_eq!(cards[0].emails, vec!["anna@x.de"]);
        assert_eq!(cards[0].phones, vec!["+49 170 1"]);
        assert_eq!(cards[0].org, "ACME GmbH");
        assert_eq!(cards[0].note, "Zeile 1\nZeile 2");
        assert_eq!(cards[1].full_name, "Bob");
    }

    #[test]
    fn new_event_ics_is_escaped() {
        let draft = NewEventDraft {
            account_id: "a".into(),
            title: "Review; Q1, final".into(),
            start_at: DateTime::parse_from_rfc3339("2026-12-15T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            end_at: DateTime::parse_from_rfc3339("2026-12-15T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            location: String::new(),
            attendees: vec!["b@x.de".into()],
            body: "Zeile\nZwei".into(),
            recurrence: crate::model::RecurrenceRule::Weekly,
        };
        let ics = event_ics("u@x", &draft, ("Anna", "anna@x.de"));
        assert!(ics.contains("RRULE:FREQ=WEEKLY\r\n"));
        assert!(ics.contains("SUMMARY:Review\\; Q1\\, final\r\n"));
        assert!(ics.contains("DTSTART:20261215T090000Z\r\n"));
        assert!(ics.contains("DESCRIPTION:Zeile\\nZwei\r\n"));
        assert!(ics.contains("ATTENDEE;"));
        let back = parse_ics_events(&ics);
        assert_eq!(back[0].summary, "Review; Q1, final");
    }

    #[test]
    fn vcard_export_round_trips_through_parser() {
        let ct = Contact {
            id: "c1".into(),
            account_id: "a".into(),
            remote_id: String::new(),
            display_name: "Anna Weber".into(),
            email: "anna@acme.de".into(),
            phone: "+49 30 555".into(),
            company: "ACME; GmbH".into(),
            job_title: "Architect".into(),
            notes: "Zeile 1\nZeile 2".into(),
            source: ContactSource::Local,
        };
        let vcf = contacts_to_vcards(&[ct]);
        let parsed = parse_vcards(&vcf);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].full_name, "Anna Weber");
        assert_eq!(parsed[0].emails, vec!["anna@acme.de"]);
        assert_eq!(parsed[0].phones, vec!["+49 30 555"]);
        assert_eq!(parsed[0].title, "Architect");
        assert_eq!(parsed[0].note, "Zeile 1\nZeile 2");
    }
}
