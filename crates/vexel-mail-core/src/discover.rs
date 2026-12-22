//! Finds out where a mailbox lives from its address: known providers, the domain's MX records
//! (Microsoft 365 and Google Workspace behind a company domain) and RFC 6186 SRV records for
//! IMAP/SMTP. DNS goes to the system resolver (`/etc/resolv.conf`) with a small UDP client.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredKind {
    Microsoft365,
    Imap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub kind: DiscoveredKind,
    /// Provider shown to the user ("Gmail", "Microsoft 365", …); `None` if only guessed.
    pub provider: Option<String>,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// The provider wants an app password instead of the account password.
    pub app_password_hint: Option<&'static str>,
    /// Servers come from a known provider or DNS, not from `imap.<domain>`.
    pub confident: bool,
}

fn gmail_hint() -> &'static str {
    crate::model::t_static("mail.core.discover.gmail_app_password")
}

fn icloud_hint() -> &'static str {
    crate::model::t_static("mail.core.discover.icloud_app_password")
}

fn domain_of(email: &str) -> String {
    email
        .rsplit_once('@')
        .map(|(_, d)| d)
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn imap(
    provider: Option<&str>,
    imap: (&str, u16),
    smtp: (&str, u16),
    hint: Option<&'static str>,
) -> Discovery {
    Discovery {
        kind: DiscoveredKind::Imap,
        provider: provider.map(str::to_string),
        imap_host: imap.0.to_string(),
        imap_port: imap.1,
        smtp_host: smtp.0.to_string(),
        smtp_port: smtp.1,
        app_password_hint: hint,
        confident: true,
    }
}

fn microsoft(provider: &str) -> Discovery {
    Discovery {
        kind: DiscoveredKind::Microsoft365,
        provider: Some(provider.to_string()),
        imap_host: "outlook.office365.com".into(),
        imap_port: 993,
        smtp_host: "smtp.office365.com".into(),
        smtp_port: 587,
        app_password_hint: None,
        confident: true,
    }
}

/// Providers known by their address domain (no network).
pub fn discover_known(email: &str) -> Option<Discovery> {
    let d = domain_of(email);
    Some(match d.as_str() {
        "gmail.com" | "googlemail.com" => imap(
            Some("Gmail"),
            ("imap.gmail.com", 993),
            ("smtp.gmail.com", 587),
            Some(gmail_hint()),
        ),
        "outlook.com" | "outlook.de" | "hotmail.com" | "hotmail.de" | "live.com" | "live.de"
        | "msn.com" => microsoft("Outlook.com"),
        _ if d.ends_with(".onmicrosoft.com") => microsoft("Microsoft 365"),
        "mailbox.org" => imap(
            Some("mailbox.org"),
            ("imap.mailbox.org", 993),
            ("smtp.mailbox.org", 587),
            None,
        ),
        "posteo.de" | "posteo.net" | "posteo.org" => {
            imap(Some("Posteo"), ("posteo.de", 993), ("posteo.de", 587), None)
        }
        "fastmail.com" | "fastmail.fm" => imap(
            Some("Fastmail"),
            ("imap.fastmail.com", 993),
            ("smtp.fastmail.com", 465),
            None,
        ),
        "gmx.de" | "gmx.net" | "gmx.at" | "gmx.ch" => imap(
            Some("GMX"),
            ("imap.gmx.net", 993),
            ("mail.gmx.net", 587),
            None,
        ),
        "web.de" => imap(
            Some("WEB.DE"),
            ("imap.web.de", 993),
            ("smtp.web.de", 587),
            None,
        ),
        "icloud.com" | "me.com" | "mac.com" => imap(
            Some("iCloud"),
            ("imap.mail.me.com", 993),
            ("smtp.mail.me.com", 587),
            Some(icloud_hint()),
        ),
        "t-online.de" => imap(
            Some("Telekom"),
            ("secureimap.t-online.de", 993),
            ("securesmtp.t-online.de", 465),
            None,
        ),
        _ => return None,
    })
}

/// Provider behind a company domain, from its MX hosts.
pub fn classify_mx(hosts: &[String]) -> Option<Discovery> {
    let any = |suffix: &str| hosts.iter().any(|h| h.ends_with(suffix));
    if any(".mail.protection.outlook.com") {
        return Some(microsoft("Microsoft 365"));
    }
    if any(".google.com") || any(".googlemail.com") {
        return Some(imap(
            Some("Google Workspace"),
            ("imap.gmail.com", 993),
            ("smtp.gmail.com", 587),
            Some(gmail_hint()),
        ));
    }
    if any("mailbox.org") {
        return discover_known("x@mailbox.org");
    }
    if any(".messagingengine.com") {
        return discover_known("x@fastmail.com");
    }
    if any(".mail.icloud.com") {
        return discover_known("x@icloud.com");
    }
    if any(".kundenserver.de") || any(".ionos.de") {
        return Some(imap(
            Some("IONOS"),
            ("imap.ionos.de", 993),
            ("smtp.ionos.de", 587),
            None,
        ));
    }
    if any(".rzone.de") || any(".strato.de") {
        return Some(imap(
            Some("STRATO"),
            ("imap.strato.de", 993),
            ("smtp.strato.de", 465),
            None,
        ));
    }
    None
}

/// Known provider, else MX, else SRV records, else `imap.<domain>` / `smtp.<domain>` (not
/// `confident`). Blocks for up to a few seconds on DNS: call it off the UI thread.
pub fn discover(email: &str) -> Discovery {
    if let Some(d) = discover_known(email) {
        return d;
    }
    let domain = domain_of(email);
    let guess = Discovery {
        kind: DiscoveredKind::Imap,
        provider: None,
        imap_host: format!("imap.{domain}"),
        imap_port: 993,
        smtp_host: format!("smtp.{domain}"),
        smtp_port: 587,
        app_password_hint: None,
        confident: false,
    };
    if domain.is_empty() || !domain.contains('.') {
        return guess;
    }
    let Some(resolver) = Resolver::system() else {
        return guess;
    };
    let mx: Vec<String> = resolver
        .query(&domain, QTYPE_MX)
        .into_iter()
        .filter_map(|r| match r {
            Record::Mx(h) => Some(h),
            _ => None,
        })
        .collect();
    if let Some(d) = classify_mx(&mx) {
        return d;
    }
    let srv = |name: String| {
        resolver
            .query(&name, QTYPE_SRV)
            .into_iter()
            .filter_map(|r| match r {
                // "." means "no such service here".
                Record::Srv { target, port, .. } if !target.is_empty() => Some((target, port)),
                _ => None,
            })
            .next()
    };
    let imap_srv = srv(format!("_imaps._tcp.{domain}"));
    let smtp_srv = srv(format!("_submissions._tcp.{domain}"))
        .or_else(|| srv(format!("_submission._tcp.{domain}")));
    match (imap_srv, smtp_srv) {
        (None, None) => guess,
        (i, s) => {
            let (imap_host, imap_port) = i.unwrap_or((guess.imap_host, 993));
            let (smtp_host, smtp_port) = s.unwrap_or((guess.smtp_host, 587));
            Discovery {
                imap_host,
                imap_port,
                smtp_host,
                smtp_port,
                confident: true,
                ..guess
            }
        }
    }
}

const QTYPE_MX: u16 = 15;
const QTYPE_SRV: u16 = 33;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Mx(String),
    Srv {
        target: String,
        port: u16,
        priority: u16,
    },
}

