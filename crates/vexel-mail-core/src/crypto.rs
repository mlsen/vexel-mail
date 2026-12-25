//! OpenPGP (PGP/MIME, RFC 3156) and S/MIME (RFC 8551) through GnuPG: `gpg` and `gpgsm` do
//! all cryptography, keys and certificates live in the user's keyring, passphrases are asked
//! by gpg-agent's pinentry. Nothing here implements a cipher.
//!
//! - Incoming signatures are checked when a mail is synced (no secret key needed).
//! - Encrypted (and S/MIME opaque-signed) mails are opened on request; the plaintext stays
//!   in memory and in a private runtime directory, never in the cache or search index.
//! - Outgoing mails are signed and/or encrypted when they are built (`wrap_outgoing`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;

use crate::config::AccountConfig;
use crate::error::{CoreError, Result};
use crate::i18n::{t, tf};
use crate::mime::{parse_rfc822, sanitize_filename};
use crate::model::{Attachment, CryptoInfo, CryptoKind, Message, SignatureCheck, SignatureStatus};

const GPG_TIMEOUT: Duration = Duration::from_secs(20);
/// Decrypting may wait for the user to type a passphrase.
const GPG_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(180);

/// The account's crypto setup: `pgp`, `smime`, optionally `:<key id>` (default: the address).
pub fn account_crypto(cfg: &AccountConfig) -> Option<(CryptoKind, String)> {
    let raw = cfg.crypto.as_deref()?.trim();
    let (kind, key) = raw.split_once(':').unwrap_or((raw, ""));
    let kind = match kind.trim().to_ascii_lowercase().as_str() {
        "pgp" | "openpgp" | "gpg" => CryptoKind::Pgp,
        "smime" | "s/mime" | "x509" => CryptoKind::Smime,
        _ => return None,
    };
    let key = key.trim();
    Some((
        kind,
        if key.is_empty() {
            cfg.email.trim().to_string()
        } else {
            key.to_string()
        },
    ))
}

struct GpgOutput {
    ok: bool,
    stdout: Vec<u8>,
    /// `[GNUPG:]` status lines (without the prefix).
    status: Vec<String>,
    stderr: String,
}

/// Runs gpg/gpgsm with `--status-fd 2`, feeding `input` on stdin.
fn run_gpg(bin: &str, args: &[&str], input: &[u8], timeout: Duration) -> Result<GpgOutput> {
    let mut child = Command::new(bin)
        // The Nix wrapper's library path would break a distribution's gpg (glibc mismatch).
        .env_remove("LD_LIBRARY_PATH")
        .args(["--batch", "--no-tty", "--status-fd", "2"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            CoreError::Backend(if e.kind() == std::io::ErrorKind::NotFound {
                tf("mail.core.crypto.gpg_missing", &[("bin", bin)])
            } else {
                format!("{bin}: {e}")
            })
        })?;
    let mut stdin = child.stdin.take();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        if let Some(mut s) = stdin.take() {
            let _ = s.write_all(&input);
        }
    });
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = std::io::Read::read_to_end(s, &mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = std::io::Read::read_to_end(s, &mut buf);
        }
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let _ = writer.join();
    let stdout = out_reader.join().unwrap_or_default();
    let stderr_raw = err_reader.join().unwrap_or_default();
    let Some(status) = status else {
        return Err(CoreError::Backend(tf(
            "mail.core.crypto.gpg_no_answer",
            &[("bin", bin)],
        )));
    };
    let stderr_text = String::from_utf8_lossy(&stderr_raw);
    let mut status_lines = Vec::new();
    let mut messages = Vec::new();
    for line in stderr_text.lines() {
        match line.strip_prefix("[GNUPG:] ") {
            Some(st) => status_lines.push(st.to_string()),
            None if !line.trim().is_empty() => messages.push(line.trim().to_string()),
            None => {}
        }
    }
    Ok(GpgOutput {
        ok: status.success(),
        stdout,
        status: status_lines,
        stderr: messages.join("; "),
    })
}

fn kind_bin(kind: CryptoKind) -> &'static str {
    match kind {
        CryptoKind::Pgp => "gpg",
        CryptoKind::Smime => "gpgsm",
    }
}

