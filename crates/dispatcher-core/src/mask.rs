//! Masking secret values in what a server sends back and in our own
//! messages (ARCHITECTURE.md §5, "Secret masking").
//!
//! A server may echo a credential it received: an `/echo` endpoint, a debug
//! page, an error that quotes the `Authorization` header. [`SecretMasker`]
//! holds every value resolved from a secret source during one send (keychain
//! or `DISPATCHER_SECRET_*` secrets, secret-looking synced browser cookies, a
//! page `Authorization` an in-page transport borrowed) and replaces them with
//! `••••` in the response before it is stored ([`MaskedResponse`]), so every
//! consumer (`response.get`, jobs, MCP, the CLI, the app) sees the masked
//! form.
//!
//! - Each value is matched raw, percent-encoded (upper- and lowercase hex),
//!   form-encoded, JSON-escaped, HTML-escaped and base64-encoded (standard
//!   and URL-safe, with and without padding). The token of a `Basic`
//!   `Authorization` header whose credentials contain a secret is masked as
//!   well.
//! - Matching is one Aho-Corasick pass; overlapping matches are merged into
//!   one span, so overlapping secrets leave no fragment.
//! - Secrets shorter than [`MIN_MASKED_LEN`] characters are masked only in
//!   headers with a sensitive name (`Authorization`, `Set-Cookie`, ...):
//!   short strings occur by chance and would mangle bodies. Cookie values
//!   are masked only when they look secret ([`looks_secret`]), so `theme=dark`
//!   or `lang=english` don't mangle pages.
//! - Not caught: transformed secrets (hashes, signatures, case changes,
//!   UTF-16, a base64 run that starts mid-value).

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use aho_corasick::{AhoCorasick, MatchKind};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::action::{REDACTED, is_sensitive_key};
use crate::transport::{Header, PreparedRequest, TransportResponse};

/// Secret values shorter than this many characters are masked in responses
/// only in sensitive headers.
pub const MIN_MASKED_LEN: usize = 6;

/// Shorter secrets are not masked in responses at all.
pub const MIN_HEADER_MASKED_LEN: usize = 3;

/// A cookie value this long always counts as secret ([`looks_secret`]).
pub const MIN_SECRET_COOKIE_LEN: usize = 16;

/// Bodies at least this big are masked on a thread of their own, off the
/// async executor.
const OFF_THREAD_BYTES: usize = 1024 * 1024;

/// RFC 3986 unreserved characters stay as they are; everything else is
/// percent-encoded (what `prepare` does to query values).
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The sensitive strings of one send. `Debug` shows only how many there are.
#[derive(Clone, Default)]
pub struct SecretMasker {
    /// Every encoding of every masked value, sorted and deduplicated.
    needles: Vec<String>,
    /// Secrets too short for bodies: masked raw in sensitive headers only.
    short: Vec<String>,
    /// One automaton over `needles`; `None` when there are none (or, in
    /// theory, when building failed: then masking scans per needle).
    matcher: Option<AhoCorasick>,
}

impl PartialEq for SecretMasker {
    fn eq(&self, other: &Self) -> bool {
        self.needles == other.needles && self.short == other.short
    }
}

impl Eq for SecretMasker {}

impl fmt::Debug for SecretMasker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretMasker")
            .field("needles", &self.needles.len())
            .field("short", &self.short.len())
            .finish()
    }
}

/// Whether a synced cookie value looks like a credential: at least
/// [`MIN_SECRET_COOKIE_LEN`] characters, or at least 8 with both letters and
/// digits. `accepted`, `english` or `dark-mode` don't; session ids do.
pub fn looks_secret(value: &str) -> bool {
    let len = value.chars().count();
    len >= MIN_SECRET_COOKIE_LEN
        || (len >= 8
            && value.chars().any(|c| c.is_ascii_digit())
            && value.chars().any(char::is_alphabetic))
}