struct Resolver {
    servers: Vec<SocketAddr>,
}

impl Resolver {
    fn system() -> Option<Self> {
        let conf = std::fs::read_to_string("/etc/resolv.conf").ok()?;
        let servers: Vec<SocketAddr> = conf
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver"))
            .filter_map(|ip| ip.trim().split('%').next()?.parse::<IpAddr>().ok())
            .map(|ip| SocketAddr::new(ip, 53))
            .take(3)
            .collect();
        (!servers.is_empty()).then_some(Self { servers })
    }

    /// Answers of one type, best first (MX by preference, SRV by priority).
    fn query(&self, name: &str, qtype: u16) -> Vec<Record> {
        let id = (std::process::id() as u16) ^ (name.len() as u16).rotate_left(7) ^ qtype;
        let Some(packet) = build_query(id, name, qtype) else {
            return Vec::new();
        };
        for server in &self.servers {
            let bind = if server.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let Ok(sock) = UdpSocket::bind(bind) else {
                continue;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_millis(1500)));
            if sock.send_to(&packet, server).is_err() {
                continue;
            }
            let mut buf = [0u8; 1500];
            let Ok((n, _)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if let Some(mut records) = parse_response(&buf[..n], id, qtype) {
                records.sort_by_key(|r| match r {
                    Record::Mx(_) => 0,
                    Record::Srv { priority, .. } => *priority,
                });
                return records;
            }
        }
        Vec::new()
    }
}

fn build_query(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
    let mut p = Vec::with_capacity(64);
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0x01, 0x00]); // recursion desired
    p.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // 1 question
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&qtype.to_be_bytes());
    p.extend_from_slice(&[0, 1]); // class IN
    Some(p)
}