/// Signature result from gpg/gpgsm status lines; `None` if no signature was looked at.
fn signature_from_status(status: &[String]) -> Option<SignatureCheck> {
    let mut result: Option<SignatureCheck> = None;
    let mut trusted = false;
    for line in status {
        let mut it = line.splitn(3, ' ');
        let kw = it.next().unwrap_or("");
        let _keyid = it.next();
        let rest = it.next().unwrap_or("").trim().to_string();
        let set = |status, signer: String| Some(SignatureCheck { status, signer });
        match kw {
            "GOODSIG" => result = set(SignatureStatus::ValidUntrusted, rest),
            "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" => {
                result = set(SignatureStatus::ValidUntrusted, rest);
            }
            "BADSIG" => {
                result = set(SignatureStatus::Invalid, rest);
            }
            "ERRSIG" if result.is_none() => {
                result = set(SignatureStatus::UnknownKey, String::new());
            }
            "TRUST_FULLY" | "TRUST_ULTIMATE" => trusted = true,
            _ => {}
        }
    }
    if let Some(r) = result.as_mut() {
        if r.status == SignatureStatus::ValidUntrusted
            && trusted
            && !status.iter().any(|l| {
                l.starts_with("EXPSIG") || l.starts_with("EXPKEYSIG") || l.starts_with("REVKEYSIG")
            })
        {
            r.status = SignatureStatus::Valid;
        }
    }
    result
}

// ---------------------------------------------------------------------------------------
// MIME helpers (exact bytes matter for signatures, so no full parser round trip)

struct Entity<'a> {
    headers: &'a [u8],
    body: &'a [u8],
}

fn split_entity(raw: &[u8]) -> Entity<'_> {
    let pos_crlf = find(raw, b"\r\n\r\n").map(|p| (p, 4));
    let pos_lf = find(raw, b"\n\n").map(|p| (p, 2));
    let split = match (pos_crlf, pos_lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    };
    match split {
        Some((p, n)) => Entity {
            headers: &raw[..p],
            body: &raw[p + n..],
        },
        None => Entity {
            headers: raw,
            body: &[],
        },
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Value of a header (unfolded), case-insensitive.
fn header_value(headers: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(headers);
    let mut current: Option<String> = None;
    let mut found = None;
    let finish = |cur: &Option<String>| -> Option<String> {
        let cur = cur.as_ref()?;
        let (n, v) = cur.split_once(':')?;
        n.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    };
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.starts_with([' ', '\t']) {
            if let Some(c) = current.as_mut() {
                c.push(' ');
                c.push_str(line.trim());
            }
            continue;
        }
        if let Some(v) = finish(&current) {
            found = Some(v);
            break;
        }
        current = Some(line.to_string());
    }
    found.or_else(|| finish(&current))
}

/// `type/subtype` (lowercase) and the parameters of a Content-Type value.
fn content_type(headers: &[u8]) -> (String, Vec<(String, String)>) {
    let Some(v) = header_value(headers, "Content-Type") else {
        return ("text/plain".into(), Vec::new());
    };
    let mut parts = split_params(&v).into_iter();
    let mime = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let params = parts
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            ))
        })
        .collect();
    (mime, params)
}

/// Splits at `;` outside quotes.
fn split_params(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in v.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ';' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// The raw parts (headers + body, exact bytes) of a multipart body.
fn multipart_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let delim = delim.as_bytes();
    // Delimiter positions at line starts.
    let mut starts = Vec::new();
    let mut i = 0;
    while let Some(off) = find(&body[i..], delim) {
        let at = i + off;
        if at == 0 || body[at - 1] == b'\n' {
            starts.push(at);
        }
        i = at + delim.len();
    }
    let mut parts = Vec::new();
    for w in starts.windows(2) {
        let (a, b) = (w[0], w[1]);
        // Content starts after the delimiter line …
        let Some(nl) = body[a..b].iter().position(|&c| c == b'\n') else {
            continue;
        };
        let start = a + nl + 1;
        // … and ends before the CRLF that precedes the next delimiter.
        let mut end = b;
        if end > start && body[end - 1] == b'\n' {
            end -= 1;
            if end > start && body[end - 1] == b'\r' {
                end -= 1;
            }
        }
        if body[a + delim.len()..].starts_with(b"--") {
            break; // closing delimiter
        }
        parts.push(&body[start..end.max(start)]);
    }
    parts
}

fn to_crlf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 40);
    let mut prev = 0u8;
    for &c in data {
        if c == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(c);
        prev = c;
    }
    out
}

/// Decoded body of an entity (base64 / quoted-printable / identity).
fn decoded_body(entity: &Entity<'_>) -> Vec<u8> {
    let cte = header_value(entity.headers, "Content-Transfer-Encoding")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match cte.as_str() {
        "base64" => {
            let clean: Vec<u8> = entity
                .body
                .iter()
                .copied()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            BASE64_STD.decode(clean).unwrap_or_default()
        }
        _ => entity.body.to_vec(),
    }
}

// ---------------------------------------------------------------------------------------
// Incoming

