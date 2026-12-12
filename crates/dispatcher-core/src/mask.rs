//! Masking secret values in what a server sends back (ARCHITECTURE.md §5,
//! "Secret masking").
//!
//! A server may echo a credential it received: an `/echo` endpoint, a debug
//! page, an error that quotes the `Authorization` header. [`SecretMasker`]
//! holds every value resolved from a secret source during one send (keychain
//! or `DISPATCHER_SECRET_*` secrets, synced browser cookies) and replaces them
//! with `••••` in the response's headers and text body before the response is
//! stored, so every consumer (`response.get`, jobs, MCP, the CLI, the app)
//! sees the masked form.
//!
//! - Each value is matched raw, percent-encoded, form-encoded, JSON-escaped
//!   and base64-encoded (standard and URL-safe, with and without padding).
//!   The token of a `Basic` `Authorization` header whose credentials contain
//!   a secret is masked as well.
//! - Values shorter than [`MIN_MASKED_LEN`] characters are not matched in
//!   responses: short strings occur by chance and would mangle bodies.
//! - Transformed secrets (hashes, signatures, a base64 run that starts
//!   mid-value) are not caught.

use std::borrow::Cow;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::action::REDACTED;
use crate::transport::{Header, PreparedRequest, TransportResponse};

/// Secret values shorter than this many characters are not masked in
/// responses.
pub const MIN_MASKED_LEN: usize = 6;

/// RFC 3986 unreserved characters stay as they are; everything else is
/// percent-encoded (what `prepare` does to query values).
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The sensitive strings of one send, longest first. `Debug` shows only how
/// many there are.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretMasker {
    needles: Vec<String>,
}

impl fmt::Debug for SecretMasker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretMasker")
            .field("needles", &self.needles.len())
            .finish()
    }
}

impl SecretMasker {
    /// A masker for `values` and their common encodings. Values shorter than
    /// [`MIN_MASKED_LEN`] characters are ignored.
    pub fn new<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut needles = Vec::new();
        for value in values {
            let value = value.as_ref();
            if value.chars().count() < MIN_MASKED_LEN {
                continue;
            }
            needles.push(value.to_owned());
            needles.push(utf8_percent_encode(value, COMPONENT).to_string());
            needles.push(utf8_percent_encode(value, NON_ALPHANUMERIC).to_string());
            needles.push(form_urlencoded::byte_serialize(value.as_bytes()).collect());
            if let Ok(json) = serde_json::to_string(value)
                && let Some(inner) = json.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            {
                needles.push(inner.to_owned());
                needles.push(inner.replace('/', "\\/"));
            }
            for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
                needles.push(engine.encode(value));
            }
        }
        // Longest first, so a padded encoding goes before its unpadded prefix.
        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        Self { needles }
    }

    /// A masker for everything secret in `request`: its `secret_values`, and
    /// the token of a `Basic` `Authorization` header whose decoded
    /// credentials contain one of them.
    pub fn for_request(request: &PreparedRequest) -> Self {
        let secrets: Vec<&str> = request
            .secret_values
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        let basic = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("authorization"))
            .filter_map(|h| basic_token(&h.value))
            .filter(|token| {
                STANDARD
                    .decode(token)
                    .ok()
                    .map(|raw| String::from_utf8_lossy(&raw).into_owned())
                    .is_some_and(|creds| secrets.iter().any(|s| creds.contains(s)))
            });
        Self::new(secrets.iter().copied().chain(basic))
    }

    /// Whether there is nothing to mask.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    /// `text` with every secret replaced by `••••`.
    pub fn mask_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for needle in &self.needles {
            if out.contains(needle.as_str()) {
                out = Cow::Owned(out.replace(needle.as_str(), REDACTED));
            }
        }
        out
    }

    /// `bytes` with every secret replaced by `••••`, byte for byte (no UTF-8
    /// decoding, so text in any ASCII-compatible charset keeps its bytes).
    pub fn mask_bytes<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        let mut out = Cow::Borrowed(bytes);
        for needle in &self.needles {
            if let Some(replaced) = replace_bytes(&out, needle.as_bytes()) {
                out = Cow::Owned(replaced);
            }
        }
        out
    }

    /// Masks every header value; returns whether anything changed.
    pub fn mask_headers(&self, headers: &mut [Header]) -> bool {
        let mut changed = false;
        for header in headers {
            if let Cow::Owned(masked) = self.mask_str(&header.value) {
                header.value = masked;
                changed = true;
            }
        }
        changed
    }
}