impl SecretMasker {
    /// A masker for secret `values` and their common encodings.
    pub fn new<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::default().with_secrets(values)
    }

    /// This masker plus secret `values` (keychain or env secrets, borrowed
    /// credentials): matched everywhere from [`MIN_MASKED_LEN`] characters,
    /// in sensitive headers from [`MIN_HEADER_MASKED_LEN`].
    pub fn with_secrets<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for value in values {
            let value = value.as_ref();
            let len = value.chars().count();
            if len >= MIN_MASKED_LEN {
                self.needles.extend(encodings(value));
            } else if len >= MIN_HEADER_MASKED_LEN {
                self.short.push(value.to_owned());
            }
        }
        self.rebuild()
    }

    /// This masker plus synced cookie `values`, keeping only those that
    /// [look secret](looks_secret).
    pub fn with_cookies<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for value in values {
            let value = value.as_ref();
            if looks_secret(value) {
                self.needles.extend(encodings(value));
            }
        }
        self.rebuild()
    }

    /// A masker for everything secret in `request`: its `secret_values`,
    /// and the token of a `Basic` `Authorization` header whose decoded
    /// credentials contain one of them.
    pub fn for_request(request: &PreparedRequest) -> Self {
        Self::for_send(request, &[])
    }

    /// [`for_request`](Self::for_request) for a send whose `secret_values`
    /// include synced browser cookies: those in `cookie_values` are kept only
    /// when they look secret.
    pub fn for_send(request: &PreparedRequest, cookie_values: &[String]) -> Self {
        let cookies: HashSet<&str> = cookie_values.iter().map(String::as_str).collect();
        let all: Vec<&str> = request
            .secret_values
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        let secrets = all.iter().copied().filter(|s| !cookies.contains(s));
        let basic: Vec<&str> = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("authorization"))
            .filter_map(|h| basic_token(&h.value))
            .filter(|token| {
                STANDARD
                    .decode(token)
                    .ok()
                    .map(|raw| String::from_utf8_lossy(&raw).into_owned())
                    .is_some_and(|creds| all.iter().any(|s| creds.contains(s)))
            })
            .collect();
        Self::default()
            .with_secrets(secrets.chain(basic))
            .with_cookies(cookie_values)
    }

    fn rebuild(mut self) -> Self {
        self.needles.retain(|n| !n.is_empty());
        self.needles.sort();
        self.needles.dedup();
        self.short.sort();
        self.short.dedup();
        self.matcher = if self.needles.is_empty() {
            None
        } else {
            AhoCorasick::builder()
                .match_kind(MatchKind::Standard)
                .build(&self.needles)
                .ok()
        };
        self
    }

    /// Whether there is nothing to mask.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty() && self.short.is_empty()
    }

    /// `text` with every secret replaced by `••••`.
    pub fn mask_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match self.mask_bytes(text.as_bytes()) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            // Needles are UTF-8 and so is `text`, so every match (and every
            // merged span) starts and ends on a character boundary.
            Cow::Owned(bytes) => Cow::Owned(
                String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            ),
        }
    }

    /// `bytes` with every secret replaced by `••••`, byte for byte (no
    /// decoding, so the bytes around a match are kept exactly). Overlapping
    /// matches become one `••••`.
    pub fn mask_bytes<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        if self.needles.is_empty() {
            return Cow::Borrowed(bytes);
        }
        let mut spans: Vec<(usize, usize)> = match &self.matcher {
            Some(matcher) => matcher
                .find_overlapping_iter(bytes)
                .map(|m| (m.start(), m.end()))
                .collect(),
            None => self
                .needles
                .iter()
                .flat_map(|n| find_all(bytes, n.as_bytes()))
                .collect(),
        };
        if spans.is_empty() {
            return Cow::Borrowed(bytes);
        }
        spans.sort_unstable();
        let mut out = Vec::with_capacity(bytes.len());
        let mut copied = 0;
        let mut iter = spans.into_iter().peekable();
        while let Some((start, mut end)) = iter.next() {
            while let Some(&(next_start, next_end)) = iter.peek() {
                if next_start >= end {
                    break;
                }
                end = end.max(next_end);
                iter.next();
            }
            out.extend_from_slice(bytes.get(copied..start).unwrap_or_default());
            out.extend_from_slice(REDACTED.as_bytes());
            copied = end;
        }
        out.extend_from_slice(bytes.get(copied..).unwrap_or_default());
        Cow::Owned(out)
    }

    /// Masks every header value (and, in headers with a sensitive name,
    /// short secrets too); returns whether anything changed.
    pub fn mask_headers(&self, headers: &mut [Header]) -> bool {
        let mut changed = false;
        for header in headers {
            changed |= mask_string(self, &mut header.value);
            if !self.short.is_empty() && is_sensitive_key(&header.name) {
                for short in &self.short {
                    if header.value.contains(short.as_str()) {
                        header.value = header.value.replace(short.as_str(), REDACTED);
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// Masks `response` in place: its URLs, redirect hops, headers and body.
    /// A body (text or binary) is only rewritten where a secret occurs;
    /// every other byte is kept. Returns whether anything changed.
    pub fn mask_response(&self, response: &mut TransportResponse) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut changed = mask_string(self, &mut response.url);
        for hop in &mut response.redirects {
            changed |= mask_string(self, &mut hop.url);
            changed |= mask_string(self, &mut hop.location);
        }
        changed |= self.mask_headers(&mut response.headers);
        if let Cow::Owned(body) = self.mask_bytes(&response.body) {
            response.body = bytes::Bytes::from(body);
            changed = true;
        }
        changed
    }
}

/// Every encoding of `value` a server is likely to echo.
fn encodings(value: &str) -> Vec<String> {
    let mut out = vec![value.to_owned()];
    for set in [COMPONENT, NON_ALPHANUMERIC] {
        let encoded = utf8_percent_encode(value, set).to_string();
        out.push(lowercase_hex(&encoded));
        out.push(encoded);
    }
    let form: String = form_urlencoded::byte_serialize(value.as_bytes()).collect();
    out.push(lowercase_hex(&form));
    out.push(form);
    if let Ok(json) = serde_json::to_string(value)
        && let Some(inner) = json.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
    {
        out.push(inner.replace('/', "\\/"));
        out.push(inner.to_owned());
    }
    let html = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    out.push(html.replace('\'', "&#39;"));
    out.push(html.replace('\'', "&#x27;"));
    for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
        out.push(engine.encode(value));
    }
    out
}

/// `%2F` → `%2f`: some servers re-encode with lowercase hex.
fn lowercase_hex(encoded: &str) -> String {
    let mut out = String::with_capacity(encoded.len());
    let mut hex_left = 0;
    for c in encoded.chars() {
        if hex_left > 0 {
            out.push(c.to_ascii_lowercase());
            hex_left -= 1;
        } else {
            if c == '%' {
                hex_left = 2;
            }
            out.push(c);
        }
    }
    out
}

fn mask_string(masker: &SecretMasker, value: &mut String) -> bool {
    match masker.mask_str(value) {
        Cow::Owned(masked) => {
            *value = masked;
            true
        }
        Cow::Borrowed(_) => false,
    }
}

/// The token of `Basic <token>`, if `value` is one.
fn basic_token(value: &str) -> Option<&str> {
    let (scheme, token) = value.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("basic") && !token.is_empty()).then_some(token)
}

/// Every (start, end) of `needle` in `hay`, overlapping ones included.
fn find_all(hay: &[u8], needle: &[u8]) -> Vec<(usize, usize)> {
    if needle.is_empty() || needle.len() > hay.len() {
        return Vec::new();
    }
    hay.windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| (i, i + needle.len()))
        .collect()
}