/// Crypto state of a raw mail (signatures are verified right away).
pub fn analyze_incoming(raw: &[u8]) -> Option<CryptoInfo> {
    let top = split_entity(raw);
    let (mime, params) = content_type(top.headers);
    match mime.as_str() {
        "multipart/signed" => {
            let protocol = param(&params, "protocol")
                .unwrap_or("")
                .to_ascii_lowercase();
            let kind = if protocol.contains("pgp") {
                CryptoKind::Pgp
            } else if protocol.contains("pkcs7") {
                CryptoKind::Smime
            } else {
                return None;
            };
            let signature = Some(verify_multipart_signed(kind, top.body, &params));
            Some(CryptoInfo {
                kind,
                wrapped: false,
                encrypted: false,
                signature,
            })
        }
        "multipart/encrypted"
            if param(&params, "protocol")
                .is_some_and(|p| p.eq_ignore_ascii_case("application/pgp-encrypted")) =>
        {
            Some(CryptoInfo {
                kind: CryptoKind::Pgp,
                wrapped: true,
                encrypted: true,
                signature: None,
            })
        }
        "application/pkcs7-mime" | "application/x-pkcs7-mime" => {
            let st = param(&params, "smime-type")
                .unwrap_or("")
                .to_ascii_lowercase();
            let encrypted = st != "signed-data";
            Some(CryptoInfo {
                kind: CryptoKind::Smime,
                wrapped: true,
                encrypted,
                signature: None,
            })
        }
        _ => {
            let text = String::from_utf8_lossy(top.body);
            text.contains("-----BEGIN PGP MESSAGE-----")
                .then_some(CryptoInfo {
                    kind: CryptoKind::Pgp,
                    wrapped: true,
                    encrypted: true,
                    signature: None,
                })
        }
    }
}

fn verify_multipart_signed(
    kind: CryptoKind,
    body: &[u8],
    params: &[(String, String)],
) -> SignatureCheck {
    let unchecked = SignatureCheck {
        status: SignatureStatus::Unchecked,
        signer: String::new(),
    };
    let Some(boundary) = param(params, "boundary") else {
        return unchecked;
    };
    let parts = multipart_parts(body, boundary);
    let (Some(signed), Some(sig_part)) = (parts.first(), parts.get(1)) else {
        return unchecked;
    };
    let sig = decoded_body(&split_entity(sig_part));
    match verify_detached(kind, &to_crlf(signed), &sig) {
        Ok(Some(check)) => check,
        Ok(None) => unchecked,
        Err(err) => {
            tracing::debug!(error = %err, "signature check failed");
            unchecked
        }
    }
}

fn private_dir(sub: &str) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("vexel-mail-crypto").join(sub);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| CoreError::Backend(format!("Krypto-Verzeichnis: {e}")))?;
    Ok(dir)
}

fn verify_detached(kind: CryptoKind, data: &[u8], sig: &[u8]) -> Result<Option<SignatureCheck>> {
    let dir = private_dir(&format!("verify-{}", uuid::Uuid::new_v4().simple()))?;
    let sig_path = dir.join("sig");
    let data_path = dir.join("data");
    let res = (|| {
        std::fs::write(&sig_path, sig)?;
        std::fs::write(&data_path, data)?;
        Ok::<_, std::io::Error>(())
    })()
    .map_err(|e| CoreError::Backend(e.to_string()))
    .and_then(|_| {
        let sig_s = sig_path.to_string_lossy().into_owned();
        let data_s = data_path.to_string_lossy().into_owned();
        run_gpg(
            kind_bin(kind),
            &["--verify", &sig_s, &data_s],
            b"",
            GPG_TIMEOUT,
        )
    });
    let _ = std::fs::remove_dir_all(&dir);
    Ok(signature_from_status(&res?.status))
}

/// Crypto state guessed from attachments, for mails whose raw MIME is not at hand
/// (Microsoft Graph shows S/MIME and PGP/MIME mails as `smime.p7m` / `encrypted.asc`).
pub fn crypto_hint_from_attachments(atts: &[Attachment]) -> Option<CryptoInfo> {
    let has = |f: &dyn Fn(&str, &str) -> bool| {
        atts.iter().any(|a| {
            f(
                &a.filename.to_ascii_lowercase(),
                &a.mime_type.to_ascii_lowercase(),
            )
        })
    };
    if has(&|f, m| f.ends_with(".p7m") || m.contains("pkcs7-mime")) {
        let signed_only = has(&|f, m| f.ends_with(".p7m") && m == "multipart/signed");
        return Some(CryptoInfo {
            kind: CryptoKind::Smime,
            wrapped: true,
            encrypted: !signed_only,
            signature: None,
        });
    }
    if has(&|f, m| m == "application/pgp-encrypted" || f == "encrypted.asc") {
        return Some(CryptoInfo {
            kind: CryptoKind::Pgp,
            wrapped: true,
            encrypted: true,
            signature: None,
        });
    }
    None
}

/// The opened content of an encrypted / opaque-signed mail.
pub struct OpenedMail {
    pub message: Message,
    pub crypto: CryptoInfo,
}

