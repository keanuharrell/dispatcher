//! Rendering a request as a cURL command (bash quoting, one option per line).

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::shell::quote;
use super::{DEFAULT_TEXT_TYPE, JSON_TYPE};
use crate::interpolate::{Segment, parse};
use crate::model::{Body, KeyValue, Request, SendMode};
use crate::network::{ClientIdentity, ProxyConfig};
use crate::transport::{PreparedBody, PreparedRequest};

/// Query components keep RFC 3986 unreserved characters, like `prepare`.
const QUERY_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Builds the command from its words: `curl URL \` then one option per line.
struct Command {
    parts: Vec<String>,
}

impl Command {
    fn new(url: &str) -> Self {
        Self {
            parts: vec![format!("curl {}", quote(url))],
        }
    }

    fn flag(&mut self, flag: &str) {
        self.parts.push(flag.to_owned());
    }

    fn opt(&mut self, flag: &str, value: &str) {
        self.parts.push(format!("{flag} {}", quote(value)));
    }

    fn header(&mut self, name: &str, value: &str) {
        // `-H 'Name;'` is how cURL sends an empty header (`Name:` removes it).
        if value.is_empty() {
            self.opt("-H", &format!("{name};"));
        } else {
            self.opt("-H", &format!("{name}: {value}"));
        }
    }

    fn method(&mut self, method: &str, has_body: bool) {
        match (method, has_body) {
            ("GET", false) | ("POST", true) => {}
            ("HEAD", false) => self.flag("--head"),
            _ => self.opt("-X", method),
        }
    }

    fn settings(&mut self, follow_redirects: bool, timeout_ms: Option<u64>) {
        if follow_redirects {
            self.flag("-L");
        } else {
            self.opt("--max-redirs", "0");
        }
        if let Some(ms) = timeout_ms {
            let secs = format!("{}.{:03}", ms / 1000, ms % 1000);
            let secs = secs.trim_end_matches('0').trim_end_matches('.');
            self.opt("--max-time", secs);
        }
    }

    fn finish(self) -> String {
        self.parts.join(" \\\n  ")
    }
}

/// Percent-encodes the literal parts of a template and keeps its
/// `{{variables}}` as written.
pub(crate) fn encode_template(template: &str) -> String {
    match parse(template) {
        Ok(segments) => segments
            .iter()
            .map(|segment| match segment {
                Segment::Literal { text, .. } => {
                    utf8_percent_encode(text, QUERY_COMPONENT).to_string()
                }
                Segment::Variable { range, .. } | Segment::Dynamic { range, .. } => {
                    template[range.clone()].to_owned()
                }
            })
            .collect(),
        Err(_) => utf8_percent_encode(template, QUERY_COMPONENT).to_string(),
    }
}

fn enabled(items: &[KeyValue]) -> impl Iterator<Item = &KeyValue> {
    items.iter().filter(|kv| kv.enabled)
}

/// The saved request as a cURL command, with `{{variables}}` left as they
/// are. Disabled headers, parameters and fields are left out. Returns the
/// command and warnings for what cURL can't express (a send mode).
pub fn to_curl(request: &Request) -> (String, Vec<String>) {
    let mut warnings = Vec::new();
    let mut url = request.url.clone();
    let query: Vec<String> = enabled(&request.query)
        .map(|kv| {
            format!(
                "{}={}",
                encode_template(&kv.name),
                encode_template(&kv.value)
            )
        })
        .collect();
    if !query.is_empty() {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&query.join("&"));
    }

    let has_body = !request.body.is_none();
    let mut cmd = Command::new(&url);
    cmd.method(request.method.as_str(), has_body);
    let has_content_type =
        enabled(&request.headers).any(|h| h.name.eq_ignore_ascii_case("content-type"));
    for header in enabled(&request.headers) {
        cmd.header(&header.name, &header.value);
    }
    match &request.body {
        Body::None => {}
        Body::Json { content } => {
            if !has_content_type {
                cmd.header("Content-Type", JSON_TYPE);
            }
            cmd.opt("--data-raw", content);
        }
        Body::Text {
            content,
            content_type,
        } => {
            if !has_content_type {
                cmd.header(
                    "Content-Type",
                    content_type.as_deref().unwrap_or(DEFAULT_TEXT_TYPE),
                );
            }
            cmd.opt("--data-raw", content);
        }
        Body::Form { fields } => {
            for field in enabled(fields) {
                // cURL encodes the value only; the name is encoded here.
                let name = utf8_percent_encode(&field.name, QUERY_COMPONENT);
                cmd.opt("--data-urlencode", &format!("{name}={}", field.value));
            }
        }
    }
    cmd.settings(
        request.settings.follow_redirects.unwrap_or(true),
        request.settings.timeout_ms,
    );
    if request.mode != SendMode::Direct {
        warnings.push(format!(
            "the request's send mode ({}) has no cURL equivalent; the command sends it directly",
            serde_json::to_value(request.mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        ));
    }
    (cmd.finish(), warnings)
}

/// A prepared (interpolated) request as a cURL command. Secret values are
/// masked as `••••` unless `reveal_secrets`. Bodies that aren't UTF-8 are
/// shown lossily, with a warning.
pub fn prepared_to_curl(prepared: &PreparedRequest, reveal_secrets: bool) -> (String, Vec<String>) {
    let mut warnings = Vec::new();
    let show = |text: &str| {
        if reveal_secrets {
            text.to_owned()
        } else {
            prepared.redact(text)
        }
    };
    let has_body = !prepared.body.is_empty();
    let mut cmd = Command::new(&show(&prepared.url));
    cmd.method(prepared.method.as_str(), has_body);
    for header in &prepared.headers {
        cmd.header(&show(&header.name), &show(&header.value));
    }
    if let PreparedBody::Bytes(bytes) = &prepared.body
        && !bytes.is_empty()
    {
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text.to_owned(),
            Err(_) => {
                warnings.push("the body is not UTF-8; it is shown lossily".to_owned());
                String::from_utf8_lossy(bytes).into_owned()
            }
        };
        cmd.opt("--data-raw", &show(&text));
    }
    cmd.settings(prepared.follow_redirects, prepared.timeout_ms);
    network_options(&mut cmd, prepared, &show, &mut warnings);
    if prepared.mode != SendMode::Direct {
        warnings.push(
            "the request's send mode has no cURL equivalent; the command sends it directly".into(),
        );
    }
    if !reveal_secrets && !prepared.secret_values.is_empty() {
        warnings.push("secret values are masked as ••••".into());
    }
    (cmd.finish(), warnings)
}

/// The environment's `[network]` settings as cURL options.
fn network_options(
    cmd: &mut Command,
    prepared: &PreparedRequest,
    show: &dyn Fn(&str) -> String,
    warnings: &mut Vec<String>,
) {
    let network = &prepared.network;
    match &network.proxy {
        ProxyConfig::System => {}
        ProxyConfig::Off => cmd.opt("--noproxy", "*"),
        ProxyConfig::Url { url, no_proxy } => {
            cmd.opt("--proxy", &show(url));
            if !no_proxy.is_empty() {
                cmd.opt("--noproxy", &no_proxy.join(","));
            }
        }
    }
    if let Some(ca_file) = &network.ca_file {
        cmd.opt("--cacert", &ca_file.to_string_lossy());
        warnings.push(
            "cURL's --cacert trusts only that file, while Dispatcher adds it to the system's roots"
                .into(),
        );
    }
    match &network.client_identity {
        None => {}
        Some(ClientIdentity::Pem { cert, key }) => {
            cmd.opt("--cert", &cert.to_string_lossy());
            cmd.opt("--key", &key.to_string_lossy());
        }
        Some(ClientIdentity::Pkcs12 { file, password }) => {
            cmd.opt("--cert-type", "P12");
            let file = file.to_string_lossy();
            match password {
                Some(password) => cmd.opt("--cert", &format!("{file}:{}", show(password.expose()))),
                None => cmd.opt("--cert", &file),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::from_curl;
    use crate::interpolate::{Scope, prepare};
    use crate::model::{Method, RequestSettings};

    fn sample() -> Request {
        let mut r = Request::new("Create", Method::post(), "{{base_url}}/users");
        r.query = vec![
            KeyValue::new("q", "a b&c"),
            KeyValue::new("page", "{{page}}"),
            KeyValue {
                name: "off".into(),
                value: "1".into(),
                enabled: false,
            },
        ];
        r.headers = vec![
            KeyValue::new("Authorization", "Bearer {{token}}"),
            KeyValue::new("X-Quote", "it's"),
            KeyValue::new("X-Empty", ""),
        ];
        r.body = Body::Json {
            content: "{\n  \"name\": \"Ada\"\n}".into(),
        };
        r
    }

    #[test]
    fn renders_a_saved_request() {
        let (command, warnings) = to_curl(&sample());
        assert!(warnings.is_empty());
        assert_eq!(
            command,
            "curl '{{base_url}}/users?q=a%20b%26c&page={{page}}' \\\n  \
             -H 'Authorization: Bearer {{token}}' \\\n  \
             -H 'X-Quote: it'\\''s' \\\n  \
             -H 'X-Empty;' \\\n  \
             -H 'Content-Type: application/json' \\\n  \
             --data-raw '{\n  \"name\": \"Ada\"\n}' \\\n  \
             -L"
        );
    }

    #[test]
    fn method_flags() {
        let get = Request::new("x", Method::get(), "https://x.io");
        assert_eq!(to_curl(&get).0, "curl https://x.io \\\n  -L");
        let head = Request::new("x", Method::new("HEAD").unwrap(), "https://x.io");
        assert!(to_curl(&head).0.contains("--head"));
        let delete = Request::new("x", Method::new("DELETE").unwrap(), "https://x.io");
        assert!(to_curl(&delete).0.contains("-X DELETE"));
        let mut put = Request::new("x", Method::new("PUT").unwrap(), "https://x.io");
        put.settings = RequestSettings {
            timeout_ms: Some(1500),
            follow_redirects: Some(false),
            trace: None,
        };
        put.mode = SendMode::InPage;
        let (command, warnings) = to_curl(&put);
        assert!(command.contains("-X PUT"));
        assert!(command.contains("--max-redirs 0"));
        assert!(command.contains("--max-time 1.5"));
        assert_eq!(warnings.len(), 1);
    }

    /// `from_curl(to_curl(r)) == r` for requests in the shapes `from_curl`
    /// produces.
    #[test]
    fn round_trips_through_from_curl() {
        let mut form = Request::new("POST /login", Method::post(), "https://x.io/login");
        form.body = Body::Form {
            fields: vec![
                KeyValue::new("user", "ada lovelace"),
                KeyValue::new("a&b", "c=d"),
                KeyValue::new("next", "{{next}}"),
            ],
        };
        let mut text = Request::new(
            "PATCH /notes/1",
            Method::new("PATCH").unwrap(),
            "https://x.io/notes/1",
        );
        text.body = Body::Text {
            content: "it's\nmulti-line".into(),
            content_type: Some("text/markdown".into()),
        };
        text.settings.timeout_ms = Some(30_000);
        text.settings.follow_redirects = Some(false);
        let mut plain = Request::new("PUT /x", Method::new("PUT").unwrap(), "https://x.io/x");
        plain.body = Body::Text {
            content: "hello".into(),
            content_type: None,
        };
        let mut json = sample();
        json.name = "POST /users".into();
        json.query.pop();
        let head = Request::new("HEAD x.io", Method::new("HEAD").unwrap(), "https://x.io");
        for request in [form, text, plain, json, head] {
            let (command, _) = to_curl(&request);
            let back = from_curl(&command).unwrap_or_else(|e| panic!("{command}: {e}"));
            assert!(back.warnings.is_empty(), "{command}: {:?}", back.warnings);
            assert_eq!(back.request, request, "{command}");
        }
    }

    #[test]
    fn renders_prepared_requests_with_masking() {
        let mut r = sample();
        r.url = "https://x.io/users".into();
        r.headers.truncate(1);
        let vars = [("token", "s3cret"), ("page", "2")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let mut prepared = prepare(&r, &Scope::from_vars(vars)).unwrap();
        prepared.secret_values = vec!["s3cret".into()];
        let (masked, warnings) = prepared_to_curl(&prepared, false);
        assert!(masked.contains("Bearer ••••"), "{masked}");
        assert!(!masked.contains("s3cret"));
        assert!(masked.contains("page=2"));
        assert!(masked.contains("Content-Type: application/json"));
        assert_eq!(warnings.len(), 1);
        let (revealed, _) = prepared_to_curl(&prepared, true);
        assert!(revealed.contains("Bearer s3cret"));
    }
}