/// `text` with secret values masked, for messages and URLs we build
/// ourselves (errors, the output URL): every non-empty value raw, whatever
/// its length, plus the encodings of those long enough
/// ([`SecretMasker::new`]). HTTP clients' error messages quote the
/// percent-encoded URL, hence the encodings.
pub fn redact_message(secret_values: &[String], text: &str) -> String {
    let masker = SecretMasker::new(secret_values);
    let mut out = masker.mask_str(text).into_owned();
    let mut raw: Vec<&str> = secret_values
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    raw.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in raw {
        if out.contains(secret) {
            out = out.replace(secret, REDACTED);
        }
    }
    out
}

/// A response as stored: `http` with every secret masked, plus the original
/// when masking changed it, for the user's reveal only. `Debug` never shows
/// the original.
#[derive(Clone, PartialEq)]
pub struct MaskedResponse {
    http: TransportResponse,
    unmasked: Option<Arc<TransportResponse>>,
}

impl fmt::Debug for MaskedResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaskedResponse")
            .field("http", &self.http)
            .field("masked", &self.masked())
            .finish_non_exhaustive()
    }
}

impl MaskedResponse {
    /// A response that holds no secrets.
    pub fn plain(mut response: TransportResponse) -> Self {
        response.secret_values.clear();
        Self {
            http: response,
            unmasked: None,
        }
    }

