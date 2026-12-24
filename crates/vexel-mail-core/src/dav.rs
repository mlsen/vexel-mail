//! CalDAV / CardDAV for IMAP accounts (Nextcloud, mailbox.org, Posteo, Fastmail, iCloud with
//! an app password, …): same login as IMAP, Basic auth over HTTPS.
//!
//! The configured URL may be a calendar/address book itself, the collection home that lists
//! them, or the DAV root (the principal is then discovered via `current-user-principal`).

use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::{DateTime, Datelike, Duration, Utc};
use tracing::{debug, info};

use crate::config::AccountConfig;
use crate::error::{CoreError, Result};
use crate::http::{self, HttpError};
use crate::i18n::{t, tf};
use crate::ical_edit;
use crate::model::{
    CalendarEvent, Contact, ContactSource, EventResponseStatus, NewEventDraft, DAV_NOTES_CHARS,
};
use crate::rich_html::{expand_ics_events, parse_ics_events};
use crate::secrets::CredentialStore;
use crate::store::{DavCollection, MailStore};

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

    /// Sends one request with the account's login and follows redirects itself, because the
    /// HTTP client's own way loses what DAV needs: it drops `Authorization` and turns
    /// PROPFIND/REPORT into GET. Here a redirect (301, 302, 307, 308; at most
    /// [`MAX_REDIRECTS`] in a row) keeps the method, the headers and the body, and the login
    /// goes along only while the target is the server that was asked: same scheme, host and
    /// port, which [`check_url`] has found to be HTTPS (or this machine). Another host gets
    /// the request without it, and a target over plain HTTP gets nothing at all.
    ///
    /// Returns the answer and the address that gave it (hrefs in it are relative to that).
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> std::result::Result<(http::Response, String), DavFailure> {
        let mut target = url.to_string();
        let mut with_login = true;
        for _ in 0..=MAX_REDIRECTS {
            check_url(&target).map_err(DavFailure::Other)?;
            let mut all = headers.to_vec();
            if with_login {
                all.push(("Authorization", self.auth.as_str()));
            }
            let resp = match http::send_no_redirect(method, &target, &all, body) {
                Ok(resp) => resp,
                // The other host wants a login we will not give it: say where it went.
                Err(HttpError::Status(401, _)) if !with_login => {
                    return Err(DavFailure::Other(CoreError::Backend(tf(
                        "mail.core.dav.redirect_other_host",
                        &[("from", url), ("to", &target)],
                    ))));
                }
                Err(HttpError::Status(code, _)) => return Err(DavFailure::Status(code)),
                Err(err) => {
                    return Err(DavFailure::Other(CoreError::Backend(tf(
                        "mail.core.dav.network_error",
                        &[("err", &err.to_string())],
                    ))))
                }
            };
            let status = resp.status().as_u16();
            let location = match status {
                301 | 302 | 307 | 308 => http::header(&resp, "Location"),
                // 303 ("fetch the result elsewhere with GET") answers none of our requests.
                _ => None,
            };
            let Some(location) = location else {
                return if (300..400).contains(&status) {
                    Err(DavFailure::Status(status))
                } else {
                    Ok((resp, target))
                };
            };
            let next = resolve(&target, location).map_err(DavFailure::Other)?;
            debug!(%method, from = %target, to = %next, status, "DAV redirect");
            with_login = same_origin(url, &next);
            target = next;
        }
        Err(DavFailure::Other(CoreError::Backend(tf(
            "mail.core.dav.too_many_redirects",
            &[("url", url)],
        ))))
    }

    /// A PROPFIND or REPORT: the answer's body and the address that gave it.
    fn request_at(
        &self,
        method: &str,
        url: &str,
        depth: Option<&str>,
        body: &str,
    ) -> Result<(String, String)> {
        let mut headers = vec![("Content-Type", "application/xml; charset=utf-8")];
        if let Some(d) = depth {
            headers.push(("Depth", d));
        }
        match self.send(method, url, &headers, Some(body.as_bytes())) {
            Ok((resp, at)) => {
                let text = http::text(resp).map_err(|e| {
                    CoreError::Backend(tf(
                        "mail.core.dav.unreadable_response",
                        &[("err", &e.to_string())],
                    ))
                })?;
                Ok((text, at))
            }
            Err(DavFailure::Status(401)) => {
                Err(CoreError::Backend(t("mail.core.dav.login_rejected")))
            }
            Err(DavFailure::Status(code)) => Err(CoreError::Backend(format!(
                "DAV {method} {url}: HTTP {code}"
            ))),
            Err(DavFailure::Other(err)) => Err(err),
        }
    }

    fn request(&self, method: &str, url: &str, depth: Option<&str>, body: &str) -> Result<String> {
        self.request_at(method, url, depth, body)
            .map(|(text, _)| text)
    }

    /// Calendars / address books at or below `url` (see module docs), each with the change
    /// tag the server gives for it.
    fn find_collections(&self, url: &str, kind: Collection) -> Result<Vec<Found>> {
        let home_prop = match kind {
            Collection::Calendar => "<c:calendar-home-set/>",
            Collection::AddressBook => "<card:addressbook-home-set/>",
        };
        let home_name = match kind {
            Collection::Calendar => "calendar-home-set",
            Collection::AddressBook => "addressbook-home-set",
        };
        // The address itself first: when it is a collection, its members need not be listed
        // to find that out, and the same answer names the principal for the steps below.
        let (xml, at) = self.request_at(
            "PROPFIND",
            url,
            Some("0"),
            &propfind(&format!(
                "{COLLECTION_PROPS}<d:current-user-principal/>{home_prop}"
            )),
        )?;
        let own = collections_in(&xml, &at, kind)?;
        if !own.is_empty() {
            return Ok(own);
        }
        // A collection home: its children.
        let found = self.list_collections(&at, kind)?;
        if !found.is_empty() {
            return Ok(found);
        }
        // DAV root or principal URL: principal → home set → its collections.
        let mut home = first_href_in(&xml, home_name)
            .map(|h| resolve(&at, &h))
            .transpose()?;
        if home.is_none() {
            if let Some(principal) = first_href_in(&xml, "current-user-principal") {
                let principal = resolve(&at, &principal)?;
                let (xml, at) =
                    self.request_at("PROPFIND", &principal, Some("0"), &propfind(home_prop))?;
                home = first_href_in(&xml, home_name)
                    .map(|h| resolve(&at, &h))
                    .transpose()?;
            }
        }
        match home {
            Some(h) => self.list_collections(&h, kind),
            None => Ok(Vec::new()),
        }
    }

    fn list_collections(&self, url: &str, kind: Collection) -> Result<Vec<Found>> {
        // Hrefs are relative to the address that answered, which a redirect may have changed
        // (`/.well-known/caldav` → the DAV root).
        let (xml, at) = self.request_at("PROPFIND", url, Some("1"), &propfind(COLLECTION_PROPS))?;
        collections_in(&xml, &at, kind)
    }

    /// `(href, ETag)` of the calendar objects with an event in `[from, to)`, or of all
    /// address objects of a book: what is there now, without its content.
    fn list_etags(
        &self,
        collection: &str,
        kind: Collection,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Vec<Remote>> {
        let xml = match (kind, window) {
            (Collection::Calendar, Some((from, to))) => {
                let body = format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/></d:prop>{}</c:calendar-query>"#,
                    event_filter(from, to)
                );
                self.request("REPORT", collection, Some("1"), &body)?
            }
            _ => {
                let body = propfind("<d:getetag/><d:resourcetype/>");
                self.request("PROPFIND", collection, Some("1"), &body)?
            }
        };
        let own = href_key(collection);
        let mut listing: Vec<Remote> = multistatus_items(&xml, "")
            .into_iter()
            // The book itself and anything that is a collection are not objects.
            .filter(|r| href_key(&r.href) != own && !r.is_collection)
            .collect();
        // Where the server gives ETags, a member without one is not an object either.
        if listing.iter().any(|r| !r.etag.is_empty()) {
            listing.retain(|r| !r.etag.is_empty());
        }
        Ok(listing)
    }

    /// Everything in a collection with its content, in one request: all calendar objects
    /// with an event in `[from, to)` (series expanded by the server), or all address objects.
    fn fetch_all(
        &self,
        collection: &str,
        kind: Collection,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<Vec<Remote>> {
        let (body, data_name) = match (kind, window) {
            (Collection::Calendar, Some((from, to))) => (
                format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/>{}</d:prop>{}</c:calendar-query>"#,
                    calendar_data_prop(from, to),
                    event_filter(from, to)
                ),
                "calendar-data",
            ),
            _ => (
                r#"<?xml version="1.0" encoding="utf-8"?><card:addressbook-query xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><card:address-data/></d:prop></card:addressbook-query>"#.to_string(),
                "address-data",
            ),
        };
        let xml = self.request("REPORT", collection, Some("1"), &body)?;
        Ok(multistatus_items(&xml, data_name)
            .into_iter()
            .filter(|r| r.data.is_some())
            .collect())
    }

    /// The content of the objects `hrefs` of a collection (`calendar-multiget` /
    /// `addressbook-multiget`), [`MULTIGET_BATCH`] per request. An href the server does not
    /// return is simply missing in the result.
    fn multiget(
        &self,
        collection: &str,
        kind: Collection,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
        hrefs: &[&str],
    ) -> Result<Vec<Remote>> {
        let mut out = Vec::new();
        for batch in hrefs.chunks(MULTIGET_BATCH) {
            let list: String = batch
                .iter()
                .map(|h| format!("<d:href>{}</d:href>", xml_escape(h)))
                .collect();
            let (body, data_name) = match (kind, window) {
                (Collection::Calendar, Some((from, to))) => (
                    format!(
                        r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/>{}</d:prop>{list}</c:calendar-multiget>"#,
                        calendar_data_prop(from, to)
                    ),
                    "calendar-data",
                ),
                _ => (
                    format!(
                        r#"<?xml version="1.0" encoding="utf-8"?><card:addressbook-multiget xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><card:address-data/></d:prop>{list}</card:addressbook-multiget>"#
                    ),
                    "address-data",
                ),
            };
            let xml = self.request("REPORT", collection, Some("1"), &body)?;
            out.extend(
                multistatus_items(&xml, data_name)
                    .into_iter()
                    .filter(|r| r.data.is_some()),
            );
        }
        Ok(out)
    }

    /// Caches the events of one calendar object; returns their ids and whether it is a
    /// single event (not a series).
    fn store_calendar_object(
        &self,
        store: &MailStore,
        href: &str,
        ics: &str,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<(HashSet<String>, bool)> {
        // The server is asked to expand series, but not every one does.
        let events = match window {
            Some((from, to)) => expand_ics_events(ics, from, to),
            None => parse_ics_events(ics),
        };
        let single = events.len() == 1 && events[0].recurrence_id.is_none();
        let mut ids = HashSet::new();
        for ev in events {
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
                body_preview: ev.description.chars().take(DAV_NOTES_CHARS).collect(),
                meeting_url: ev.url,
                reminder_minutes: None,
            };
            ids.insert(event.id.clone());
            store.upsert_event(&event)?;
        }
        Ok((ids, single))
    }

    /// Caches the contacts of one address object; returns their ids.
    fn store_address_object(
        &self,
        store: &MailStore,
        href: &str,
        vcf: &str,
    ) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();
        for card in parse_vcards(vcf) {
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
            ids.insert(ct.id.clone());
            store.upsert_contact(&ct)?;
        }
        Ok(ids)
    }

    /// Removes what is cached of the object `href` and not in `keep`. Of a calendar object
    /// only what ends after `after` (the start of the sync window), if that is given: past
    /// occurrences that the server no longer lists are history, not deletions.
    fn drop_rows(
        &self,
        store: &MailStore,
        kind: Collection,
        href: &str,
        keep: &HashSet<String>,
        after: Option<DateTime<Utc>>,
    ) -> Result<usize> {
        match kind {
            Collection::Calendar => {
                store.delete_events_of_resource(&self.account_id, href, keep, after)
            }
            Collection::AddressBook => {
                store.delete_contacts_of_resource(&self.account_id, href, keep)
            }
        }
    }

    /// Brings the cache up to date with one collection and returns whether anything was
    /// asked of it beyond its change tag.
    ///
    /// - Change tag (`getctag`, else `sync-token`) as at the last sync: nothing to do.
    /// - Otherwise the objects are listed with their ETags, only new and changed ones are
    ///   downloaded (multiget), and those that are gone are removed from the cache.
    /// - The first time, when most of it changed, when the multiget fails, and for a
    ///   calendar once its time window has moved on by [`WINDOW_REFRESH_DAYS`] (occurrences
    ///   of series enter it without any object changing), everything is downloaded in one
    ///   request, as every sync did before.
    ///
    /// `seen` collects the ids of everything downloaded.
    fn sync_collection(
        &self,
        store: &MailStore,
        kind: Collection,
        found: &Found,
        stored: Option<&DavCollection>,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
        seen: &mut HashSet<String>,
    ) -> Result<bool> {
        let kind_s = kind.as_db_str();
        let window_from = window.map(|(from, _)| from);
        let window_fresh = match (window_from, stored.and_then(|s| s.window_from)) {
            (None, _) => true,
            (Some(now), Some(then)) => (now - then).num_days().abs() < WINDOW_REFRESH_DAYS,
            (Some(_), None) => false,
        };
        if let Some(stored) = stored {
            if !found.ctag.is_empty() && found.ctag == stored.ctag && window_fresh {
                return Ok(false);
            }
        }
        let known = match stored {
            Some(_) => store.dav_items(&self.account_id, kind_s, &found.url)?,
            None => HashMap::new(),
        };

        let everything = |dav: &Self| -> Result<(Vec<Remote>, Vec<Remote>, bool)> {
            let all = dav.fetch_all(&found.url, kind, window)?;
            let listing = all.iter().map(Remote::clone_without_data).collect();
            Ok((listing, all, true))
        };
        let (listing, fetched, full) = if stored.is_none() || !window_fresh {
            everything(self)?
        } else {
            let listing = self.list_etags(&found.url, kind, window)?;
            let changed: Vec<&str> = listing
                .iter()
                .filter(|r| r.etag.is_empty() || known.get(&r.href) != Some(&r.etag))
                .map(|r| r.href.as_str())
                .collect();
            if changed.len() > MULTIGET_BATCH && changed.len() * 2 > listing.len() {
                everything(self)?
            } else if changed.is_empty() {
                (listing, Vec::new(), false)
            } else {
                match self.multiget(&found.url, kind, window, &changed) {
                    Ok(fetched) => (listing, fetched, false),
                    Err(err) => {
                        debug!(collection = %found.url, error = %err, "DAV multiget failed, downloading the collection");
                        everything(self)?
                    }
                }
            }
        };

        // The href an object is listed under is the one its rows are stored with; an answer
        // may spell it differently (escaping, absolute address).
        let listed: HashMap<String, &Remote> =
            listing.iter().map(|r| (href_key(&r.href), r)).collect();
        let mut items: HashMap<String, String> = listing
            .iter()
            .map(|r| {
                // Unchanged objects keep their ETag; a changed one that is not downloaded
                // below keeps none, so the next sync asks for it again.
                let unchanged = !full && !r.etag.is_empty() && known.get(&r.href) == Some(&r.etag);
                let etag = if unchanged {
                    r.etag.clone()
                } else {
                    String::new()
                };
                (r.href.clone(), etag)
            })
            .collect();
        let mut stored_as: HashMap<String, String> = HashMap::new();
        for remote in &fetched {
            let Some(data) = remote.data.as_deref() else {
                continue;
            };
            let href = listed
                .get(&href_key(&remote.href))
                .map_or(remote.href.as_str(), |r| r.href.as_str());
            let (ids, single) = match kind {
                Collection::Calendar => self.store_calendar_object(store, href, data, window)?,
                Collection::AddressBook => (self.store_address_object(store, href, data)?, true),
            };
            // A moved single event leaves no trace at its old time; of a series only what
            // lies in the window is known anew.
            let after = if single { None } else { window_from };
            self.drop_rows(store, kind, href, &ids, after)?;
            seen.extend(ids);
            stored_as.insert(href_key(href), href.to_string());
            let etag = if remote.etag.is_empty() {
                listed
                    .get(&href_key(&remote.href))
                    .map(|r| r.etag.clone())
                    .unwrap_or_default()
            } else {
                remote.etag.clone()
            };
            items.insert(href.to_string(), etag);
        }
        // What was made here is cached under the address we gave it. A server that spells it
        // differently (`%40` for `@`) would have it twice.
        if !stored_as.is_empty() {
            for href in store.dav_hrefs(&self.account_id, kind_s)? {
                if stored_as.get(&href_key(&href)).is_some_and(|h| *h != href) {
                    self.drop_rows(store, kind, &href, &HashSet::new(), None)?;
                }
            }
        }
        // Gone from the server (or, for a calendar, from the window).
        for href in known.keys().filter(|h| !items.contains_key(*h)) {
            self.drop_rows(store, kind, href, &HashSet::new(), window_from)?;
        }
        // An object without a stored ETag is asked for again; the change tag alone would
        // not bring us back to it.
        let settled = items.values().all(|etag| !etag.is_empty());
        store.save_dav_collection(
            &self.account_id,
            kind_s,
            &DavCollection {
                url: found.url.clone(),
                ctag: if settled {
                    found.ctag.clone()
                } else {
                    String::new()
                },
                window_from: if full {
                    window_from
                } else {
                    stored.and_then(|s| s.window_from)
                },
            },
            &items,
        )?;
        Ok(true)
    }

    /// Syncs every collection of `kind` at `url`; returns whether all of them could be
    /// synced and how many were actually looked into.
    fn sync_collections(
        &self,
        store: &MailStore,
        url: &str,
        kind: Collection,
        window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<(bool, usize, HashSet<String>)> {
        let found = self.find_collections(url, kind)?;
        if found.is_empty() {
            let key = match kind {
                Collection::Calendar => "mail.core.dav.no_calendar",
                Collection::AddressBook => "mail.core.dav.no_address_book",
            };
            return Err(CoreError::Backend(tf(key, &[("url", url)])));
        }
        let kind_s = kind.as_db_str();
        let stored = store.dav_collections(&self.account_id, kind_s)?;
        let mut seen = HashSet::new();
        let mut complete = true;
        let mut looked_into = 0;
        for col in &found {
            let before = stored.iter().find(|s| s.url == col.url);
            match self.sync_collection(store, kind, col, before, window, &mut seen) {
                Ok(true) => looked_into += 1,
                Ok(false) => {}
                Err(err) => {
                    debug!(collection = %col.url, error = %err, "DAV collection skipped");
                    complete = false;
                }
            }
        }
        // A calendar or address book that is no longer there (deleted, unsubscribed, or the
        // account points elsewhere now): what was cached of it goes.
        for gone in stored
            .iter()
            .filter(|s| !found.iter().any(|f| f.url == s.url))
        {
            for href in store.dav_items(&self.account_id, kind_s, &gone.url)?.keys() {
                self.drop_rows(store, kind, href, &HashSet::new(), None)?;
            }
            store.delete_dav_collection(&self.account_id, kind_s, &gone.url)?;
        }
        Ok((complete && stored.is_empty(), looked_into, seen))
    }

    /// Syncs the events of all calendars at `url` for `[now - 60d, now + 365d]`; returns how
    /// many events of that window are cached afterwards.
    pub fn sync_calendar(&self, store: &MailStore, url: &str) -> Result<usize> {
        let from = (Utc::now() - Duration::days(60))
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc();
        let to = from + Duration::days(60 + 366);
        let (first_complete_sync, looked_into, seen) =
            self.sync_collections(store, url, Collection::Calendar, Some((from, to)))?;
        if first_complete_sync {
            // A cache from before the sync state was stored: what it still holds of objects
            // that are gone is not known to be anyone's. This once, compare with everything.
            store.prune_remote_events(&self.account_id, from, to, &seen)?;
        }
        let events = store.count_remote_events(&self.account_id, from, to)?;
        info!(account = %self.account_id, events, calendars_changed = looked_into, "synced CalDAV calendar");
        Ok(events)
    }

    /// Syncs the contacts of all address books at `url`; returns how many are cached
    /// afterwards.
    pub fn sync_contacts(&self, store: &MailStore, url: &str) -> Result<usize> {
        let (first_complete_sync, looked_into, seen) =
            self.sync_collections(store, url, Collection::AddressBook, None)?;
        if first_complete_sync {
            store.prune_contacts(&self.account_id, ContactSource::CardDav, &seen)?;
        }
        let contacts = store.count_contacts(&self.account_id, ContactSource::CardDav)?;
        info!(account = %self.account_id, contacts, books_changed = looked_into, "synced CardDAV contacts");
        Ok(contacts)
    }

    /// The resource at `url` and its ETag (`None` once it is gone).
    fn get_object(&self, url: &str) -> Result<Option<(String, Option<String>)>> {
        match self.send("GET", url, &[], None) {
            Ok((r, _)) => {
                let etag = http::header(&r, "ETag").map(str::to_string);
                let body = http::text(r).map_err(|e| {
                    CoreError::Backend(tf(
                        "mail.core.dav.unreadable_response",
                        &[("err", &e.to_string())],
                    ))
                })?;
                Ok(Some((body, etag)))
            }
            Err(DavFailure::Status(404 | 410)) => Ok(None),
            Err(err) => Err(dav_error("GET", err)),
        }
    }

    /// `PUT`s an object: `etag: None` only creates (never overwrites), `Some(tag)` only
    /// replaces that version, so a change someone made meanwhile is not overwritten.
    fn put_object(
        &self,
        url: &str,
        content_type: &str,
        body: &str,
        etag: Option<&str>,
    ) -> Result<()> {
        let condition = match etag {
            Some(tag) => ("If-Match", tag),
            None => ("If-None-Match", "*"),
        };
        let headers = [("Content-Type", content_type), condition];
        self.send("PUT", url, &headers, Some(body.as_bytes()))
            .map(|_| ())
            .map_err(|e| dav_error("PUT", e))
    }

    fn delete_object(&self, url: &str, etag: Option<&str>) -> Result<()> {
        let mut headers = Vec::new();
        if let Some(tag) = etag {
            headers.push(("If-Match", tag));
        }
        match self.send("DELETE", url, &headers, None) {
            Ok(_) | Err(DavFailure::Status(404 | 410)) => Ok(()),
            Err(err) => Err(dav_error("DELETE", err)),
        }
    }

    /// Creates an event in the first calendar at `url` that takes events and may be written
    /// to; returns it for the local cache.
    pub fn create_event(
        &self,
        url: &str,
        draft: &NewEventDraft,
        organizer: (&str, &str),
    ) -> Result<CalendarEvent> {
        let calendar = for_new_objects(self.find_collections(url, Collection::Calendar)?)
            .ok_or_else(|| CoreError::Backend(tf("mail.core.dav.no_calendar", &[("url", url)])))?
            .url;
        // No '@' in the address: servers spell it differently (`%40`).
        let name = uuid::Uuid::new_v4();
        let ics = event_ics(&format!("{name}@vexel-mail"), draft, organizer);
        let target = resolve(
            &format!("{}/", calendar.trim_end_matches('/')),
            &format!("{name}.ics"),
        )?;
        self.put_object(&target, "text/calendar; charset=utf-8", &ics, None)?;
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
            is_all_day: draft.all_day,
            response_status: EventResponseStatus::Organizer,
            body_preview: draft.body.clone(),
            meeting_url: None,
            reminder_minutes: None,
        })
    }

    /// Writes an edit of `original` back: the stored object is fetched, only the changed
    /// properties are replaced (alarms, attendees, categories … stay), and it is written with
    /// `If-Match`. An occurrence of a series gets its own override instead of moving the series.
    pub fn update_event(
        &self,
        base_url: &str,
        original: &CalendarEvent,
        draft: &NewEventDraft,
        organizer: (&str, &str),
    ) -> Result<CalendarEvent> {
        let (href, key) = original
            .remote_id
            .split_once('#')
            .unwrap_or((&original.remote_id, ""));
        let target = resolve(base_url, href)?;
        let (ics, etag) = self
            .get_object(&target)?
            .ok_or_else(|| CoreError::Backend(t("mail.core.dav.gone_on_server")))?;
        let patched = patch_event_ics(&ics, original, draft, organizer)?;
        self.put_object(
            &target,
            "text/calendar; charset=utf-8",
            &patched.ics,
            Some(etag.as_deref().unwrap_or("*")),
        )?;
        // Same key as the next sync gives it: occurrences keep theirs, single events are keyed
        // by their start.
        let key = if patched.occurrence {
            key.to_string()
        } else {
            draft.start_at.to_rfc3339()
        };
        let key = format!("{href}#{key}");
        Ok(CalendarEvent {
            id: format!("dav-{}-{:016x}", self.account_id, fnv(&key)),
            remote_id: key,
            title: draft.title.trim().to_string(),
            start_at: draft.start_at,
            end_at: draft.end_at,
            location: draft.location.trim().to_string(),
            is_all_day: draft.all_day,
            body_preview: if draft.body_appends {
                original.body_preview.clone()
            } else {
                draft.body.clone()
            },
            ..original.clone()
        })
    }

    /// Deletes an event: a single event's resource, or for an occurrence of a series just that
    /// occurrence (`EXDATE`).
    pub fn delete_event(&self, base_url: &str, original: &CalendarEvent) -> Result<()> {
        let href = original
            .remote_id
            .split_once('#')
            .map_or(original.remote_id.as_str(), |(h, _)| h);
        if href.is_empty() || !href.contains('/') {
            return Ok(());
        }
        let target = resolve(base_url, href)?;
        let Some((ics, etag)) = self.get_object(&target)? else {
            return Ok(());
        };
        match exclude_occurrence(&ics, original) {
            Some(rest) => self.put_object(
                &target,
                "text/calendar; charset=utf-8",
                &rest,
                Some(etag.as_deref().unwrap_or("*")),
            ),
            None => self.delete_object(&target, etag.as_deref()),
        }
    }

    /// Creates a contact (`PUT <uid>.vcf`), or writes an edit of `original` back: only the
    /// changed properties of the stored vCard are replaced (other addresses, numbers, photo,
    /// birthday … stay), with `If-Match`.
    pub fn upsert_contact(
        &self,
        url: &str,
        ct: &Contact,
        original: Option<&Contact>,
    ) -> Result<Contact> {
        let existing = (ct.source == ContactSource::CardDav && ct.remote_id.contains('/'))
            .then(|| ct.remote_id.split_once('#').unwrap_or((&ct.remote_id, "")));
        let (href, uid) = match existing {
            Some((href, uid)) => {
                let target = resolve(url, href)?;
                let (vcf, etag) = self
                    .get_object(&target)?
                    .ok_or_else(|| CoreError::Backend(t("mail.core.dav.gone_on_server")))?;
                let patched = patch_vcard(&vcf, uid, original.unwrap_or(ct), ct);
                self.put_object(
                    &target,
                    "text/vcard; charset=utf-8",
                    &patched,
                    Some(etag.as_deref().unwrap_or("*")),
                )?;
                (href.to_string(), uid.to_string())
            }
            None => {
                let book = for_new_objects(self.find_collections(url, Collection::AddressBook)?)
                    .ok_or_else(|| {
                        CoreError::Backend(tf("mail.core.dav.no_address_book", &[("url", url)]))
                    })?
                    .url;
                let name = uuid::Uuid::new_v4();
                let uid = format!("{name}@vexel-mail");
                let target = resolve(
                    &format!("{}/", book.trim_end_matches('/')),
                    &format!("{name}.vcf"),
                )?;
                self.put_object(
                    &target,
                    "text/vcard; charset=utf-8",
                    &contact_to_vcard(ct, &uid),
                    None,
                )?;
                let href = url::Url::parse(&target)
                    .map(|u| u.path().to_string())
                    .unwrap_or(target);
                (href, uid)
            }
        };
        // Same key and id as the next sync gives it.
        let key = format!("{href}#{uid}");
        Ok(Contact {
            id: format!("carddav-{}-{:016x}", self.account_id, fnv(&key)),
            account_id: self.account_id.clone(),
            remote_id: key,
            source: ContactSource::CardDav,
            ..ct.clone()
        })
    }

    /// Deletes a CardDAV contact resource (HTTP DELETE).
    pub fn delete_contact(&self, base_url: &str, remote_id: &str) -> Result<()> {
        let href = remote_id.split_once('#').map_or(remote_id, |(h, _)| h);
        if href.is_empty() || !href.contains('/') {
            return Ok(());
        }
        self.delete_object(&resolve(base_url, href)?, None)
    }
}

