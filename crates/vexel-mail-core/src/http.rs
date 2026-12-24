//! The HTTPS client for Microsoft Graph, its OAuth endpoints and CalDAV/CardDAV: one pooled
//! ureq agent over native-tls with the system's CA store.
//!
//! The agent returns HTTP error statuses as responses, so [`send`] can hand back the body of
//! a failure (Graph and OAuth explain errors there; throttling needs `Retry-After`).

use std::sync::OnceLock;
use std::time::Duration;

use serde::de::DeserializeOwned;
use ureq::http::{Method, Request};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};

pub(crate) type Response = ureq::http::Response<Body>;

/// The largest response body read into memory (Graph JSON with inline attachments, the
/// REPORT answer of a large address book).
const MAX_BODY: u64 = 256 * 1024 * 1024;

/// A request that failed: an HTTP error status (4xx/5xx) with its response, or no response.
#[derive(Debug)]
pub(crate) enum HttpError {
    Status(u16, Response),
    Transport(ureq::Error),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(code, _) => write!(f, "HTTP {code}"),
            Self::Transport(err) => err.fmt(f),
        }
    }
}

/// native-tls with the roots it loads from the system (not a built-in Mozilla list), so a
/// company CA installed on the machine is trusted as before.
pub fn tls_config() -> TlsConfig {
    TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build()
}

fn agent() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        Agent::config_builder()
            .tls_config(tls_config())
            .http_status_as_error(false)
            // PROPFIND and REPORT.
            .allow_non_standard_methods(true)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            // Whole bodies, not idle gaps: generous, for large attachments on slow links.
            .timeout_send_body(Some(Duration::from_secs(600)))
            .timeout_recv_body(Some(Duration::from_secs(600)))
            .user_agent("vexel-mail/0.1")
            .build()
            .new_agent()
    })
}

/// Sends `method url` with `headers` and `body` (`None`: no body at all; `Some(b"")`: an empty
/// one with `Content-Length: 0`). A 4xx/5xx answer is [`HttpError::Status`].
///
/// Redirects are followed the way the agent does it: without the `Authorization` header, and
/// as `GET` unless the answer was 307/308. Right for Graph and OAuth, which do not redirect;
/// DAV follows redirects itself ([`send_no_redirect`]).
pub(crate) fn send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<Response, HttpError> {
    send_with(method, url, headers, body, true)
}

/// [`send`] that hands a redirect (3xx) back as the response instead of following it, so the
/// caller decides where the request, its body and its credentials may go.
pub(crate) fn send_no_redirect(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<Response, HttpError> {
    send_with(method, url, headers, body, false)
}

fn send_with(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    follow_redirects: bool,
) -> Result<Response, HttpError> {
    let method = Method::from_bytes(method.as_bytes())
        .map_err(|e| HttpError::Transport(ureq::Error::Other(Box::new(e))))?;
    let mut req = Request::builder().method(method).uri(url);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    fn run<B: ureq::AsSendBody>(
        req: Request<B>,
        follow_redirects: bool,
    ) -> Result<Response, ureq::Error> {
        if follow_redirects {
            agent().run(req)
        } else {
            agent().run(agent().configure_request(req).max_redirects(0).build())
        }
    }
    let resp = match body {
        Some(body) => req.body(body).map(|r| run(r, follow_redirects)),
        None => req.body(()).map(|r| run(r, follow_redirects)),
    }
    .map_err(|e| HttpError::Transport(ureq::Error::Http(e)))?;
    match resp {
        Ok(r) if r.status().as_u16() >= 400 => Err(HttpError::Status(r.status().as_u16(), r)),
        Ok(r) => Ok(r),
        Err(err) => Err(HttpError::Transport(err)),
    }
}

/// `POST`s `form` as `application/x-www-form-urlencoded`.
pub(crate) fn post_form(url: &str, form: &[(&str, &str)]) -> Result<Response, HttpError> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    send(
        "POST",
        url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(body.as_bytes()),
    )
}

/// The value of header `name`, if it is text.
pub(crate) fn header<'a>(resp: &'a Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name)?.to_str().ok()
}

/// The body as text.
pub(crate) fn text(resp: Response) -> Result<String, ureq::Error> {
    resp.into_body()
        .into_with_config()
        .limit(MAX_BODY)
        .read_to_string()
}

/// The body as it is.
pub(crate) fn bytes(resp: Response) -> Result<Vec<u8>, ureq::Error> {
    resp.into_body()
        .into_with_config()
        .limit(MAX_BODY)
        .read_to_vec()
}