fn be16(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*buf.get(at)?, *buf.get(at + 1)?]))
}

/// Reads a (possibly compressed) name; returns it lowercased and the offset after it.
fn read_name(buf: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *buf.get(pos)? as usize;
        if len == 0 {
            return Some((
                labels.join(".").to_ascii_lowercase(),
                end.unwrap_or(pos + 1),
            ));
        }
        if len & 0xC0 == 0xC0 {
            let ptr = (be16(buf, pos)? & 0x3FFF) as usize;
            end.get_or_insert(pos + 2);
            pos = ptr;
            continue;
        }
        let label = buf.get(pos + 1..pos + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        pos += 1 + len;
    }
    None
}

fn parse_response(buf: &[u8], id: u16, qtype: u16) -> Option<Vec<Record>> {
    if be16(buf, 0)? != id || buf.get(2)? & 0x80 == 0 {
        return None;
    }
    // NXDOMAIN and friends: an answer, just an empty one.
    if buf.get(3)? & 0x0F != 0 {
        return Some(Vec::new());
    }
    let qd = be16(buf, 4)?;
    let an = be16(buf, 6)?;
    let mut pos = 12;
    for _ in 0..qd {
        pos = read_name(buf, pos)?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an {
        pos = read_name(buf, pos)?.1;
        let rtype = be16(buf, pos)?;
        let rdlen = be16(buf, pos + 8)? as usize;
        let rdata = pos + 10;
        if rdata + rdlen > buf.len() {
            return None;
        }
        if rtype == qtype {
            match qtype {
                QTYPE_MX => out.push(Record::Mx(read_name(buf, rdata + 2)?.0)),
                QTYPE_SRV => out.push(Record::Srv {
                    priority: be16(buf, rdata)?,
                    port: be16(buf, rdata + 4)?,
                    target: read_name(buf, rdata + 6)?.0,
                }),
                _ => {}
            }
        }
        pos = rdata + rdlen;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str) -> Vec<u8> {
        let mut v = Vec::new();
        for l in n.split('.') {
            v.push(l.len() as u8);
            v.extend_from_slice(l.as_bytes());
        }
        v.push(0);
        v
    }

    /// A response to `query` with the given answers (`(type, rdata)`), the owner name
    /// compressed to the question.
    fn response(query: &[u8], answers: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut r = query.to_vec();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = answers.len() as u8;
        for (t, rdata) in answers {
            r.extend_from_slice(&[0xC0, 12]);
            r.extend_from_slice(&t.to_be_bytes());
            r.extend_from_slice(&[0, 1, 0, 0, 0x0E, 0x10]);
            r.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            r.extend_from_slice(rdata);
        }
        r
    }

    #[test]
    fn parses_mx_and_srv_answers() {
        let q = build_query(7, "firma.example", QTYPE_MX).unwrap();
        let mut mx = vec![0, 10];
        mx.extend(name("firma-de.mail.protection.outlook.com"));
        let r = response(&q, &[(QTYPE_MX, mx)]);
        let recs = parse_response(&r, 7, QTYPE_MX).unwrap();
        assert_eq!(
            recs,
            vec![Record::Mx("firma-de.mail.protection.outlook.com".into())]
        );
        assert_eq!(
            classify_mx(&[String::from("firma-de.mail.protection.outlook.com")])
                .unwrap()
                .kind,
            DiscoveredKind::Microsoft365
        );
        // Wrong id: not our answer.
        assert!(parse_response(&r, 8, QTYPE_MX).is_none());

        let q = build_query(9, "_imaps._tcp.firma.example", QTYPE_SRV).unwrap();
        let mut srv = vec![0, 0, 0, 1, 0x03, 0xE1]; // priority 0, weight 1, port 993
        srv.extend(name("mail.firma.example"));
        let r = response(&q, &[(QTYPE_SRV, srv)]);
        assert_eq!(
            parse_response(&r, 9, QTYPE_SRV).unwrap(),
            vec![Record::Srv {
                target: "mail.firma.example".into(),
                port: 993,
                priority: 0
            }]
        );
    }

    #[test]
    fn known_providers_need_no_network() {
        let g = discover_known("Max@GMAIL.com").unwrap();
        assert_eq!(g.imap_host, "imap.gmail.com");
        assert!(g.app_password_hint.is_some());
        assert_eq!(
            discover_known("x@hotmail.de").unwrap().kind,
            DiscoveredKind::Microsoft365
        );
        assert!(discover_known("x@firma.example").is_none());
        assert!(build_query(1, "bad..name", QTYPE_MX).is_none());
    }
}