/// Every request carries the account's password (Basic auth): only over TLS, or in plain
/// HTTP to this machine. The address is parsed, because a prefix test lets
/// `http://localhost.example.org` and `http://localhost@example.org` through; and it is
/// checked for every request, since object addresses come from the server's answers.
fn check_url(url: &str) -> Result<()> {
    let allowed = url::Url::parse(url).is_ok_and(|u| match (u.scheme(), u.host()) {
        ("https", Some(_)) => true,
        ("http", Some(url::Host::Domain(d))) => d.eq_ignore_ascii_case("localhost"),
        ("http", Some(url::Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(url::Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    });
    if allowed {
        Ok(())
    } else {
        Err(CoreError::Backend(tf(
            "mail.core.dav.needs_https",
            &[("url", url)],
        )))
    }
}

/// Redirects followed for one request before giving up (a loop, or a misconfigured server).
const MAX_REDIRECTS: usize = 5;

/// Why a DAV request got no usable answer: an HTTP error status, or anything else.
#[derive(Debug)]
enum DavFailure {
    Status(u16),
    Other(CoreError),
}

/// Whether `other` is the same server as `url`: scheme, host and port all equal.
fn same_origin(url: &str, other: &str) -> bool {
    match (url::Url::parse(url), url::Url::parse(other)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme()
                && a.host() == b.host()
                && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

fn dav_error(method: &str, err: DavFailure) -> CoreError {
    match err {
        DavFailure::Status(401) => CoreError::Backend(t("mail.core.dav.login_rejected")),
        DavFailure::Status(412) => CoreError::Backend(t("mail.core.dav.changed_on_server")),
        DavFailure::Status(code) => CoreError::Backend(format!("DAV {method}: HTTP {code}")),
        DavFailure::Other(err) => err,
    }
}

/// Where in a stored calendar object the edited event lives.
struct Located {
    /// The VEVENT without RECURRENCE-ID.
    master: Option<ical_edit::Range>,
    /// Instant of the edited occurrence when `original` is one occurrence of a series.
    occurrence: Option<DateTime<Utc>>,
    /// The override VEVENT of that occurrence, if there is one.
    override_: Option<ical_edit::Range>,
}

fn locate_event(lines: &[String], original: &CalendarEvent) -> Located {
    use ical_edit::{components, find_prop};
    let text = lines.join("\r\n");
    let key = original.remote_id.split_once('#').map_or("", |(_, k)| k);
    let events = components(lines, "VEVENT");
    let master = events
        .iter()
        .copied()
        .find(|&r| find_prop(lines, r, "RECURRENCE-ID").is_none());
    let is_series = master.is_some_and(|m| {
        find_prop(lines, m, "RRULE").is_some() || find_prop(lines, m, "RDATE").is_some()
    });
    // Our sync keys occurrences by their RECURRENCE-ID, single events by their start; a server
    // that expands without RECURRENCE-ID leaves the start as the occurrence's instant.
    let occurrence = if DateTime::parse_from_rfc3339(key).is_ok() || key.is_empty() {
        is_series.then_some(original.start_at)
    } else {
        let params = if key.len() == 8 { "VALUE=DATE" } else { "" };
        crate::rich_html::ics_instant(&text, params, key)
    };
    let override_ = occurrence.and_then(|at| {
        events.iter().copied().find(|&r| {
            find_prop(lines, r, "RECURRENCE-ID")
                .and_then(|p| crate::rich_html::ics_instant(&text, p.params, p.value))
                == Some(at)
        })
    });
    Located {
        master,
        occurrence,
        override_,
    }
}

fn is_date_value(params: &str) -> bool {
    let p = params.to_ascii_uppercase();
    p.contains("VALUE=DATE") && !p.contains("VALUE=DATE-TIME")
}

struct PatchedEvent {
    ics: String,
    /// The edit went into (or created) an occurrence override.
    occurrence: bool,
}

/// Applies an edit of `original` to the stored iCalendar object `ics` (see
/// [`DavClient::update_event`]).
fn patch_event_ics(
    ics: &str,
    original: &CalendarEvent,
    draft: &NewEventDraft,
    organizer: (&str, &str),
) -> Result<PatchedEvent> {
    use ical_edit::{escape_text, find_prop, own_props, set_prop, split_prop, utc_stamp};
    let mut lines = ical_edit::unfold_lines(ics);
    let loc = locate_event(&lines, original);
    let mut new_override = false;
    let mut range = match (loc.occurrence, loc.override_, loc.master) {
        (_, Some(r), _) => r,
        (None, None, Some(m)) => m,
        (Some(at), None, Some(m)) => {
            // Copy the master as this occurrence's override.
            let mut copy = lines[m.0..=m.1].to_vec();
            let mut r = (0, copy.len() - 1);
            for name in ["RRULE", "RDATE", "EXDATE", "EXRULE"] {
                r = set_prop(&mut copy, r, name, None);
            }
            let all_day = find_prop(&copy, r, "DTSTART").is_some_and(|p| is_date_value(p.params));
            let rid = if all_day {
                format!("RECURRENCE-ID;VALUE=DATE:{}", at.format("%Y%m%d"))
            } else {
                format!("RECURRENCE-ID:{}", utc_stamp(at))
            };
            r = set_prop(&mut copy, r, "RECURRENCE-ID", Some(rid));
            let at_idx = m.1 + 1;
            let len = r.1 + 1;
            lines.splice(at_idx..at_idx, copy);
            new_override = true;
            (at_idx, at_idx + len - 1)
        }
        _ => return Err(CoreError::Backend(t("mail.core.dav.event_not_found"))),
    };

    let mut changed = false;
    let mut set = |lines: &mut Vec<String>, range: &mut ical_edit::Range, name: &str, line| {
        *range = set_prop(lines, *range, name, line);
        changed = true;
    };
    let title = draft.title.trim();
    if title != original.title.trim() {
        set(
            &mut lines,
            &mut range,
            "SUMMARY",
            Some(format!("SUMMARY:{}", escape_text(title))),
        );
    }
    let location = draft.location.trim();
    if location != original.location.trim() {
        let line = (!location.is_empty()).then(|| format!("LOCATION:{}", escape_text(location)));
        set(&mut lines, &mut range, "LOCATION", line);
    }
    let body = draft.body.trim();
    if draft.body_appends {
        if !body.is_empty() {
            let line = own_props(&lines, range)
                .into_iter()
                .map(|i| lines[i].as_str())
                .find(|l| split_prop(l).is_some_and(|p| p.name == "DESCRIPTION"))
                .map_or_else(
                    || format!("DESCRIPTION:{}", escape_text(body)),
                    |old| format!("{old}\\n\\n{}", escape_text(body)),
                );
            set(&mut lines, &mut range, "DESCRIPTION", Some(line));
        }
    } else if body != original.body_preview.trim() {
        let line = (!body.is_empty()).then(|| format!("DESCRIPTION:{}", escape_text(body)));
        set(&mut lines, &mut range, "DESCRIPTION", line);
    }
    let times_changed = draft.start_at != original.start_at
        || draft.end_at != original.end_at
        || draft.all_day != original.is_all_day;
    if times_changed || new_override {
        let (start, end) = if draft.all_day {
            (
                format!("DTSTART;VALUE=DATE:{}", draft.start_at.format("%Y%m%d")),
                format!("DTEND;VALUE=DATE:{}", draft.end_at.format("%Y%m%d")),
            )
        } else {
            (
                format!("DTSTART:{}", utc_stamp(draft.start_at)),
                format!("DTEND:{}", utc_stamp(draft.end_at)),
            )
        };
        set(&mut lines, &mut range, "DTSTART", Some(start));
        set(&mut lines, &mut range, "DTEND", Some(end));
        set(&mut lines, &mut range, "DURATION", None);
    }
    // Attendees typed in while editing are added; the existing ones stay.
    let present: Vec<String> = ical_edit::own_props(&lines, range)
        .into_iter()
        .filter_map(|i| ical_edit::split_prop(&lines[i]))
        .filter(|p| p.name == "ATTENDEE")
        .map(|p| mailto(p.value))
        .collect();
    let added: Vec<&String> = draft
        .attendees
        .iter()
        .filter(|a| !present.contains(&a.trim().to_lowercase()))
        .collect();
    if !added.is_empty() && find_prop(&lines, range, "ORGANIZER").is_none() {
        let line = format!(
            "ORGANIZER;CN={}:mailto:{}",
            param_value(organizer.0),
            organizer.1
        );
        set(&mut lines, &mut range, "ORGANIZER", Some(line));
    }
    for a in added {
        lines.insert(
            range.1,
            format!(
                "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{}",
                a.trim()
            ),
        );
        range.1 += 1;
        changed = true;
    }
    if changed {
        let seq = find_prop(&lines, range, "SEQUENCE")
            .and_then(|p| p.value.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let now = utc_stamp(Utc::now());
        range = set_prop(
            &mut lines,
            range,
            "SEQUENCE",
            Some(format!("SEQUENCE:{}", seq + 1)),
        );
        range = set_prop(&mut lines, range, "DTSTAMP", Some(format!("DTSTAMP:{now}")));
        set_prop(
            &mut lines,
            range,
            "LAST-MODIFIED",
            Some(format!("LAST-MODIFIED:{now}")),
        );
    }
    Ok(PatchedEvent {
        ics: ical_edit::join_lines(&lines),
        occurrence: loc.occurrence.is_some(),
    })
}

/// The object without the occurrence `original` (`EXDATE` on the master, its override
/// removed), or `None` when `original` is the whole object and the resource should go.
fn exclude_occurrence(ics: &str, original: &CalendarEvent) -> Option<String> {
    use ical_edit::{find_prop, utc_stamp};
    let mut lines = ical_edit::unfold_lines(ics);
    let loc = locate_event(&lines, original);
    let at = loc.occurrence?;
    let master = loc.master?;
    let all_day = find_prop(&lines, master, "DTSTART").is_some_and(|p| is_date_value(p.params));
    let exdate = if all_day {
        format!("EXDATE;VALUE=DATE:{}", at.format("%Y%m%d"))
    } else {
        format!("EXDATE:{}", utc_stamp(at))
    };
    lines.insert(master.1, exdate);
    if let Some((from, to)) = loc.override_ {
        // Overrides may stand before or after the master.
        let shift = usize::from(from > master.1);
        lines.drain(from + shift..=to + shift);
    }
    Some(ical_edit::join_lines(&lines))
}

fn mailto(v: &str) -> String {
    let v = v.trim();
    v.get(..7)
        .filter(|p| p.eq_ignore_ascii_case("mailto:"))
        .map_or(v, |_| &v[7..])
        .to_lowercase()
}

/// A parameter value, quoted when it has characters that need it.
fn param_value(v: &str) -> String {
    let v = v.replace('"', "'");
    if v.contains([':', ';', ',']) {
        format!("\"{v}\"")
    } else {
        v
    }
}

/// `N` (family; given) from a display name: the last word is the family name.
fn structured_name(full: &str) -> String {
    use ical_edit::escape_text;
    let words: Vec<&str> = full.split_whitespace().collect();
    match words.split_last() {
        Some((family, given)) if !given.is_empty() => {
            format!(
                "N:{};{};;;",
                escape_text(family),
                escape_text(&given.join(" "))
            )
        }
        Some((only, _)) => format!("N:{};;;;", escape_text(only)),
        None => "N:;;;;".to_string(),
    }
}

/// Applies the fields the user changed (`edited` against `original`) to the stored vCard.
fn patch_vcard(vcf: &str, uid: &str, original: &Contact, edited: &Contact) -> String {
    use ical_edit::{components, escape_text, find_prop, replace_value, set_prop};
    let mut lines = ical_edit::unfold_lines(vcf);
    let cards = components(&lines, "VCARD");
    let Some(mut r) = cards
        .iter()
        .copied()
        .find(|&r| find_prop(&lines, r, "UID").is_some_and(|p| p.value.trim() == uid))
        .or_else(|| cards.first().copied())
    else {
        return contact_to_vcard(edited, uid);
    };
    let changed = |a: &str, b: &str| a.trim() != b.trim();
    let text_line = |name: &str, v: &str| {
        (!v.trim().is_empty()).then(|| format!("{name}:{}", escape_text(v.trim())))
    };
    if changed(&original.display_name, &edited.display_name) {
        let name = edited.display_name.trim();
        r = set_prop(
            &mut lines,
            r,
            "FN",
            Some(format!("FN:{}", escape_text(name))),
        );
        r = set_prop(&mut lines, r, "N", Some(structured_name(name)));
    }
    if changed(&original.email, &edited.email) {
        r = replace_value(
            &mut lines,
            r,
            "EMAIL",
            "EMAIL;TYPE=INTERNET",
            &original.email,
            &edited.email,
        );
    }
    if changed(&original.phone, &edited.phone) {
        r = replace_value(
            &mut lines,
            r,
            "TEL",
            "TEL;TYPE=CELL",
            &original.phone,
            &edited.phone,
        );
    }
    if changed(&original.company, &edited.company) {
        // Keep the department part: "ORG:Company;Unit".
        let unit = find_prop(&lines, r, "ORG")
            .and_then(|p| split_unescaped(p.value, ';').get(1..).map(|u| u.join(";")))
            .filter(|u| !u.is_empty());
        let line = text_line("ORG", &edited.company).map(|l| match unit {
            Some(u) => format!("{l};{u}"),
            None => l,
        });
        r = set_prop(&mut lines, r, "ORG", line);
    }
    if changed(&original.job_title, &edited.job_title) {
        r = set_prop(
            &mut lines,
            r,
            "TITLE",
            text_line("TITLE", &edited.job_title),
        );
    }
    if changed(&original.notes, &edited.notes) {
        r = set_prop(&mut lines, r, "NOTE", text_line("NOTE", &edited.notes));
    }
    set_prop(
        &mut lines,
        r,
        "REV",
        Some(format!("REV:{}", ical_edit::utc_stamp(Utc::now()))),
    );
    ical_edit::join_lines(&lines)
}

/// Splits at `sep` where it is not escaped with a backslash (escapes kept).
fn split_unescaped(v: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut escaped = false;
    for (i, c) in v.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            c if c == sep && !escaped => {
                out.push(&v[start..i]);
                start = i + c.len_utf8();
            }
            _ => escaped = false,
        }
    }
    out.push(&v[start..]);
    out
}

/// Serializes one `Contact` to vCard 3.0.
pub fn contact_to_vcard(ct: &Contact, uid: &str) -> String {
    use ical_edit::escape_text as esc;
    let mut lines = vec![
        "BEGIN:VCARD".to_string(),
        "VERSION:3.0".to_string(),
        format!("UID:{uid}"),
    ];
    let fn_val = if ct.display_name.trim().is_empty() {
        ct.email.trim()
    } else {
        ct.display_name.trim()
    };
    lines.push(format!("FN:{}", esc(fn_val)));
    lines.push(structured_name(fn_val));
    if !ct.email.trim().is_empty() {
        lines.push(format!("EMAIL;TYPE=INTERNET:{}", ct.email.trim()));
    }
    if !ct.phone.trim().is_empty() {
        lines.push(format!("TEL;TYPE=CELL:{}", ct.phone.trim()));
    }
    if !ct.company.trim().is_empty() {
        lines.push(format!("ORG:{}", esc(ct.company.trim())));
    }
    if !ct.job_title.trim().is_empty() {
        lines.push(format!("TITLE:{}", esc(ct.job_title.trim())));
    }
    if !ct.notes.trim().is_empty() {
        lines.push(format!("NOTE:{}", esc(ct.notes.trim())));
    }
    lines.push("END:VCARD".to_string());
    ical_edit::join_lines(&lines)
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

/// iCalendar object for a new event. Single events are written in UTC; a series is anchored
/// in this machine's time zone (with its VTIMEZONE) so it keeps its wall-clock time across
/// DST switches. All-day events use dates.
fn event_ics(uid: &str, draft: &NewEventDraft, organizer: (&str, &str)) -> String {
    use ical_edit::{escape_text as esc, utc_stamp};
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//VEXEL//vexel-mail//DE".to_string(),
    ];
    let rrule = draft.recurrence.rrule_str();
    let zone = (rrule.is_some() && !draft.all_day)
        .then(ical_edit::local_tz_name)
        .flatten();
    if let Some(tzid) = &zone {
        lines.extend(ical_edit::local_vtimezone(tzid, draft.start_at.year()));
    }
    lines.push("BEGIN:VEVENT".to_string());
    lines.push(format!("UID:{uid}"));
    lines.push(format!("DTSTAMP:{}", utc_stamp(Utc::now())));
    if draft.all_day {
        lines.push(format!(
            "DTSTART;VALUE=DATE:{}",
            draft.start_at.format("%Y%m%d")
        ));
        lines.push(format!(
            "DTEND;VALUE=DATE:{}",
            draft.end_at.format("%Y%m%d")
        ));
    } else if let Some(tzid) = &zone {
        let wall = |t: DateTime<Utc>| t.with_timezone(&chrono::Local).format("%Y%m%dT%H%M%S");
        lines.push(format!("DTSTART;TZID={tzid}:{}", wall(draft.start_at)));
        lines.push(format!("DTEND;TZID={tzid}:{}", wall(draft.end_at)));
    } else {
        lines.push(format!("DTSTART:{}", utc_stamp(draft.start_at)));
        lines.push(format!("DTEND:{}", utc_stamp(draft.end_at)));
    }
    if let Some(rrule) = rrule {
        lines.push(format!("RRULE:{rrule}"));
    }
    lines.push(format!("SUMMARY:{}", esc(draft.title.trim())));
    if !draft.location.trim().is_empty() {
        lines.push(format!("LOCATION:{}", esc(draft.location.trim())));
    }
    if !draft.body.trim().is_empty() {
        lines.push(format!("DESCRIPTION:{}", esc(draft.body.trim())));
    }
    if !draft.attendees.is_empty() {
        lines.push(format!(
            "ORGANIZER;CN={}:mailto:{}",
            param_value(organizer.0),
            organizer.1
        ));
        for a in &draft.attendees {
            lines.push(format!(
                "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{a}"
            ));
        }
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    ical_edit::join_lines(&lines)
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

/// A calendar or address book the server has, and its change tag.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    url: String,
    /// `getctag`, else `sync-token`; empty if the server gives neither (then every sync
    /// lists the collection's ETags).
    ctag: String,
    /// Whether new events or contacts can go there, as far as the server says: not a mere
    /// task list, not shared for reading only.
    takes_new: bool,
}

/// Where new objects go. If the server says no to every collection, the first one all the
/// same: then its answer to the attempt tells the user why.
fn for_new_objects(found: Vec<Found>) -> Option<Found> {
    let best = found.iter().position(|f| f.takes_new).unwrap_or(0);
    found.into_iter().nth(best)
}

/// An object as a multistatus answer describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Remote {
    href: String,
    /// Empty if the answer has none.
    etag: String,
    /// The object's content, if it was asked for and is there.
    data: Option<String>,
    is_collection: bool,
}

impl Remote {
    fn clone_without_data(&self) -> Remote {
        Remote {
            href: self.href.clone(),
            etag: self.etag.clone(),
            data: None,
            is_collection: self.is_collection,
        }
    }
}

/// Objects asked for in one multiget.
const MULTIGET_BATCH: usize = 50;
/// A calendar is downloaded in full again once its time window has moved this far.
const WINDOW_REFRESH_DAYS: i64 = 7;

/// What tells a collection's kind, whether it changed and whether it takes new objects.
const COLLECTION_PROPS: &str = "<d:resourcetype/><cs:getctag/><d:sync-token/><d:current-user-privilege-set/><c:supported-calendar-component-set/>";

fn propfind(props: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/"><d:prop>{props}</d:prop></d:propfind>"#
    )
}

fn event_filter(from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    format!(
        r#"<c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="{}" end="{}"/></c:comp-filter></c:comp-filter></c:filter>"#,
        from.format("%Y%m%dT%H%M%SZ"),
        to.format("%Y%m%dT%H%M%SZ")
    )
}

fn calendar_data_prop(from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    format!(
        r#"<c:calendar-data><c:expand start="{}" end="{}"/></c:calendar-data>"#,
        from.format("%Y%m%dT%H%M%SZ"),
        to.format("%Y%m%dT%H%M%SZ")
    )
}

impl Collection {
    fn as_db_str(self) -> &'static str {
        match self {
            Collection::Calendar => "calendar",
            Collection::AddressBook => "addressbook",
        }
    }
}

/// The collections of `kind` a PROPFIND answer (given by `at`) describes.
fn collections_in(xml: &str, at: &str, kind: Collection) -> Result<Vec<Found>> {
    let marker = match kind {
        Collection::Calendar => "calendar",
        Collection::AddressBook => "addressbook",
    };
    let mut out: Vec<Found> = Vec::new();
    for resp in xml_elements(xml, "response") {
        let Some(href) = xml_elements(resp, "href").first().map(|h| xml_unescape(h)) else {
            continue;
        };
        let is_kind = xml_elements(resp, "resourcetype")
            .first()
            .is_some_and(|rt| xml_has_element(rt, marker));
        if !is_kind {
            continue;
        }
        let url = resolve(at, href.trim())?;
        if out.iter().any(|f| f.url == url) {
            continue;
        }
        let prop = |name: &str| {
            xml_elements(resp, name)
                .first()
                .map(|v| xml_unescape(v).trim().to_string())
                .filter(|v| !v.is_empty())
        };
        // Empty as well when the server does not know the property.
        let privileges = xml_elements(resp, "current-user-privilege-set").concat();
        let writable = privileges.trim().is_empty()
            || ["all", "write", "write-content", "bind"]
                .iter()
                .any(|p| xml_has_element(&privileges, p));
        let components = xml_elements(resp, "supported-calendar-component-set")
            .concat()
            .to_ascii_uppercase();
        out.push(Found {
            url,
            takes_new: writable && (components.trim().is_empty() || components.contains("VEVENT")),
            ctag: prop("getctag")
                .or_else(|| prop("sync-token"))
                .unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Every response of a multistatus: its href, ETag and, if `data_name` is not empty, the
/// content of that property.
fn multistatus_items(xml: &str, data_name: &str) -> Vec<Remote> {
    xml_elements(xml, "response")
        .into_iter()
        .filter_map(|resp| {
            let href = xml_unescape(xml_elements(resp, "href").first()?.trim());
            let etag = xml_elements(resp, "getetag")
                .first()
                .map(|e| xml_unescape(e).trim().to_string())
                .unwrap_or_default();
            let data = (!data_name.is_empty())
                .then(|| {
                    xml_elements(resp, data_name)
                        .first()
                        .map(|d| xml_unescape(d))
                })
                .flatten()
                .filter(|d| !d.trim().is_empty());
            let is_collection = xml_elements(resp, "resourcetype")
                .first()
                .is_some_and(|rt| xml_has_element(rt, "collection"));
            Some(Remote {
                href,
                etag,
                data,
                is_collection,
            })
        })
        .collect()
}

/// An href in a form that compares equal however the server spells it: the path alone,
/// percent-escapes resolved, without a trailing slash.
fn href_key(href: &str) -> String {
    let path = match url::Url::parse(href) {
        Ok(u) => u.path().to_string(),
        Err(_) => href.split(['?', '#']).next().unwrap_or(href).to_string(),
    };
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out)
        .trim_end_matches('/')
        .to_string()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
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

/// Parses the vCards (2.1/3.0/4.0) of a text: name, mail addresses, phones, organisation.
/// vCard 2.1's quoted-printable values (with their soft line breaks) are decoded.
pub fn parse_vcards(text: &str) -> Vec<VCard> {
    use ical_edit::unescape_text;
    // Unfold; a quoted-printable value ending in "=" continues on the next line.
    let mut lines: Vec<String> = Vec::new();
    let mut qp_continues = false;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if qp_continues {
            if let Some(last) = lines.last_mut() {
                last.pop();
                last.push_str(line.trim_start());
                qp_continues = last.ends_with('=');
                continue;
            }
        }
        if let Some(cont) = line.strip_prefix([' ', '\t']) {
            if let Some(last) = lines.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        qp_continues = is_quoted_printable(line) && line.ends_with('=');
        lines.push(line.to_string());
    }

    let mut out = Vec::new();
    let mut cur: Option<(VCard, String)> = None;
    for line in &lines {
        let upper = line.trim().to_ascii_uppercase();
        if upper == "BEGIN:VCARD" {
            cur = Some((VCard::default(), String::new()));
            continue;
        }
        if upper == "END:VCARD" {
            if let Some((mut card, n)) = cur.take() {
                if card.full_name.trim().is_empty() {
                    // N:Family;Given;… → "Given Family"
                    let parts = split_unescaped(&n, ';');
                    card.full_name = [parts.get(1), parts.first()]
                        .into_iter()
                        .flatten()
                        .map(|s| unescape_text(s).trim().to_string())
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
        let Some(prop) = ical_edit::split_prop(line) else {
            continue;
        };
        // Structured values are split before unescaping, so "ACME\; GmbH" stays one part.
        let raw = if is_quoted_printable(line) {
            decode_quoted_printable(prop.value.trim())
        } else {
            prop.value.trim().to_string()
        };
        let value = unescape_text(&raw);
        match prop.name.as_str() {
            "UID" => card.uid = value,
            "FN" => card.full_name = value,
            "N" => *n = raw,
            "EMAIL" if !value.is_empty() => card.emails.push(value),
            "TEL" if !value.is_empty() => card
                .phones
                .push(value.trim_start_matches("tel:").to_string()),
            "ORG" => {
                card.org = split_unescaped(&raw, ';')
                    .first()
                    .map(|o| unescape_text(o).trim().to_string())
                    .unwrap_or_default()
            }
            "TITLE" => card.title = value,
            "NOTE" => card.note = value,
            _ => {}
        }
    }
    out
}

fn is_quoted_printable(line: &str) -> bool {
    ical_edit::split_prop(line).is_some_and(|p| {
        p.params
            .to_ascii_uppercase()
            .split(';')
            .any(|x| x == "ENCODING=QUOTED-PRINTABLE" || x == "QUOTED-PRINTABLE")
    })
}

/// Decodes quoted-printable as UTF-8 (lossy: vCard 2.1 exports are UTF-8 or Latin-1, and the
/// latter's umlauts then show as replacement characters instead of breaking the import).
fn decode_quoted_printable(v: &str) -> String {
    let bytes = v.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(b) = hex {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => e.into_bytes().iter().map(|&b| b as char).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_elements_ignore_prefixes() {
        let xml = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/cal/a.ics</d:href><d:propstat><d:prop><cal:calendar-data>BEGIN:VCALENDAR&#13;
X&amp;Y</cal:calendar-data></d:prop></d:propstat></d:response><D:response xmlns:D="DAV:"><D:href>/cal/b.ics</D:href><D:propstat><D:prop><D:resourcetype><D:collection/><C:calendar xmlns:C="urn:ietf:params:xml:ns:caldav"/></D:resourcetype></D:prop></D:propstat></D:response></d:multistatus>"#;
        let data = multistatus_items(xml, "calendar-data");
        assert_eq!(data.len(), 2);
        assert_eq!(data[0].href, "/cal/a.ics");
        assert_eq!(data[0].data.as_deref(), Some("BEGIN:VCALENDAR\r\nX&Y"));
        assert!(data[1].data.is_none() && data[1].is_collection);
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
    fn the_password_only_goes_over_tls_or_to_this_machine() {
        for ok in [
            "https://cloud.example.de/remote.php/dav/",
            "http://localhost:5232/user/",
            "http://LOCALHOST/dav",
            "http://127.0.0.1:8080/",
            "http://[::1]:8080/",
        ] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://cloud.example.de/dav/",
            "http://localhost.example.org/dav/",
            "http://localhost@example.org/dav/",
            "http://localhost:secret@example.org/",
            "ftp://localhost/",
            "localhost/dav",
            "",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
        // Object addresses come from the server: an answer that points to plain HTTP is not
        // followed with the password, for reads and writes alike.
        let cfg = AccountConfig::new_imap("a", "A", "a@x.de", "i", 993, "s", 465);
        let dav = DavClient::with_password(&cfg, "geheim");
        let plain = resolve("https://cloud.example.de/dav/", "http://198.51.100.7/a.ics").unwrap();
        assert!(dav.get_object(&plain).is_err());
        assert!(dav.put_object(&plain, "text/calendar", "", None).is_err());
        assert!(dav.delete_object(&plain, None).is_err());
        assert!(dav.request("PROPFIND", &plain, Some("0"), "").is_err());
    }

    fn client() -> DavClient {
        let cfg = AccountConfig::new_imap(
            "a",
            "A",
            "user@example.org",
            "imap.example.org",
            993,
            "smtp.example.org",
            465,
        );
        DavClient::with_password(&cfg, "geheim")
    }

    /// The login `client()` sends, as it shows in a request head (lowercased).
    fn login_header() -> String {
        format!(
            "authorization: basic {}",
            BASE64_STD.encode("user@example.org:geheim")
        )
        .to_lowercase()
    }

    const MULTISTATUS_EMPTY: &str = r#"<d:multistatus xmlns:d="DAV:"></d:multistatus>"#;

    #[test]
    fn a_redirect_on_the_same_server_keeps_method_body_and_login() {
        use crate::http::tests::{answer, serve};
        for status in [
            "301 Moved Permanently",
            "302 Found",
            "307 Temporary Redirect",
            "308 Permanent Redirect",
        ] {
            let (base, server) = serve(vec![
                answer(status, "Location: /remote.php/dav/\r\n", ""),
                answer("207 Multi-Status", "", MULTISTATUS_EMPTY),
            ]);
            let (xml, at) = client()
                .request_at(
                    "PROPFIND",
                    &format!("{base}/.well-known/caldav"),
                    Some("0"),
                    "<propfind/>",
                )
                .unwrap();
            assert_eq!(xml, MULTISTATUS_EMPTY);
            assert_eq!(at, format!("{base}/remote.php/dav/"));
            let seen = server.join().unwrap();
            assert_eq!(seen.len(), 2, "{status}");
            assert!(seen[0].starts_with("PROPFIND /.well-known/caldav "));
            assert!(
                seen[1].starts_with("PROPFIND /remote.php/dav/ "),
                "{status}: {}",
                seen[1]
            );
            let second = seen[1].to_lowercase();
            assert!(second.contains(&login_header()), "{status}: {second}");
            assert!(second.contains("\r\ndepth: 0\r\n"), "{status}");
            assert!(
                seen[1].ends_with("\r\n\r\n<propfind/>"),
                "{status}: body is sent again"
            );
        }

        // Writes too: the object and its precondition arrive where the server sent us.
        let (base, server) = serve(vec![
            answer("308 Permanent Redirect", "Location: /new/a.ics\r\n", ""),
            answer("204 No Content", "", ""),
        ]);
        client()
            .put_object(
                &format!("{base}/old/a.ics"),
                "text/calendar",
                "BEGIN:VCALENDAR",
                Some("\"e1\""),
            )
            .unwrap();
        let seen = server.join().unwrap();
        assert!(seen[1].starts_with("PUT /new/a.ics "));
        assert!(seen[1].to_lowercase().contains("if-match: \"e1\""));
        assert!(seen[1].to_lowercase().contains(&login_header()));
        assert!(seen[1].ends_with("BEGIN:VCALENDAR"));
    }

    #[test]
    fn a_redirect_to_another_server_goes_without_the_login() {
        use crate::http::tests::{answer, serve};
        // Another port on this machine is another server.
        let (other, other_server) = serve(vec![answer("207 Multi-Status", "", MULTISTATUS_EMPTY)]);
        let (base, server) = serve(vec![answer(
            "302 Found",
            &format!("Location: {other}/dav/\r\n"),
            "",
        )]);
        let (_, at) = client()
            .request_at("REPORT", &format!("{base}/dav/"), Some("1"), "<report/>")
            .unwrap();
        assert_eq!(at, format!("{other}/dav/"));
        assert!(server.join().unwrap()[0]
            .to_lowercase()
            .contains(&login_header()));
        let seen = other_server.join().unwrap();
        assert!(seen[0].starts_with("REPORT /dav/ "), "{}", seen[0]);
        assert!(seen[0].ends_with("<report/>"));
        assert!(
            !seen[0].to_lowercase().contains("authorization"),
            "the password went to another server: {}",
            seen[0]
        );

        // When that server wants a login, the error names it instead of "wrong password".
        let (other, other_server) = serve(vec![answer(
            "401 Unauthorized",
            "WWW-Authenticate: Basic realm=\"dav\"\r\n",
            "",
        )]);
        let (base, server) = serve(vec![answer(
            "301 Moved Permanently",
            &format!("Location: {other}/dav/\r\n"),
            "",
        )]);
        let err = client()
            .request_at("PROPFIND", &format!("{base}/dav/"), Some("0"), "")
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("{other}/dav/")), "{err}");
        assert!(!err.contains(&t("mail.core.dav.login_rejected")), "{err}");
        server.join().unwrap();
        assert!(!other_server.join().unwrap()[0]
            .to_lowercase()
            .contains("authorization"));

        // Back on the server that was asked, the login is sent again.
        let (base, server) = serve(vec![answer(
            "302 Found",
            "Location: http://localhost:1/x\r\n",
            "",
        )]);
        assert!(!same_origin(&format!("{base}/a"), "http://localhost:1/x"));
        assert!(same_origin(&format!("{base}/a"), &format!("{base}/b?c")));
        assert!(same_origin(
            "https://dav.example.org/a",
            "https://DAV.example.org:443/b"
        ));
        assert!(!same_origin(
            "https://dav.example.org/a",
            "https://dav.example.org:8443/b"
        ));
        assert!(!same_origin(
            "https://dav.example.org/a",
            "https://p12-dav.example.org/b"
        ));
        assert!(!same_origin(
            "https://dav.example.org/a",
            "http://dav.example.org/b"
        ));
        // Nothing listens on port 1: a network error, after one request to the first server.
        assert!(client().get_object(&format!("{base}/a")).is_err());
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn redirects_to_plain_http_loops_and_303_are_not_followed() {
        use crate::http::tests::{answer, serve};
        // Plain HTTP to another machine: refused before anything is sent there.
        let (base, server) = serve(vec![answer(
            "301 Moved Permanently",
            "Location: http://dav.example.org/dav/\r\n",
            "",
        )]);
        let err = client()
            .request_at("PROPFIND", &format!("{base}/dav/"), Some("0"), "")
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with(&tf(
                "mail.core.dav.needs_https",
                &[("url", "http://dav.example.org/dav/")]
            )),
            "{err}"
        );
        assert_eq!(server.join().unwrap().len(), 1);

        // A loop ends after MAX_REDIRECTS redirects.
        let (base, server) = serve(
            (0..=MAX_REDIRECTS)
                .map(|i| answer("302 Found", &format!("Location: /loop{i}\r\n"), ""))
                .collect(),
        );
        let err = client()
            .delete_object(&format!("{base}/start"), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with(&tf(
                "mail.core.dav.too_many_redirects",
                &[("url", &format!("{base}/start"))]
            )),
            "{err}"
        );
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), MAX_REDIRECTS + 1);
        assert!(seen.iter().all(|r| r.starts_with("DELETE ")));

        // 303 would turn a PROPFIND into a GET of something else; a redirect without a
        // target leads nowhere.
        for (status, headers) in [
            ("303 See Other", "Location: /elsewhere\r\n"),
            ("302 Found", ""),
        ] {
            let (base, server) = serve(vec![answer(status, headers, "")]);
            let err = client()
                .request_at("PROPFIND", &format!("{base}/dav/"), Some("0"), "")
                .unwrap_err()
                .to_string();
            assert!(err.contains(&status[..3]), "{err}");
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    #[test]
    fn discovery_follows_a_redirect_and_reads_hrefs_relative_to_where_it_ended() {
        use crate::http::tests::{answer, serve};
        let listing = r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
            <d:response><d:href>/dav/calendars/user/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
            <d:response><d:href>work/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/><c:calendar/></d:resourcetype></d:prop></d:propstat></d:response>
            <d:response><d:href>/dav/calendars/user/home/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/><c:calendar/></d:resourcetype></d:prop></d:propstat></d:response>
        </d:multistatus>"#;
        let (base, server) = serve(vec![
            answer(
                "301 Moved Permanently",
                "Location: /dav/calendars/user/\r\n",
                "",
            ),
            // The address the redirect led to is a plain collection …
            answer(
                "207 Multi-Status",
                "",
                r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/dav/calendars/user/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response></d:multistatus>"#,
            ),
            // … with the calendars in it.
            answer("207 Multi-Status", "", listing),
        ]);
        let found: Vec<String> = client()
            .find_collections(&format!("{base}/.well-known/caldav"), Collection::Calendar)
            .unwrap()
            .into_iter()
            .map(|f| f.url)
            .collect();
        assert_eq!(
            found,
            vec![
                format!("{base}/dav/calendars/user/work/"),
                format!("{base}/dav/calendars/user/home/"),
            ]
        );
        let seen = server.join().unwrap();
        assert!(seen[1].starts_with("PROPFIND /dav/calendars/user/ "));
        assert!(seen[1].to_lowercase().contains("\r\ndepth: 0\r\n"));
        assert!(seen[2].starts_with("PROPFIND /dav/calendars/user/ "));
        assert!(seen[2].to_lowercase().contains("\r\ndepth: 1\r\n"));
    }

    /// A multistatus answer made of `responses`.
    fn multistatus(responses: &[String]) -> String {
        crate::http::tests::answer(
            "207 Multi-Status",
            "",
            &format!(
                r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/">{}</d:multistatus>"#,
                responses.concat()
            ),
        )
    }

    /// A collection in a PROPFIND answer: `kind` is `c:calendar`, `card:addressbook` or
    /// empty for a plain collection.
    fn collection_response(href: &str, kind: &str, ctag: &str) -> String {
        let kind = if kind.is_empty() {
            String::new()
        } else {
            format!("<{kind}/>")
        };
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/>{kind}</d:resourcetype><cs:getctag>{ctag}</cs:getctag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat><d:propstat><d:prop><d:sync-token/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>"
        )
    }

    /// An object in a REPORT/PROPFIND answer, with its content under `data_tag` if given.
    fn object_response(href: &str, etag: &str, data: Option<(&str, &str)>) -> String {
        let data = data
            .map(|(tag, text)| format!("<{tag}>{}</{tag}>", xml_escape(text)))
            .unwrap_or_default();
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getetag>{etag}</d:getetag><d:resourcetype/>{data}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    }

    /// A one-hour event `days` from today.
    fn ics(uid: &str, summary: &str, days: i64) -> String {
        let day = (Utc::now() + Duration::days(days)).format("%Y%m%d");
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:{day}T090000Z\r\nDTEND:{day}T100000Z\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }

    fn vcf(uid: &str, name: &str) -> String {
        format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{name}\r\nEMAIL:{uid}@example.com\r\nEND:VCARD\r\n"
        )
    }

    fn store_with_account() -> MailStore {
        let store = MailStore::open_in_memory().unwrap();
        store
            .upsert_account(&crate::model::Account {
                id: "a".into(),
                name: "A".into(),
                email: "user@example.org".into(),
                protocol: crate::model::ProtocolKind::Imap,
                host: "imap.example.org".into(),
                enabled: true,
            })
            .unwrap();
        store
    }

    fn titles(store: &MailStore) -> Vec<String> {
        let mut t: Vec<String> = store
            .list_events("")
            .unwrap()
            .into_iter()
            .map(|e| e.title)
            .collect();
        t.sort();
        t
    }

    fn names(store: &MailStore) -> Vec<String> {
        let mut n: Vec<String> = store
            .list_contacts("")
            .unwrap()
            .into_iter()
            .map(|c| c.display_name)
            .collect();
        n.sort();
        n
    }

    #[test]
    fn calendars_are_skipped_while_unchanged_and_then_only_changes_are_downloaded() {
        use crate::http::tests::serve;
        let cal = "c:calendar-data";
        let home = |work_ctag: &str| {
            vec![
                // The address is a plain collection …
                multistatus(&[collection_response("/cal/", "", "")]),
                // … holding two calendars.
                multistatus(&[
                    collection_response("/cal/", "", ""),
                    collection_response("/cal/work/", "c:calendar", work_ctag),
                    collection_response("/cal/home/", "c:calendar", "h1"),
                ]),
            ]
        };
        let mut answers = home("w1");
        // Round 1: nothing known, both calendars in full.
        answers.push(multistatus(&[
            object_response(
                "/cal/work/a.ics",
                "\"a1\"",
                Some((cal, &ics("a", "Alpha", 1))),
            ),
            object_response(
                "/cal/work/b.ics",
                "\"b1\"",
                Some((cal, &ics("b", "Beta", 2))),
            ),
        ]));
        answers.push(multistatus(&[object_response(
            "/cal/home/h.ics",
            "\"h1\"",
            Some((cal, &ics("h", "Heim", 3))),
        )]));
        // Round 2: the change tags are the same.
        answers.extend(home("w1"));
        // Round 3: "work" changed. Its ETags: a changed, c is new, b is gone.
        answers.extend(home("w2"));
        answers.push(multistatus(&[
            object_response("/cal/work/a.ics", "\"a2\"", None),
            object_response("/cal/work/c.ics", "\"c1\"", None),
        ]));
        answers.push(multistatus(&[
            object_response(
                "/cal/work/a.ics",
                "\"a2\"",
                Some((cal, &ics("a", "Alpha neu", 5))),
            ),
            // Spelled as an absolute address: still the object that was listed.
            object_response(
                "https://dav.example.org/cal/work/c.ics",
                "\"c1\"",
                Some((cal, &ics("c", "Gamma", 6))),
            ),
        ]));
        let (base, server) = serve(answers);
        let url = format!("{base}/cal/");
        let store = store_with_account();
        let dav = client();
        // Made here and not on the server: no sync may take it away.
        store
            .upsert_event(&CalendarEvent {
                id: "local-1".into(),
                remote_id: String::new(),
                title: "Lokal".into(),
                start_at: Utc::now() + Duration::days(1),
                end_at: Utc::now() + Duration::days(1) + Duration::hours(1),
                ..cached("", "2026-12-14T09:00:00Z", "2026-12-14T10:00:00Z")
            })
            .unwrap();

        assert_eq!(dav.sync_calendar(&store, &url).unwrap(), 3);
        assert_eq!(titles(&store), ["Alpha", "Beta", "Heim", "Lokal"]);
        assert_eq!(dav.sync_calendar(&store, &url).unwrap(), 3);
        assert_eq!(titles(&store), ["Alpha", "Beta", "Heim", "Lokal"]);
        assert_eq!(dav.sync_calendar(&store, &url).unwrap(), 3);
        assert_eq!(titles(&store), ["Alpha neu", "Gamma", "Heim", "Lokal"]);

        let seen = server.join().unwrap();
        let heads: Vec<&str> = seen
            .iter()
            .map(|r| r.split(" HTTP").next().unwrap())
            .collect();
        assert_eq!(
            heads,
            [
                "PROPFIND /cal/",
                "PROPFIND /cal/",
                "REPORT /cal/work/",
                "REPORT /cal/home/",
                // Round 2: discovery only.
                "PROPFIND /cal/",
                "PROPFIND /cal/",
                // Round 3: the listing and one multiget of the changed calendar.
                "PROPFIND /cal/",
                "PROPFIND /cal/",
                "REPORT /cal/work/",
                "REPORT /cal/work/",
            ]
        );
        assert!(seen[1].contains("getctag") && seen[1].contains("sync-token"));
        assert!(seen[2].contains("<c:calendar-data>") && seen[2].contains("<c:time-range"));
        let listing = &seen[8];
        assert!(listing.contains("calendar-query") && listing.contains("<d:getetag/>"));
        assert!(!listing.contains("calendar-data"), "ETags only: {listing}");
        let multiget = &seen[9];
        assert!(multiget.contains("<c:calendar-multiget"));
        assert!(multiget.contains("<c:expand "));
        assert!(
            multiget.contains("<d:href>/cal/work/a.ics</d:href><d:href>/cal/work/c.ics</d:href>")
        );
        assert!(!multiget.contains("b.ics") && !multiget.contains("h.ics"));

        let state = store.dav_collections("a", "calendar").unwrap();
        assert_eq!(state.len(), 2);
        assert_eq!(state[1].ctag, "w2");
        let items = store.dav_items("a", "calendar", &state[1].url).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items["/cal/work/a.ics"], "\"a2\"");
        assert_eq!(items["/cal/work/c.ics"], "\"c1\"");
    }

    #[test]
    fn an_address_book_downloads_changed_cards_only_and_falls_back_without_multiget() {
        use crate::http::tests::{answer, serve};
        let card = "card:address-data";
        let book =
            |ctag: &str| multistatus(&[collection_response("/book/", "card:addressbook", ctag)]);
        let (base, server) = serve(vec![
            // Round 1: the address is the book itself; all of it.
            book("1"),
            multistatus(&[
                object_response("/book/a.vcf", "\"a1\"", Some((card, &vcf("a", "Anna")))),
                object_response("/book/b.vcf", "\"b1\"", Some((card, &vcf("b", "Bob")))),
            ]),
            // Round 2: changed. a has a new ETag, c is new, b is gone.
            book("2"),
            multistatus(&[
                collection_response("/book/", "card:addressbook", "2"),
                object_response("/book/a.vcf", "\"a2\"", None),
                object_response("/book/c%20d.vcf", "\"c1\"", None),
            ]),
            multistatus(&[
                object_response("/book/a.vcf", "\"a2\"", Some((card, &vcf("a", "Anna Neu")))),
                object_response("/book/c%20d.vcf", "\"c1\"", Some((card, &vcf("c", "Carl")))),
            ]),
            // Round 3: unchanged.
            book("2"),
            // Round 4: changed again, and this server answers no multiget: all in one query.
            book("3"),
            multistatus(&[
                collection_response("/book/", "card:addressbook", "3"),
                object_response("/book/a.vcf", "\"a2\"", None),
                object_response("/book/c%20d.vcf", "\"c2\"", None),
            ]),
            answer("501 Not Implemented", "", ""),
            multistatus(&[
                object_response("/book/a.vcf", "\"a2\"", Some((card, &vcf("a", "Anna Neu")))),
                object_response(
                    "/book/c%20d.vcf",
                    "\"c2\"",
                    Some((card, &vcf("c", "Carla"))),
                ),
            ]),
        ]);
        let url = format!("{base}/book/");
        let store = store_with_account();
        let dav = client();
        store
            .upsert_contact(&Contact {
                id: "local".into(),
                account_id: "a".into(),
                remote_id: String::new(),
                display_name: "Lokal".into(),
                email: "lokal@example.com".into(),
                phone: String::new(),
                company: String::new(),
                job_title: String::new(),
                notes: String::new(),
                source: ContactSource::Local,
            })
            .unwrap();

        assert_eq!(dav.sync_contacts(&store, &url).unwrap(), 2);
        assert_eq!(names(&store), ["Anna", "Bob", "Lokal"]);
        assert_eq!(dav.sync_contacts(&store, &url).unwrap(), 2);
        assert_eq!(names(&store), ["Anna Neu", "Carl", "Lokal"]);
        assert_eq!(dav.sync_contacts(&store, &url).unwrap(), 2);
        assert_eq!(dav.sync_contacts(&store, &url).unwrap(), 2);
        assert_eq!(names(&store), ["Anna Neu", "Carla", "Lokal"]);

        let seen = server.join().unwrap();
        let heads: Vec<String> = seen
            .iter()
            .map(|r| {
                let line = r.split(" HTTP").next().unwrap();
                let depth = r.to_lowercase().contains("\r\ndepth: 1\r\n");
                format!("{line} {}", if depth { 1 } else { 0 })
            })
            .collect();
        assert_eq!(
            heads,
            [
                "PROPFIND /book/ 0",
                "REPORT /book/ 1",
                "PROPFIND /book/ 0",
                "PROPFIND /book/ 1",
                "REPORT /book/ 1",
                "PROPFIND /book/ 0",
                "PROPFIND /book/ 0",
                "PROPFIND /book/ 1",
                "REPORT /book/ 1",
                "REPORT /book/ 1",
            ]
        );
        assert!(seen[1].contains("addressbook-query"));
        assert!(seen[4].contains("addressbook-multiget"));
        assert!(seen[4].contains("<d:href>/book/a.vcf</d:href><d:href>/book/c%20d.vcf</d:href>"));
        assert!(seen[8].contains("addressbook-multiget") && !seen[8].contains("a.vcf"));
        assert!(seen[9].contains("addressbook-query"));
        let state = store.dav_collections("a", "addressbook").unwrap();
        assert_eq!(state[0].ctag, "3");
        assert_eq!(
            store.dav_items("a", "addressbook", &state[0].url).unwrap()["/book/c%20d.vcf"],
            "\"c2\""
        );
    }

    #[test]
    fn a_cache_from_before_the_sync_state_is_taken_over_and_a_moved_window_downloads_again() {
        use crate::http::tests::serve;
        let cal = "c:calendar-data";
        let calendar =
            |ctag: &str| multistatus(&[collection_response("/cal/work/", "c:calendar", ctag)]);
        let full = || {
            multistatus(&[object_response(
                "/cal/work/a.ics",
                "\"a1\"",
                Some((cal, &ics("a", "Alpha", 1))),
            )])
        };
        let (base, server) = serve(vec![
            calendar("w1"),
            full(),
            // Same change tag a week later: the window moved, so everything once more.
            calendar("w1"),
            full(),
            // The account points to another calendar now: the old one's events go.
            multistatus(&[collection_response("/other/", "c:calendar", "o1")]),
            multistatus(&[]),
        ]);
        // What the previous version left: an event whose object was deleted on the server
        // since, and one that only exists here.
        let path = crate::store::tests::v1_cache(&[]);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let start = (Utc::now() + Duration::days(1)).to_rfc3339();
            let end = (Utc::now() + Duration::days(1) + Duration::hours(1)).to_rfc3339();
            for (id, remote_id, title) in [
                ("dav-a-old", "/cal/work/gone.ics#x", "Geist"),
                ("local-1", "", "Lokal"),
            ] {
                conn.execute(
                    "INSERT INTO events (id, account_id, remote_id, title, start_at, end_at)
                     VALUES (?1, 'a', ?2, ?3, ?4, ?5)",
                    rusqlite::params![id, remote_id, title, start, end],
                )
                .unwrap();
            }
        }
        let store = MailStore::open(&path).unwrap();
        assert!(store.dav_collections("a", "calendar").unwrap().is_empty());
        assert_eq!(titles(&store), ["Geist", "Lokal"]);
        let dav = client();
        let url = format!("{base}/cal/work/");

        assert_eq!(dav.sync_calendar(&store, &url).unwrap(), 1);
        assert_eq!(titles(&store), ["Alpha", "Lokal"]);
        let mut state = store.dav_collections("a", "calendar").unwrap().remove(0);
        assert_eq!(state.ctag, "w1");
        let items = store.dav_items("a", "calendar", &state.url).unwrap();

        state.window_from = state
            .window_from
            .map(|w| w - Duration::days(WINDOW_REFRESH_DAYS + 1));
        store
            .save_dav_collection("a", "calendar", &state, &items)
            .unwrap();
        assert_eq!(dav.sync_calendar(&store, &url).unwrap(), 1);
        let refreshed = store.dav_collections("a", "calendar").unwrap().remove(0);
        assert!(refreshed.window_from > state.window_from);

        assert_eq!(
            dav.sync_calendar(&store, &format!("{base}/other/"))
                .unwrap(),
            0
        );
        assert_eq!(titles(&store), ["Lokal"]);
        let state = store.dav_collections("a", "calendar").unwrap();
        assert_eq!(state.len(), 1);
        assert!(state[0].url.ends_with("/other/"));

        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 6);
        assert!(seen[3].contains("<c:calendar-data>"), "{}", seen[3]);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hrefs_compare_however_they_are_spelled() {
        assert_eq!(href_key("/book/c%20d.vcf"), "/book/c d.vcf");
        assert_eq!(
            href_key("https://dav.example.org/book/c%20d.vcf"),
            "/book/c d.vcf"
        );
        assert_eq!(href_key("/cal/work/"), href_key("/cal/work"));
        assert_ne!(href_key("/cal/work/a.ics"), href_key("/cal/work/b.ics"));
        let items = multistatus_items(
            r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/b/a.vcf</d:href><d:propstat><d:prop><d:getetag>"e&amp;1"</d:getetag></d:prop></d:propstat></d:response><d:response><d:href>/b/gone.vcf</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response></d:multistatus>"#,
            "address-data",
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].etag, "\"e&1\"");
        assert!(items.iter().all(|r| r.data.is_none() && !r.is_collection));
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
            body_appends: false,
            recurrence: crate::model::RecurrenceRule::Weekly,
            all_day: false,
        };
        let ics = event_ics("u@x", &draft, ("Anna", "anna@x.de"));
        assert!(ics.contains("RRULE:FREQ=WEEKLY\r\n"));
        assert!(ics.contains("SUMMARY:Review\\; Q1\\, final\r\n"));
        // A series is anchored in the local zone (when it has a name) to survive DST.
        assert!(ics.contains("DTSTART:20261215T090000Z\r\n") || ics.contains("DTSTART;TZID="));
        assert_eq!(back_start(&ics), "2026-12-15T09:00:00+00:00");
        assert!(ics.contains("DESCRIPTION:Zeile\\nZwei\r\n"));
        assert!(ics.contains("ATTENDEE;"));
        let back = parse_ics_events(&ics);
        assert_eq!(back[0].summary, "Review; Q1, final");
    }

    fn back_start(ics: &str) -> String {
        parse_ics_events(ics)[0].start.to_rfc3339()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn cached(remote_id: &str, start: &str, end: &str) -> CalendarEvent {
        CalendarEvent {
            id: "dav-a-1".into(),
            account_id: "a".into(),
            remote_id: remote_id.into(),
            title: "Jour fixe".into(),
            start_at: utc(start),
            end_at: utc(end),
            location: "Raum 1".into(),
            organizer_name: String::new(),
            organizer_email: String::new(),
            is_all_day: false,
            response_status: EventResponseStatus::None,
            body_preview: "Agenda".into(),
            meeting_url: None,
            reminder_minutes: None,
        }
    }

    fn draft_from(ev: &CalendarEvent) -> NewEventDraft {
        NewEventDraft {
            account_id: ev.account_id.clone(),
            title: ev.title.clone(),
            start_at: ev.start_at,
            end_at: ev.end_at,
            location: ev.location.clone(),
            attendees: Vec::new(),
            body: ev.body_preview.clone(),
            body_appends: false,
            recurrence: crate::model::RecurrenceRule::None,
            all_day: false,
        }
    }

    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:s1\r\nDTSTART:20261214T090000Z\r\nDTEND:20261214T100000Z\r\nRRULE:FREQ=WEEKLY\r\nSUMMARY:Jour fixe\r\nLOCATION:Raum 1\r\nDESCRIPTION:Agenda\r\nCATEGORIES:Team\r\nATTENDEE;CN=Bob:mailto:bob@x.de\r\nBEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nDESCRIPTION:Alarm\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn editing_a_single_event_keeps_what_the_dialog_does_not_show() {
        let ics = SERIES.replace("RRULE:FREQ=WEEKLY\r\n", "");
        let orig = cached(
            "/cal/s1.ics#2026-12-14T09:00:00+00:00",
            "2026-12-14T09:00:00Z",
            "2026-12-14T10:00:00Z",
        );
        let mut draft = draft_from(&orig);
        draft.title = "Jour fixe, neu".into();
        draft.start_at = utc("2026-12-14T10:00:00Z");
        draft.end_at = utc("2026-12-14T11:00:00Z");
        draft.attendees = vec!["bob@x.de".into(), "eve@x.de".into()];
        let out = patch_event_ics(&ics, &orig, &draft, ("Anna", "anna@x.de")).unwrap();
        assert!(!out.occurrence);
        assert!(
            out.ics.split("\r\n").all(|l| l.len() <= 75),
            "lines are folded"
        );
        let ics = ical_edit::unfold_lines(&out.ics).join("\r\n") + "\r\n";
        assert!(ics.contains("SUMMARY:Jour fixe\\, neu\r\n"));
        assert!(ics.contains("DTSTART:20261214T100000Z\r\n"));
        assert!(ics.contains("CATEGORIES:Team\r\n"));
        assert!(
            ics.contains("DESCRIPTION:Agenda\r\n"),
            "unchanged notes stay as they are"
        );
        assert!(ics.contains("TRIGGER:-PT15M\r\n"));
        assert!(ics.contains("DESCRIPTION:Alarm\r\n"));
        assert_eq!(ics.matches("mailto:bob@x.de").count(), 1);
        assert!(ics.contains("mailto:eve@x.de"));
        assert!(ics.contains("ORGANIZER;CN=Anna:mailto:anna@x.de"));
        assert!(ics.contains("SEQUENCE:1\r\n"));
    }

    #[test]
    fn a_note_added_to_a_long_description_keeps_the_rest_of_it() {
        let long = "Punkt; ".repeat(400) + "Einwahl 0123";
        let ics = SERIES.replace("RRULE:FREQ=WEEKLY\r\n", "").replace(
            "DESCRIPTION:Agenda",
            &format!("DESCRIPTION;LANGUAGE=de:{}", ical_edit::escape_text(&long)),
        );
        let mut orig = cached(
            "/cal/s1.ics#2026-12-14T09:00:00+00:00",
            "2026-12-14T09:00:00Z",
            "2026-12-14T10:00:00Z",
        );
        assert!(!orig.notes_may_be_cut());
        orig.body_preview = long.chars().take(DAV_NOTES_CHARS).collect();
        assert!(orig.notes_may_be_cut());
        let mut draft = draft_from(&orig);
        draft.body_appends = true;
        draft.body = String::new();
        let same = patch_event_ics(&ics, &orig, &draft, ("Anna", "anna@x.de")).unwrap();
        assert_eq!(parse_ics_events(&same.ics)[0].description, long);
        draft.body = "Laptop mitbringen".into();
        let out = patch_event_ics(&ics, &orig, &draft, ("Anna", "anna@x.de")).unwrap();
        assert_eq!(
            parse_ics_events(&out.ics)[0].description,
            format!("{long}\n\nLaptop mitbringen")
        );
    }

    #[test]
    fn editing_an_occurrence_adds_an_override_and_keeps_the_series() {
        let orig = cached(
            "/cal/s1.ics#20261221T090000Z",
            "2026-12-21T09:00:00Z",
            "2026-12-21T10:00:00Z",
        );
        let mut draft = draft_from(&orig);
        draft.start_at = utc("2026-12-21T13:00:00Z");
        draft.end_at = utc("2026-12-21T14:00:00Z");
        let out = patch_event_ics(SERIES, &orig, &draft, ("Anna", "anna@x.de")).unwrap();
        assert!(out.occurrence);
        let ics = out.ics;
        assert_eq!(ics.matches("BEGIN:VEVENT").count(), 2);
        assert_eq!(
            ics.matches("RRULE:FREQ=WEEKLY").count(),
            1,
            "the series stays"
        );
        assert!(
            ics.contains("DTSTART:20261214T090000Z\r\n"),
            "series start unchanged"
        );
        assert!(ics.contains("RECURRENCE-ID:20261221T090000Z\r\n"));
        assert!(ics.contains("DTSTART:20261221T130000Z\r\n"));
        // The override is found again on the next edit.
        let orig2 = CalendarEvent {
            start_at: draft.start_at,
            end_at: draft.end_at,
            ..orig.clone()
        };
        let mut draft2 = draft_from(&orig2);
        draft2.title = "Verschoben".into();
        let again = patch_event_ics(&ics, &orig2, &draft2, ("Anna", "anna@x.de")).unwrap();
        assert_eq!(again.ics.matches("BEGIN:VEVENT").count(), 2);
        assert!(again.ics.contains("SUMMARY:Verschoben"));
        assert_eq!(again.ics.matches("SUMMARY:Jour fixe").count(), 1);
    }

    #[test]
    fn deleting_an_occurrence_excludes_only_it() {
        let orig = cached(
            "/cal/s1.ics#20261221T090000Z",
            "2026-12-21T09:00:00Z",
            "2026-12-21T10:00:00Z",
        );
        let rest = exclude_occurrence(SERIES, &orig).unwrap();
        assert!(rest.contains("EXDATE:20261221T090000Z\r\n"));
        assert!(rest.contains("RRULE:FREQ=WEEKLY"));
        let single = SERIES.replace("RRULE:FREQ=WEEKLY\r\n", "");
        let one = cached(
            "/cal/s1.ics#2026-12-14T09:00:00+00:00",
            "2026-12-14T09:00:00Z",
            "2026-12-14T10:00:00Z",
        );
        assert!(
            exclude_occurrence(&single, &one).is_none(),
            "a single event deletes the resource"
        );
    }

    #[test]
    fn deleting_a_moved_occurrence_works_wherever_it_stands() {
        let moved = "BEGIN:VEVENT\r\nUID:s1\r\nRECURRENCE-ID:20261221T090000Z\r\nDTSTART:20261221T130000Z\r\nDTEND:20261221T140000Z\r\nSUMMARY:Verschoben\r\nEND:VEVENT\r\n";
        let orig = cached(
            "/cal/s1.ics#20261221T090000Z",
            "2026-12-21T13:00:00Z",
            "2026-12-21T14:00:00Z",
        );
        let expected = exclude_occurrence(SERIES, &orig).unwrap();
        assert!(expected.contains("EXDATE:20261221T090000Z\r\nEND:VEVENT"));
        let before = SERIES.replacen("BEGIN:VEVENT", &format!("{moved}BEGIN:VEVENT"), 1);
        let after = SERIES.replace("END:VCALENDAR", &format!("{moved}END:VCALENDAR"));
        assert_eq!(exclude_occurrence(&before, &orig).unwrap(), expected);
        assert_eq!(exclude_occurrence(&after, &orig).unwrap(), expected);
    }

    /// A series the server does not expand shows all its dates; one of them can be deleted.
    #[test]
    fn a_series_the_server_does_not_expand_is_shown_with_all_its_dates() {
        use crate::http::tests::serve;
        let start = Utc::now().date_naive() - Duration::days(371);
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:s\r\nDTSTART:{}T090000Z\r\nDTEND:{}T100000Z\r\nRRULE:FREQ=WEEKLY\r\nSUMMARY:Team\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            start.format("%Y%m%d"),
            start.format("%Y%m%d"),
        );
        let (base, _server) = serve(vec![
            multistatus(&[collection_response("/cal/", "c:calendar", "1")]),
            multistatus(&[object_response(
                "/cal/s.ics",
                "\"1\"",
                Some(("c:calendar-data", &ics)),
            )]),
        ]);
        let store = store_with_account();
        // Its first date only, as an earlier version stored it.
        let first = format!(
            "/cal/s.ics#{}",
            start.and_hms_opt(9, 0, 0).unwrap().and_utc().to_rfc3339()
        );
        store
            .upsert_event(&cached(
                &first,
                "2020-01-01T09:00:00Z",
                "2020-01-01T10:00:00Z",
            ))
            .unwrap();
        client()
            .sync_calendar(&store, &format!("{base}/cal/"))
            .unwrap();
        let events = store.list_events("").unwrap();
        let next = events
            .iter()
            .find(|e| e.start_at.date_naive() == start + Duration::days(378))
            .unwrap();
        assert!(events.len() > 55, "{}", events.len());
        let rest = exclude_occurrence(&ics, next).unwrap();
        assert!(rest.contains(&format!("EXDATE:{}", ical_edit::utc_stamp(next.start_at))));
    }

    #[test]
    fn what_is_made_here_is_not_there_twice_after_the_sync() {
        use crate::http::tests::{answer, serve};
        let cal = |ctag| multistatus(&[collection_response("/u%40x/cal/", "c:calendar", ctag)]);
        let book =
            |ctag| multistatus(&[collection_response("/u%40x/b/", "card:addressbook", ctag)]);
        let (base, server) = serve(vec![
            cal("1"),
            answer("201 Created", "", ""),
            book("1"),
            answer("201 Created", "", ""),
        ]);
        let store = store_with_account();
        let dav = client();
        let mut draft = draft_from(&cached("", "2026-12-14T09:00:00Z", "2026-12-14T10:00:00Z"));
        draft.start_at = Utc::now() + Duration::days(1);
        draft.end_at = draft.start_at + Duration::hours(1);
        let event = dav
            .create_event(&format!("{base}/u@x/cal/"), &draft, ("A", "a@x.de"))
            .unwrap();
        let contact = dav
            .upsert_contact(
                &format!("{base}/u@x/b/"),
                &Contact {
                    id: String::new(),
                    account_id: "a".into(),
                    remote_id: String::new(),
                    display_name: "Bob".into(),
                    email: "bob@example.com".into(),
                    phone: String::new(),
                    company: String::new(),
                    job_title: String::new(),
                    notes: String::new(),
                    source: ContactSource::Local,
                },
                None,
            )
            .unwrap();
        let seen = server.join().unwrap();
        let path = |n: usize| seen[n].split(' ').nth(1).unwrap().to_string();
        for n in [1, 3] {
            assert!(
                path(n).starts_with("/u%40x/") && !path(n).contains("vexel"),
                "{}",
                path(n)
            );
        }

        // The rows stand there as an earlier version wrote them, with '@'.
        let old = |id: &str| id.replace("%40", "@");
        store
            .upsert_event(&CalendarEvent {
                id: "dav-a-old".into(),
                remote_id: old(&event.remote_id),
                ..event.clone()
            })
            .unwrap();
        store
            .upsert_contact(&Contact {
                id: "carddav-a-old".into(),
                remote_id: old(&contact.remote_id),
                ..contact.clone()
            })
            .unwrap();
        let stamp = draft.start_at.format("%Y%m%dT%H%M%SZ");
        let ics = format!("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:n\r\nDTSTART:{stamp}\r\nSUMMARY:Jour fixe\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        let (base, _server) = serve(vec![
            cal("2"),
            multistatus(&[object_response(
                &path(1),
                "\"1\"",
                Some(("c:calendar-data", &ics)),
            )]),
            book("2"),
            multistatus(&[object_response(
                &path(3),
                "\"1\"",
                Some(("card:address-data", &vcf("bob", "Bob"))),
            )]),
        ]);
        // As if synced before: only then nothing else tidies up.
        for (kind, dir) in [("calendar", "cal"), ("addressbook", "b")] {
            store
                .save_dav_collection(
                    "a",
                    kind,
                    &DavCollection {
                        url: format!("{base}/u%40x/{dir}/"),
                        ctag: "1".into(),
                        window_from: None,
                    },
                    &HashMap::new(),
                )
                .unwrap();
        }
        dav.sync_calendar(&store, &format!("{base}/u@x/cal/"))
            .unwrap();
        dav.sync_contacts(&store, &format!("{base}/u@x/b/"))
            .unwrap();
        assert_eq!(titles(&store), ["Jour fixe"]);
        assert_eq!(names(&store), ["Bob"]);
    }

    #[test]
    fn new_events_go_where_events_can_be_written() {
        let collection = |href: &str, extra: &str| {
            collection_response(href, "c:calendar", "1")
                .replace("<cs:getctag>", &format!("{extra}<cs:getctag>"))
        };
        let comps = |name: &str| {
            format!("<c:supported-calendar-component-set><c:comp name=\"{name}\"/></c:supported-calendar-component-set>")
        };
        let rights = |name: &str| {
            format!("<d:current-user-privilege-set><d:privilege><d:read/></d:privilege><d:privilege><d:{name}/></d:privilege></d:current-user-privilege-set>")
        };
        let chosen = |list: &[String]| {
            let xml = multistatus(list);
            let found = collections_in(&xml, "https://x.de/", Collection::Calendar).unwrap();
            assert_eq!(found.len(), list.len());
            for_new_objects(found).unwrap().url
        };
        let tasks = collection("/tasks/", &comps("VTODO"));
        let birthdays = collection("/birthdays/", &(comps("VEVENT") + &rights("read-acl")));
        let mine = collection("/mine/", &(comps("VEVENT") + &rights("write-content")));
        let silent = collection("/silent/", "<d:current-user-privilege-set/>");
        assert_eq!(
            chosen(&[tasks.clone(), birthdays.clone(), mine]),
            "https://x.de/mine/"
        );
        assert_eq!(chosen(&[tasks.clone(), silent]), "https://x.de/silent/");
        assert_eq!(chosen(&[tasks, birthdays]), "https://x.de/tasks/");
        assert!(for_new_objects(Vec::new()).is_none());
    }

    #[test]
    fn contact_edits_patch_the_stored_vcard() {
        let vcf = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:u1\r\nFN:Anna Weber\r\nN:Weber;Anna;;;\r\nEMAIL;TYPE=WORK:anna@x.de\r\nEMAIL;TYPE=HOME:anna@home.example\r\nTEL;TYPE=WORK:+49 30 1\r\nORG:ACME GmbH;IT\r\nPHOTO;ENCODING=b;TYPE=JPEG:AAAA\r\nBDAY:1980-01-02\r\nEND:VCARD\r\n";
        let orig = Contact {
            id: "c".into(),
            account_id: "a".into(),
            remote_id: "/book/u1.vcf#u1".into(),
            display_name: "Anna Weber".into(),
            email: "anna@x.de".into(),
            phone: "+49 30 1".into(),
            company: "ACME GmbH".into(),
            job_title: String::new(),
            notes: String::new(),
            source: ContactSource::CardDav,
        };
        let edited = Contact {
            display_name: "Anna Maria Weber".into(),
            email: "anna@acme.example".into(),
            company: "ACME; AG".into(),
            notes: "Zeile 1\nZeile 2".into(),
            ..orig.clone()
        };
        let out = patch_vcard(vcf, "u1", &orig, &edited);
        assert!(out.contains("FN:Anna Maria Weber\r\n"));
        assert!(out.contains("N:Weber;Anna Maria;;;\r\n"));
        assert!(out.contains("EMAIL;TYPE=WORK:anna@acme.example\r\n"));
        assert!(out.contains("EMAIL;TYPE=HOME:anna@home.example\r\n"));
        assert!(out.contains("TEL;TYPE=WORK:+49 30 1\r\n"));
        assert!(out.contains("ORG:ACME\\; AG;IT\r\n"));
        assert!(out.contains("PHOTO;ENCODING=b;TYPE=JPEG:AAAA\r\n"));
        assert!(out.contains("BDAY:1980-01-02\r\n"));
        let back = parse_vcards(&out);
        assert_eq!(back[0].org, "ACME; AG");
        assert_eq!(back[0].note, "Zeile 1\nZeile 2");
    }

    #[test]
    fn vcard_21_quoted_printable_is_decoded() {
        let vcf = "BEGIN:VCARD\r\nVERSION:2.1\r\nN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:M=C3=BCller;J=\r\n=C3=BCrgen;;;\r\nNOTE;ENCODING=QUOTED-PRINTABLE:a=3Db\r\nEND:VCARD\r\n";
        let cards = parse_vcards(vcf);
        assert_eq!(cards[0].full_name, "Jürgen Müller");
        assert_eq!(cards[0].note, "a=b");
    }

    #[test]
    fn vcard_export_round_trips_through_parser() {
        let ct = Contact {
            id: "c1".into(),
            account_id: "a".into(),
            remote_id: String::new(),
            display_name: "Anna Weber".into(),
            email: "anna@acme.example".into(),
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
        assert_eq!(parsed[0].emails, vec!["anna@acme.example"]);
        assert_eq!(parsed[0].phones, vec!["+49 30 555"]);
        assert_eq!(parsed[0].title, "Architect");
        assert_eq!(parsed[0].note, "Zeile 1\nZeile 2");
    }
}