/// The body parsed as JSON.
pub(crate) fn json<T: DeserializeOwned>(resp: Response) -> Result<T, ureq::Error> {
    resp.into_body()
        .into_with_config()
        .limit(MAX_BODY)
        .read_json()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn the_agent_builds_with_native_tls() {
        assert_eq!(
            agent().config().tls_config().provider(),
            TlsProvider::NativeTls
        );
        assert!(agent().config().allow_non_standard_methods());
        assert!(!agent().config().http_status_as_error());
    }

    #[test]
    fn an_unreachable_host_is_a_transport_error() {
        // Port 9 on localhost: nothing listens, the connection is refused at once.
        let err = send("PROPFIND", "http://127.0.0.1:9/", &[("Depth", "0")], None).unwrap_err();
        assert!(matches!(err, HttpError::Transport(_)), "{err}");
    }

    /// Serves one connection per entry of `answers` on localhost and returns the base URL and
    /// the raw requests it got (head and body), in order.
    pub(crate) fn serve<S: Into<String> + Send + 'static>(
        answers: Vec<S>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        serve_with(|_| answers.into_iter().map(Into::into).collect())
    }

    /// [`serve`] for answers that name the server itself (a `nextLink`): `answers` gets
    /// the base URL.
    pub(crate) fn serve_with(
        answers: impl FnOnce(&str) -> Vec<String>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let answers = answers(&base);
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for answer in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                seen.push(head + &String::from_utf8(body).unwrap());
                let mut stream = stream;
                stream.write_all(answer.as_bytes()).unwrap();
            }
            seen
        });
        (base, handle)
    }

    /// A complete answer with status line `status`, the extra `headers` (each ending in
    /// `\r\n`) and `body`.
    pub(crate) fn answer(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn a_redirect_is_handed_back_when_asked_and_followed_without_credentials_otherwise() {
        let (base, server) = serve(vec![
            answer("301 Moved Permanently", "Location: /dav/\r\n", ""),
            answer("302 Found", "Location: /b\r\n", ""),
            answer("200 OK", "", "ok"),
        ]);
        let auth = [("Authorization", "Basic c2VjcmV0")];
        let resp =
            send_no_redirect("PROPFIND", &format!("{base}/a"), &auth, Some(b"<x/>")).unwrap();
        assert_eq!(resp.status().as_u16(), 301);
        assert_eq!(header(&resp, "Location"), Some("/dav/"));
        // The agent's own way: fine for Graph and OAuth, wrong for DAV.
        let resp = send("GET", &format!("{base}/a"), &auth, None).unwrap();
        assert_eq!(text(resp).unwrap(), "ok");
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].starts_with("GET /b "), "{}", seen[2]);
        assert!(!seen[2].to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn requests_carry_method_headers_and_body_and_failures_keep_theirs() {
        let (base, server) = serve(vec![
            "HTTP/1.1 207 Multi-Status\r\nContent-Length: 5\r\nETag: \"e1\"\r\nConnection: close\r\n\r\n<ok/>",
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"error\":\"x\"}",
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"a\":[1,2]}",
        ]);
        let resp = send(
            "PROPFIND",
            &format!("{base}/dav/"),
            &[("Depth", "1"), ("Content-Type", "application/xml")],
            Some(b"<propfind/>"),
        )
        .unwrap();
        assert_eq!(header(&resp, "etag"), Some("\"e1\""));
        assert_eq!(text(resp).unwrap(), "<ok/>");

        match send("POST", &format!("{base}/send"), &[], Some(b"")) {
            Err(HttpError::Status(429, r)) => {
                assert_eq!(header(&r, "Retry-After"), Some("3"));
                assert_eq!(text(r).unwrap(), "{\"error\":\"x\"}");
            }
            other => panic!("{other:?}"),
        }

        let v: serde_json::Value =
            json(post_form(&format!("{base}/token"), &[("a", "b c"), ("d", "&")]).unwrap())
                .unwrap();
        assert_eq!(v["a"][1], 2);

        let seen = server.join().unwrap();
        assert!(
            seen[0].starts_with("PROPFIND /dav/ HTTP/1.1\r\n"),
            "{}",
            seen[0]
        );
        assert!(seen[0].to_ascii_lowercase().contains("\r\ndepth: 1\r\n"));
        assert!(seen[0].ends_with("\r\n\r\n<propfind/>"));
        assert!(
            seen[1]
                .to_ascii_lowercase()
                .contains("\r\ncontent-length: 0\r\n"),
            "{}",
            seen[1]
        );
        let form = seen[2].to_ascii_lowercase();
        assert!(form.contains("content-type: application/x-www-form-urlencoded"));
        assert!(seen[2].ends_with("\r\n\r\na=b+c&d=%26"), "{}", seen[2]);
    }
}