    /// Masks `response` with `masker` plus the secrets its transport
    /// reported ([`TransportResponse::secret_values`]).
    pub fn new(masker: &SecretMasker, mut response: TransportResponse) -> Self {
        let extra = std::mem::take(&mut response.secret_values);
        let extended;
        let masker = if extra.is_empty() {
            masker
        } else {
            extended = masker
                .clone()
                .with_secrets(extra.iter().map(|s| s.expose()));
            &extended
        };
        let mut http = response.clone();
        let changed = masker.mask_response(&mut http);
        Self {
            http,
            unmasked: changed.then(|| Arc::new(response)),
        }
    }

    /// [`new`](Self::new), on a thread of its own for big bodies so a
    /// multi-megabyte scan never blocks the async executor (core has no
    /// runtime of its own, hence a plain thread). `None` if that thread
    /// panicked.
    pub async fn new_off_thread(masker: SecretMasker, response: TransportResponse) -> Option<Self> {
        if response.body.len() < OFF_THREAD_BYTES {
            return Some(Self::new(&masker, response));
        }
        let (tx, rx) = futures::channel::oneshot::channel();
        let job = Arc::new(Mutex::new(Some((masker, response))));
        let theirs = Arc::clone(&job);
        let spawned = std::thread::Builder::new()
            .name("dispatcher-mask".into())
            .spawn(move || {
                let taken = theirs.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some((masker, response)) = taken {
                    let _ = tx.send(Self::new(&masker, response));
                }
            });
        if spawned.is_err() {
            // No thread to be had: mask here rather than not at all.
            let taken = job.lock().unwrap_or_else(PoisonError::into_inner).take();
            return taken.map(|(masker, response)| Self::new(&masker, response));
        }
        rx.await.ok()
    }

    /// The masked response.
    pub fn http(&self) -> &TransportResponse {
        &self.http
    }

    /// Whether masking replaced anything.
    pub fn masked(&self) -> bool {
        self.unmasked.is_some()
    }

    /// The masked response and, when masking changed it, the original.
    pub fn into_parts(self) -> (TransportResponse, Option<Arc<TransportResponse>>) {
        (self.http, self.unmasked)
    }

    /// The response as received (the masked one when nothing was masked).
    pub fn revealed(&self) -> &TransportResponse {
        self.unmasked.as_deref().unwrap_or(&self.http)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Method, SendMode};
    use crate::transport::{PreparedBody, Timing};

    fn request(headers: Vec<Header>, secrets: &[&str]) -> PreparedRequest {
        PreparedRequest {
            method: Method::get(),
            url: "http://x/".into(),
            headers,
            body: PreparedBody::None,
            timeout_ms: None,
            follow_redirects: true,
            trace: false,
            mode: SendMode::Direct,
            profile: None,
            secret_values: secrets.iter().map(|s| (*s).to_owned()).collect(),
            redirect_guard: None,
            network: Default::default(),
        }
    }

    fn response(body: &'static [u8], secrets: Vec<crate::Secret>) -> TransportResponse {
        TransportResponse {
            status: 200,
            http_version: "HTTP/1.1".into(),
            url: "http://x/".into(),
            headers: vec![],
            body: bytes::Bytes::from_static(body),
            timing: Timing::default(),
            redirects: vec![],
            remote_addr: None,
            secret_values: secrets,
        }
    }

    #[test]
    fn masks_raw_url_encoded_json_html_and_base64_forms() {
        let secret = "s3cr3t/value+x y<'&";
        let m = SecretMasker::new([secret]);
        let encoded = utf8_percent_encode(secret, COMPONENT).to_string();
        let form: String = form_urlencoded::byte_serialize(secret.as_bytes()).collect();
        let text = format!(
            "raw={secret} pct={encoded} lower={} form={form} json=s3cr3t\\/value+x y<'& \
             html=s3cr3t/value+x y&lt;&#39;&amp; b64={} url={}",
            encoded.to_lowercase(),
            STANDARD.encode(secret),
            URL_SAFE_NO_PAD.encode(secret),
        );
        let masked = m.mask_str(&text);
        assert_eq!(
            masked,
            "raw=•••• pct=•••• lower=•••• form=•••• json=•••• html=•••• b64=•••• url=••••"
        );
    }