impl SecretMasker {
    /// Masks `response` in place: its URLs, redirect hops and headers, and
    /// its body when [it is text](is_text_body). Returns whether anything
    /// changed.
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
        let content_type = response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-type"))
            .map(|h| h.value.as_str());
        if is_text_body(content_type, &response.body)
            && let Cow::Owned(body) = self.mask_bytes(&response.body)
        {
            response.body = bytes::Bytes::from(body);
            changed = true;
        }
        changed
    }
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

/// `hay` with every `needle` replaced by [`REDACTED`], or `None` when it has
/// none.
fn replace_bytes(hay: &[u8], needle: &[u8]) -> Option<Vec<u8>> {
    let first = *needle.first()?;
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut i = 0;
    while let Some(rest) = hay.get(i..) {
        if rest.len() < needle.len() {
            break;
        }
        if rest.first() == Some(&first) && rest.starts_with(needle) {
            let buf = out.get_or_insert_with(|| Vec::with_capacity(hay.len()));
            buf.extend_from_slice(hay.get(copied..i).unwrap_or_default());
            buf.extend_from_slice(REDACTED.as_bytes());
            i += needle.len();
            copied = i;
        } else {
            i += 1;
        }
    }
    let mut buf = out?;
    buf.extend_from_slice(hay.get(copied..).unwrap_or_default());
    Some(buf)
}

/// Whether a body with this `Content-Type` (or none) is text that masking
/// may rewrite. Without a type, a body that is valid UTF-8 counts as text.
/// Binary types (images, `application/octet-stream`, protobuf, ...) are
/// never rewritten, so their bytes stay intact.
pub fn is_text_body(content_type: Option<&str>, body: &[u8]) -> bool {
    let Some(content_type) = content_type else {
        return std::str::from_utf8(body).is_ok();
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() {
        return std::str::from_utf8(body).is_ok();
    }
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    kind == "text"
        || [
            "json",
            "xml",
            "javascript",
            "ecmascript",
            "x-www-form-urlencoded",
            "graphql",
            "yaml",
            "csv",
            "html",
        ]
        .iter()
        .any(|t| subtype.contains(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Method, SendMode};
    use crate::transport::PreparedBody;

    #[test]
    fn masks_raw_url_encoded_json_and_base64_forms() {
        let secret = "s3cr3t/value+x y";
        let m = SecretMasker::new([secret]);
        let encoded = utf8_percent_encode(secret, COMPONENT).to_string();
        let form: String = form_urlencoded::byte_serialize(secret.as_bytes()).collect();
        let text = format!(
            "raw={secret} pct={encoded} form={form} json=s3cr3t\\/value+x y b64={} url={}",
            STANDARD.encode(secret),
            URL_SAFE_NO_PAD.encode(secret),
        );
        let masked = m.mask_str(&text);
        assert_eq!(
            masked,
            "raw=•••• pct=•••• form=•••• json=•••• b64=•••• url=••••"
        );
    }

    #[test]
    fn short_values_are_not_masked() {
        let m = SecretMasker::new(["abc12", ""]);
        assert!(m.is_empty());
        assert_eq!(m.mask_str("abc12"), "abc12");
    }

    #[test]
    fn mask_bytes_matches_mask_str_and_leaves_other_bytes() {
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
    }

    #[test]
    fn basic_auth_token_is_masked_when_it_holds_a_secret() {
        let token = STANDARD.encode("ada:pa55word");
        let req = PreparedRequest {
            method: Method::get(),
            url: "http://x/".into(),
            headers: vec![Header {
                name: "Authorization".into(),
                value: format!("Basic {token}"),
            }],
            body: PreparedBody::None,
            timeout_ms: None,
            follow_redirects: true,
            trace: false,
            mode: SendMode::Direct,
            profile: None,
            secret_values: vec!["pa55word".into()],
        };
        let m = SecretMasker::for_request(&req);
        assert_eq!(m.mask_str(&format!("got Basic {token}")), "got Basic ••••");
    }

    #[test]
    fn text_detection() {
        assert!(is_text_body(Some("application/json; charset=utf-8"), b"{}"));
        assert!(is_text_body(Some("application/problem+json"), b"{}"));
        assert!(is_text_body(Some("text/html"), b"\xff"));
        assert!(!is_text_body(Some("image/png"), b"abc"));
        assert!(!is_text_body(Some("application/octet-stream"), b"abc"));
        assert!(is_text_body(None, b"plain"));
        assert!(!is_text_body(None, b"\xff\xfe"));
    }
}