/// Decrypts (or unpacks) `msg` from its cached ciphertext attachment. Asks for the
/// passphrase through gpg-agent. The result's attachments live in a private runtime dir.
pub fn open_wrapped(msg: &Message) -> Result<OpenedMail> {
    let info = msg.crypto.clone().unwrap_or(CryptoInfo {
        kind: CryptoKind::Pgp,
        wrapped: true,
        encrypted: true,
        signature: None,
    });
    let is_cipher_att = |a: &Attachment| {
        let m = a.mime_type.to_ascii_lowercase();
        let f = a.filename.to_ascii_lowercase();
        match info.kind {
            CryptoKind::Smime => m.contains("pkcs7-mime") || f.ends_with(".p7m"),
            CryptoKind::Pgp => {
                f.ends_with(".asc") && !m.contains("pgp-signature")
                    || m == "application/octet-stream" && f.contains("encrypted")
            }
        }
    };
    let ciphertext = msg
        .attachments
        .iter()
        .filter(|a| is_cipher_att(a))
        .find_map(|a| std::fs::read(a.local_path.as_ref()?).ok());
    // Exchange hands out S/MIME *signed* mails as an `smime.p7m` holding the whole
    // multipart/signed entity.
    let mime_entity = ciphertext
        .as_deref()
        .is_some_and(|ct| content_type(split_entity(ct).headers).0 == "multipart/signed");
    let (inner, mut crypto) = match (info.kind, ciphertext) {
        (kind, Some(ct)) if mime_entity => (
            ct,
            CryptoInfo {
                kind,
                wrapped: true,
                encrypted: false,
                signature: None,
            },
        ),
        (CryptoKind::Pgp, Some(ct)) => pgp_decrypt(&ct)?,
        (CryptoKind::Smime, Some(ct)) => smime_open(&ct)?,
        (CryptoKind::Pgp, None) => {
            // Inline PGP in the text.
            let text = &msg.body_text;
            let start = text
                .find("-----BEGIN PGP MESSAGE-----")
                .ok_or_else(|| CoreError::Backend(t("mail.core.crypto.encrypted_part_missing")))?;
            let end = text[start..]
                .find("-----END PGP MESSAGE-----")
                .map(|e| start + e + "-----END PGP MESSAGE-----".len())
                .unwrap_or(text.len());
            let (plain, crypto) = pgp_decrypt(&text.as_bytes()[start..end])?;
            let mut m = msg.clone();
            let plain_text = String::from_utf8_lossy(&plain).into_owned();
            m.body_text = format!("{}{}{}", &text[..start], plain_text, &text[end..]);
            m.body_html = None;
            let mut crypto = crypto;
            crypto.wrapped = false;
            m.crypto = Some(crypto.clone());
            return Ok(OpenedMail { message: m, crypto });
        }
        (CryptoKind::Smime, None) => {
            return Err(CoreError::Backend(t("mail.core.crypto.smime_part_missing")))
        }
    };
    // Sign-then-encrypt: the decrypted entity may itself be multipart/signed.
    let mut content = inner;
    let ent = split_entity(&content);
    let (mime, params) = content_type(ent.headers);
    if mime == "multipart/signed" {
        let protocol = param(&params, "protocol")
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = if protocol.contains("pkcs7") {
            CryptoKind::Smime
        } else {
            CryptoKind::Pgp
        };
        crypto.signature = Some(verify_multipart_signed(kind, ent.body, &params));
        if let Some(first) = param(&params, "boundary")
            .map(|b| multipart_parts(ent.body, b))
            .and_then(|p| p.first().map(|f| f.to_vec()))
        {
            content = first;
        }
    } else if mime == "application/pkcs7-mime" || mime == "application/x-pkcs7-mime" {
        // S/MIME signed inside encrypted (opaque).
        let (inner2, c2) = smime_open(&decoded_body(&ent))?;
        crypto.signature = c2.signature.or(crypto.signature);
        content = inner2;
    }

    let parsed = parse_rfc822(&content);
    let dir = private_dir(&sanitize_filename(&msg.id))?;
    let mut m = msg.clone();
    m.body_text = parsed.body_text;
    m.body_html = parsed.body_html;
    // Protected subject (RFC 9788 / "Memory Hole"): placeholder outside, real one inside.
    let outer = m.subject.trim();
    if (matches!(outer, "..." | "…" | "" | "Encrypted Message")
        || crate::model::is_no_subject_label(outer))
        && !parsed.subject.trim().is_empty()
        && !crate::model::is_no_subject_label(&parsed.subject)
    {
        m.subject = parsed.subject;
    }
    m.attachments = parsed
        .attachments
        .into_iter()
        .enumerate()
        .map(|(idx, att)| {
            let target = dir.join(format!("{idx}-{}", sanitize_filename(&att.filename)));
            let local_path = write_private(&target, &att.data)
                .ok()
                .map(|_| target.to_string_lossy().into_owned());
            Attachment {
                id: format!("{}:dec:{idx}", msg.id),
                filename: att.filename,
                mime_type: att.mime_type,
                size_bytes: att.data.len() as u64,
                local_path,
            }
        })
        .collect();
    if m.invite.is_none() {
        m.invite = parsed.invite;
    }
    crypto.wrapped = false;
    m.crypto = Some(crypto.clone());
    Ok(OpenedMail { message: m, crypto })
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

fn pgp_decrypt(ciphertext: &[u8]) -> Result<(Vec<u8>, CryptoInfo)> {
    let out = run_gpg("gpg", &["--decrypt"], ciphertext, GPG_INTERACTIVE_TIMEOUT)?;
    if !out.status.iter().any(|l| l.starts_with("DECRYPTION_OKAY"))
        || !out.ok && out.stdout.is_empty()
    {
        return Err(CoreError::Backend(decrypt_error(&out)));
    }
    Ok((
        out.stdout,
        CryptoInfo {
            kind: CryptoKind::Pgp,
            wrapped: true,
            encrypted: true,
            signature: signature_from_status(&out.status),
        },
    ))
}

/// gpgsm: decrypt enveloped-data, else unpack signed-data.
fn smime_open(der: &[u8]) -> Result<(Vec<u8>, CryptoInfo)> {
    let dec = run_gpg("gpgsm", &["--decrypt"], der, GPG_INTERACTIVE_TIMEOUT)?;
    if dec.ok && !dec.stdout.is_empty() {
        return Ok((
            dec.stdout,
            CryptoInfo {
                kind: CryptoKind::Smime,
                wrapped: true,
                encrypted: true,
                signature: None,
            },
        ));
    }
    let ver = run_gpg("gpgsm", &["--verify", "--output", "-"], der, GPG_TIMEOUT)?;
    if !ver.stdout.is_empty() {
        return Ok((
            ver.stdout,
            CryptoInfo {
                kind: CryptoKind::Smime,
                wrapped: true,
                encrypted: false,
                signature: signature_from_status(&ver.status).or(Some(SignatureCheck {
                    status: SignatureStatus::Unchecked,
                    signer: String::new(),
                })),
            },
        ));
    }
    Err(CoreError::Backend(decrypt_error(&dec)))
}

fn decrypt_error(out: &GpgOutput) -> String {
    if out.status.iter().any(|l| l.starts_with("NO_SECKEY")) {
        t("mail.core.crypto.decrypt_no_key")
    } else if out
        .status
        .iter()
        .any(|l| l.starts_with("PINENTRY_LAUNCHED") || l.contains("Operation cancelled"))
        && !out.ok
    {
        t("mail.core.crypto.decrypt_cancelled")
    } else if out.stderr.is_empty() {
        t("mail.core.crypto.decrypt_failed")
    } else {
        tf(
            "mail.core.crypto.decrypt_failed_err",
            &[("err", &out.stderr)],
        )
    }
}

// ---------------------------------------------------------------------------------------
// Outgoing

/// How gpg/gpgsm are told whose key to use. They take a bare `bob@example.de` as a substring
/// search over all user IDs, so a key for `notbob@example.de` or `bob@example.de.evil.org`
/// in the keyring could be picked instead (and OpenPGP encrypts with `--trust-model always`).
/// `<addr>` is their syntax for an exact match on the mail address. Key ids, fingerprints
/// and anything already in a user-ID syntax stay as they are.
fn key_spec(who: &str) -> String {
    let who = who.trim();
    let bare_address = who.contains('@')
        && !who.starts_with(['@', '=', '*', '#', '&', '+', '.', '/'])
        && !who.contains(['<', '>'])
        && !who.contains(char::is_whitespace);
    if bare_address {
        format!("<{who}>")
    } else {
        who.to_string()
    }
}

/// Detached signature over `entity` (CRLF, exactly the bytes that go into the mail):
/// ASCII-armored for OpenPGP, DER for S/MIME.
pub fn sign_detached(kind: CryptoKind, key: &str, entity: &[u8]) -> Result<Vec<u8>> {
    let signer = key_spec(key);
    let args: Vec<&str> = match kind {
        CryptoKind::Pgp => vec![
            "--armor",
            "--detach-sign",
            "--digest-algo",
            "SHA256",
            "--local-user",
            &signer,
        ],
        CryptoKind::Smime => vec!["--detach-sign", "--local-user", &signer],
    };
    let out = run_gpg(kind_bin(kind), &args, entity, GPG_INTERACTIVE_TIMEOUT)?;
    if !out.ok || out.stdout.is_empty() {
        let err = if out.status.iter().any(|l| l.starts_with("INV_SGNR")) {
            tf("mail.core.crypto.no_secret_key", &[("key", key)])
        } else {
            out.stderr
        };
        return Err(CoreError::Backend(tf(
            "mail.core.crypto.sign_failed",
            &[("kind", kind.label()), ("err", &err)],
        )));
    }
    Ok(out.stdout)
}

/// Encrypts `entity` for `recipients` (+ `hidden` Bcc recipients, + the sender so the sent
/// copy stays readable). OpenPGP can sign in the same pass (`sign_key`).
pub fn encrypt(
    kind: CryptoKind,
    entity: &[u8],
    recipients: &[String],
    hidden: &[String],
    self_key: &str,
    sign_key: Option<&str>,
) -> Result<Vec<u8>> {
    let mut args: Vec<String> = Vec::new();
    match kind {
        CryptoKind::Pgp => {
            // Like mutt/neomutt's defaults: the user chose to write to these addresses; a key
            // that is not certified is still the best available.
            args.extend(["--armor", "--trust-model", "always", "--encrypt"].map(String::from));
            if let Some(k) = sign_key {
                args.extend(["--sign".into(), "--digest-algo".into(), "SHA256".into()]);
                args.extend(["--local-user".into(), key_spec(k)]);
            }
            for r in recipients {
                args.extend(["--recipient".into(), key_spec(r)]);
            }
            for r in hidden {
                args.extend(["--hidden-recipient".into(), key_spec(r)]);
            }
            args.extend(["--recipient".into(), key_spec(self_key)]);
        }
        CryptoKind::Smime => {
            args.push("--encrypt".into());
            for r in recipients.iter().chain(hidden) {
                args.extend(["--recipient".into(), key_spec(r)]);
            }
            args.extend(["--recipient".into(), key_spec(self_key)]);
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_gpg(kind_bin(kind), &refs, entity, GPG_INTERACTIVE_TIMEOUT)?;
    if !out.ok || out.stdout.is_empty() {
        let missing: Vec<String> = out
            .status
            .iter()
            .filter_map(|l| l.strip_prefix("INV_RECP "))
            .filter_map(|l| l.split_once(' '))
            .map(|(_, who)| who.trim_matches(['<', '>']).to_string())
            .collect();
        return Err(CoreError::Backend(if missing.is_empty() {
            tf(
                "mail.core.crypto.encrypt_failed",
                &[("kind", kind.label()), ("err", &out.stderr)],
            )
        } else {
            let who = missing.join(", ");
            match kind {
                CryptoKind::Pgp => tf("mail.core.crypto.no_pgp_key_for", &[("who", &who)]),
                CryptoKind::Smime => tf("mail.core.crypto.no_smime_cert_for", &[("who", &who)]),
            }
        }));
    }
    Ok(out.stdout)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::imap_backend::{build_mime_message, MimePurpose};

    #[test]
    fn multipart_parts_keep_exact_bytes() {
        let body = b"preamble\r\n--b1\r\nContent-Type: text/plain\r\n\r\nHallo\r\n--b1\r\nContent-Type: application/pgp-signature\r\n\r\nSIG\r\n--b1--\r\n";
        let parts = multipart_parts(body, "b1");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], b"Content-Type: text/plain\r\n\r\nHallo");
        let sig = split_entity(parts[1]);
        assert_eq!(sig.body, b"SIG");
        let (mime, params) = content_type(
            b"Subject: x\r\nContent-Type: multipart/signed; micalg=pgp-sha256;\r\n protocol=\"application/pgp-signature\"; boundary=\"b1\"",
        );
        assert_eq!(mime, "multipart/signed");
        assert_eq!(param(&params, "boundary"), Some("b1"));
        assert_eq!(
            param(&params, "protocol"),
            Some("application/pgp-signature")
        );
    }

    #[test]
    fn status_lines_map_to_signature_states() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let good =
            signature_from_status(&s(&["GOODSIG ABC Anna <a@x.de>", "TRUST_ULTIMATE 0 pgp"]))
                .unwrap();
        assert_eq!(good.status, SignatureStatus::Valid);
        assert_eq!(good.signer, "Anna <a@x.de>");
        let untrusted =
            signature_from_status(&s(&["GOODSIG ABC Anna <a@x.de>", "TRUST_UNDEFINED 0 pgp"]))
                .unwrap();
        assert_eq!(untrusted.status, SignatureStatus::ValidUntrusted);
        let bad = signature_from_status(&s(&["BADSIG ABC Anna"])).unwrap();
        assert_eq!(bad.status, SignatureStatus::Invalid);
        let unknown =
            signature_from_status(&s(&["ERRSIG ABC 1 8 00 123 9", "NO_PUBKEY ABC"])).unwrap();
        assert_eq!(unknown.status, SignatureStatus::UnknownKey);
        assert!(signature_from_status(&s(&["NEWSIG"])).is_none());
    }

    fn sh(home: &Path, cmd: &str, args: &[&str], stdin: &[u8]) -> (bool, String) {
        let mut child = Command::new(cmd)
            .args(args)
            .env_remove("LD_LIBRARY_PATH")
            .env("GNUPGHOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    }

    /// Turns a built mail back into what a sync would store, then opens it like the reader.
    fn receive(raw: &[u8], dir: &Path) -> Message {
        let parsed = parse_rfc822(raw);
        let attachments = parsed
            .attachments
            .into_iter()
            .enumerate()
            .map(|(i, a)| {
                let p = dir.join(format!("{i}-{}", a.filename));
                std::fs::write(&p, &a.data).unwrap();
                Attachment {
                    id: format!("t:{i}"),
                    filename: a.filename,
                    mime_type: a.mime_type,
                    size_bytes: a.data.len() as u64,
                    local_path: Some(p.display().to_string()),
                }
            })
            .collect();
        Message {
            id: "acc:INBOX:1".into(),
            account_id: "acc".into(),
            account_protocol: crate::model::ProtocolKind::Imap,
            folder_id: "f".into(),
            folder_role: crate::model::FolderRole::Inbox,
            remote_uid: "1".into(),
            sender_name: parsed.sender_name,
            sender_email: parsed.sender_email,
            recipients: parsed.recipients,
            subject: parsed.subject,
            snippet: parsed.snippet,
            body_text: parsed.body_text,
            body_html: parsed.body_html,
            received_at: parsed.received_at,
            unread: true,
            flagged: false,
            attachments,
            invite: None,
            reply_to: vec![],
            crypto: analyze_incoming(raw),
            list_unsubscribe: parsed.list_unsubscribe,
            raw_headers: parsed.raw_headers,
        }
    }

    /// Full round trip through real GnuPG in a throwaway keyring (skipped without gpg/gpgsm):
    /// build signed/encrypted mails, check the signature and decrypt them again.
    #[test]
    fn gnupg_round_trip() {
        let works = |bin: &str| {
            Command::new(bin)
                .arg("--version")
                .env_remove("LD_LIBRARY_PATH")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !works("gpg") || !works("gpgsm") {
            return;
        }
        let home = PathBuf::from(format!(
            "/tmp/vxg-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&home).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // Everything below runs gpg with this keyring (this is the only test touching it).
        std::env::set_var("GNUPGHOME", &home);
        let gen = |uid: &str| {
            let (ok, out) = sh(
                &home,
                "gpg",
                &[
                    "--batch",
                    "--pinentry-mode",
                    "loopback",
                    "--passphrase",
                    "",
                    "--quick-gen-key",
                    uid,
                    "rsa2048",
                    "sign,encrypt",
                    "never",
                ],
                b"",
            );
            assert!(ok, "{out}");
        };
        gen("Alice <alice@example.de>");
        gen("Bob <bob@example.de>");
        let (_, list) = sh(
            &home,
            "gpg",
            &["--with-keygrip", "-K", "alice@example.de"],
            b"",
        );
        let grip = list
            .lines()
            .find_map(|l| l.trim().strip_prefix("Keygrip = "))
            .expect("keygrip")
            .to_string();
        let params = format!("Key-Type: RSA\nKey-Grip: {grip}\nKey-Usage: sign, encrypt\nSerial: random\nName-DN: CN=Alice Test,O=Vexel\nName-Email: alice@example.de\n");
        std::fs::write(home.join("p"), params).unwrap();
        let (ok, cert) = sh(
            &home,
            "gpgsm",
            &[
                "--batch",
                "--armor",
                "--gen-key",
                home.join("p").to_str().unwrap(),
            ],
            b"",
        );
        assert!(ok, "{cert}");
        let pem: String = cert
            .lines()
            .skip_while(|l| !l.starts_with("-----BEGIN"))
            .take_while(|l| !l.starts_with("gpgsm:"))
            .map(|l| format!("{l}\n"))
            .collect();
        let (ok, out) = sh(&home, "gpgsm", &["--batch", "--import"], pem.as_bytes());
        assert!(ok, "{out}");
        // Trust the self-signed test root.
        let (_, list) = sh(&home, "gpgsm", &["--with-colons", "-K"], b"");
        let fpr = list
            .lines()
            .find_map(|l| l.strip_prefix("fpr:"))
            .and_then(|l| l.split(':').find(|f| f.len() == 40))
            .expect("fingerprint")
            .to_string();
        std::fs::write(home.join("trustlist.txt"), format!("{fpr} S relax\n")).unwrap();
        std::fs::write(home.join("gpgsm.conf"), "disable-crl-checks\n").unwrap();

        let dir = home.join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg =
            AccountConfig::new_imap("acc", "Alice", "alice@example.de", "i", 993, "s", 465);
        let draft = |to: &str, sign: bool, encrypt: bool| crate::model::OutgoingDraft {
            to: vec![to.into()],
            subject: "Geheim".into(),
            body_text: "Streng vertraulich: **42** äöü".into(),
            sign,
            encrypt,
            ..Default::default()
        };
        let build = |cfg: &AccountConfig, d| {
            build_mime_message(cfg, &d, None, MimePurpose::Smtp)
                .unwrap()
                .formatted()
        };

        // OpenPGP
        cfg.crypto = Some("pgp".into());
        let signed = build(&cfg, draft("bob@example.de", true, false));
        let info = analyze_incoming(&signed).expect("signed");
        assert_eq!(
            info.signature.as_ref().unwrap().status,
            SignatureStatus::Valid,
            "{info:?}"
        );
        assert!(info.signature.unwrap().signer.contains("alice@example.de"));
        // A changed byte breaks it.
        let tampered = String::from_utf8_lossy(&signed).replacen("Streng", "Strong", 1);
        let tampered = analyze_incoming(tampered.as_bytes()).unwrap();
        assert_ne!(tampered.signature.unwrap().status, SignatureStatus::Valid);

        let enc = build(&cfg, draft("bob@example.de", true, true));
        assert!(!String::from_utf8_lossy(&enc).contains("vertraulich"));
        let msg = receive(&enc, &dir);
        assert!(msg.crypto.as_ref().unwrap().encrypted);
        let opened = open_wrapped(&msg).expect("pgp decrypt");
        assert!(
            opened.message.body_text.contains("Streng vertraulich"),
            "{}",
            opened.message.body_text
        );
        assert_eq!(
            opened.crypto.signature.unwrap().status,
            SignatureStatus::Valid
        );
        let missing = build_err(&cfg, draft("nobody@example.de", false, true));
        assert!(missing.contains("nobody@example.de"), "{missing}");
        assert!(!missing.contains('<'), "{missing}");
        // Part of Bob's address is not Bob: no key, instead of his key by substring.
        let partial = build_err(&cfg, draft("ob@example.de", false, true));
        assert!(partial.contains("ob@example.de"), "{partial}");

        // S/MIME (self as recipient: only Alice has a certificate)
        cfg.crypto = Some("smime".into());
        let signed = build(&cfg, draft("alice@example.de", true, false));
        let info = analyze_incoming(&signed).expect("smime signed");
        let st = info.signature.unwrap().status;
        assert!(
            matches!(st, SignatureStatus::Valid | SignatureStatus::ValidUntrusted),
            "{st:?}"
        );
        let enc = build(&cfg, draft("alice@example.de", true, true));
        let msg = receive(&enc, &dir);
        assert_eq!(msg.crypto.as_ref().unwrap().kind, CryptoKind::Smime);
        let opened = open_wrapped(&msg).expect("smime decrypt");
        assert!(opened.message.body_text.contains("Streng vertraulich"));
        assert!(opened.crypto.signature.is_some());

        let _ = Command::new("gpgconf")
            .args(["--kill", "all"])
            .env_remove("LD_LIBRARY_PATH")
            .env("GNUPGHOME", &home)
            .output();
        let _ = std::fs::remove_dir_all(&home);
    }

    fn build_err(cfg: &AccountConfig, d: crate::model::OutgoingDraft) -> String {
        match build_mime_message(cfg, &d, None, MimePurpose::Smtp) {
            Ok(_) => String::new(),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn addresses_select_keys_by_exact_match() {
        assert_eq!(key_spec(" bob@example.de "), "<bob@example.de>");
        // Key ids, fingerprints and explicit user-ID syntax are the user's choice.
        for own in [
            "0xABCD1234",
            "D8692123C4065DEA5E0F3AB5249B39D24F25E3B6",
            "<bob@example.de>",
            "=Bob <bob@example.de>",
            "Bob <bob@example.de>",
            "@example.de",
        ] {
            assert_eq!(key_spec(own), own);
        }
    }

    #[test]
    fn account_crypto_setting_parses() {
        let mut cfg = AccountConfig::new_imap("a", "A", "a@x.de", "i", 993, "s", 465);
        assert!(account_crypto(&cfg).is_none());
        cfg.crypto = Some("pgp".into());
        assert_eq!(
            account_crypto(&cfg),
            Some((CryptoKind::Pgp, "a@x.de".into()))
        );
        cfg.crypto = Some("smime:0xABCD".into());
        assert_eq!(
            account_crypto(&cfg),
            Some((CryptoKind::Smime, "0xABCD".into()))
        );
    }
}