    #[test]
    fn json_escaped_and_lowercase_hex() {
        let m = SecretMasker::new(["abc/def\"ghi"]);
        assert_eq!(m.mask_str(r#"x=abc\/def\"ghi"#), "x=••••");
        assert_eq!(m.mask_str("q=abc%2fdef%22ghi"), "q=••••");
    }

    #[test]
    fn overlapping_secrets_leave_no_fragment() {
        let m = SecretMasker::new(["abcdefXYZ", "XYZ123456"]);
        assert_eq!(m.mask_str("<abcdefXYZ123456>"), "<••••>");
        assert_eq!(m.mask_str("abcdefXYZ and XYZ123456"), "•••• and ••••");
    }

    #[test]
    fn short_values_are_masked_only_in_sensitive_headers() {
        let m = SecretMasker::new(["abc12", "", "ab"]);
        assert_eq!(m.mask_str("abc12"), "abc12");
        let mut headers = vec![
            Header {
                name: "X-Echo-Authorization".into(),
                value: "Bearer abc12".into(),
            },
            Header {
                name: "Date".into(),
                value: "abc12".into(),
            },
        ];
        assert!(m.mask_headers(&mut headers));
        assert_eq!(headers[0].value, "Bearer ••••");
        assert_eq!(headers[1].value, "abc12");
    }

    #[test]
    fn only_secret_looking_cookies_are_masked() {
        for plain in ["accepted", "english", "dark-mode", "1"] {
            assert!(!looks_secret(plain), "{plain}");
        }
        for secret in ["a1b2c3d4", "sid-C00kie-value-7", "abcdefghijklmnopq"] {
            assert!(looks_secret(secret), "{secret}");
        }
        let req = request(vec![], &["tok-S3cr3t-value", "english", "sid0123456789"]);
        let m = SecretMasker::for_send(&req, &["english".into(), "sid0123456789".into()]);
        assert_eq!(
            m.mask_str("tok-S3cr3t-value english sid0123456789"),
            "•••• english ••••"
        );
    }

    #[test]
    fn mask_bytes_keeps_other_bytes() {
        let m = SecretMasker::new(["hunter22"]);
        let body = b"\xffpre hunter22 mid hunter22\x00";
        let masked = m.mask_bytes(body);
        let mut expected = b"\xffpre ".to_vec();
        expected.extend_from_slice("•••• mid ••••".as_bytes());
        expected.push(0);
        assert_eq!(&*masked, expected.as_slice());
        assert!(matches!(m.mask_bytes(b"nothing here"), Cow::Borrowed(_)));
    }

    #[test]
    fn debug_hides_the_values() {
        let m = SecretMasker::new(["hunter22"]);
        assert!(!format!("{m:?}").contains("hunter22"));
        let masked = MaskedResponse::new(&m, response(b"[hunter22]", vec![]));
        assert!(masked.masked());
        assert!(!format!("{masked:?}").contains("hunter22"));
        assert_eq!(&masked.revealed().body[..], b"[hunter22]");
        assert_eq!(&masked.http().body[..], "[••••]".as_bytes());
    }

    #[test]
    fn transport_reported_secrets_are_masked() {
        let raw = response(
            b"Bearer page-t0ken-xyz",
            vec![crate::Secret::new("page-t0ken-xyz")],
        );
        let masked = MaskedResponse::new(&SecretMasker::default(), raw);
        assert_eq!(&masked.http().body[..], "Bearer ••••".as_bytes());
        assert!(masked.http().secret_values.is_empty());
    }

    #[test]
    fn redact_message_masks_encoded_and_short_values() {
        let secrets = vec!["k+y/v=lue".to_owned(), "ab".to_owned()];
        assert_eq!(
            redact_message(&secrets, "GET http://h/?key=k%2By%2Fv%3Dlue&x=ab"),
            "GET http://h/?key=••••&x=••••"
        );
    }

    #[test]
    fn basic_auth_token_is_masked_when_it_holds_a_secret() {
        let token = STANDARD.encode("ada:pa55word");
        let req = request(
            vec![Header {
                name: "Authorization".into(),
                value: format!("Basic {token}"),
            }],
            &["pa55word"],
        );
        let m = SecretMasker::for_request(&req);
        assert_eq!(m.mask_str(&format!("got Basic {token}")), "got Basic ••••");
    }
}
