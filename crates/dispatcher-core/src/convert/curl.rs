//! Parsing a cURL command line into a [`Request`].
//!
//! Supported: `-X/--request`, `-H/--header`, `-d/--data/--data-ascii`,
//! `--data-raw`, `--data-binary`, `--data-urlencode`, `--json`, `-G/--get`,
//! `-I/--head`, `-u/--user` (a Basic `Authorization` header), `-b/--cookie`
//! (a `Cookie` header), `-A/--user-agent`, `-e/--referer`, `--url`,
//! `--url-query`, `--oauth2-bearer`, `-m/--max-time`, `--max-redirs 0`, `-L`
//! and `--compressed` (Dispatcher follows redirects and decompresses by
//! default). Output-only options (`-s`, `-v`, `-o FILE`, ...) are ignored
//! silently; anything else, such as `-F` (multipart is not supported yet),
//! `-k` or `@file` data, becomes a warning, never a failure.
//!
//! A `{{name}}` in the command is a Dispatcher variable, and shell variables
//! (`$TOKEN`) become one (see [`super::shell`]). Credentials are left as
//! they are here; [`super::CredentialScrubber`] takes them out.

use base64::Engine as _;

use super::shell::{self, ShellError};
use super::{body_from, default_name, split_url};
use crate::model::{Body, KeyValue, Method, Request};

/// A parsed cURL command.
#[derive(Clone, Debug, PartialEq)]
pub struct CurlImport {
    /// The request. Its name is derived from the method and URL.
    pub request: Request,
    /// What was ignored or approximated, one sentence each.
    pub warnings: Vec<String>,
}

/// Why a command can't be imported at all.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CurlError {
    /// Quoting is broken.
    #[error("cannot parse the command: {0}")]
    Shell(#[from] ShellError),
    /// Nothing to parse.
    #[error("the command is empty")]
    Empty,
    /// The first word is not `curl` (nor an option or URL).
    #[error("not a curl command: it starts with {0:?}")]
    NotCurl(String),
    /// No URL was given.
    #[error("the command has no URL")]
    NoUrl,
    /// `-X` named something that isn't an HTTP method token.
    #[error("invalid method {0:?}")]
    InvalidMethod(String),
    /// An option is missing its argument.
    #[error("option {0} needs an argument")]
    MissingArgument(String),
}

/// What an option does with its argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opt {
    Request,
    Header,
    /// `-d`: `@file` is a file.
    Data,
    DataRaw,
    /// `--data-binary`: `@file` is a file.
    DataBinary,
    DataUrlencode,
    Json,
    Form,
    User,
    Cookie,
    UserAgent,
    Referer,
    Url,
    UrlQuery,
    Bearer,
    MaxTime,
    MaxRedirs,
    Get,
    Head,
    /// Takes an argument; ignored silently (output, retries, ...).
    IgnoredArg,
    /// Takes an argument; ignored with a warning (it would change the request).
    UnsupportedArg,
    /// A flag ignored silently.
    Ignored,
    /// A flag ignored with a warning.
    Unsupported,
}

impl Opt {
    fn takes_argument(self) -> bool {
        !matches!(
            self,
            Self::Get | Self::Head | Self::Ignored | Self::Unsupported
        )
    }
}

fn long_option(name: &str) -> Option<Opt> {
    Some(match name {
        "request" => Opt::Request,
        "header" => Opt::Header,
        "data" | "data-ascii" => Opt::Data,
        "data-raw" => Opt::DataRaw,
        "data-binary" => Opt::DataBinary,
        "data-urlencode" => Opt::DataUrlencode,
        "json" => Opt::Json,
        "form" | "form-string" => Opt::Form,
        "user" => Opt::User,
        "cookie" => Opt::Cookie,
        "user-agent" => Opt::UserAgent,
        "referer" => Opt::Referer,
        "url" => Opt::Url,
        "url-query" => Opt::UrlQuery,
        "oauth2-bearer" => Opt::Bearer,
        "max-time" => Opt::MaxTime,
        "max-redirs" => Opt::MaxRedirs,
        "get" => Opt::Get,
        "head" => Opt::Head,
        "output"
        | "write-out"
        | "dump-header"
        | "cookie-jar"
        | "stderr"
        | "trace"
        | "trace-ascii"
        | "retry"
        | "retry-delay"
        | "retry-max-time"
        | "limit-rate"
        | "keepalive-time"
        | "expect100-timeout"
        | "happy-eyeballs-timeout-ms"
        | "output-dir"
        | "trace-config"
        | "speed-limit"
        | "speed-time"
        | "connect-timeout"
        | "dns-servers"
        | "local-port"
        | "interface"
        | "ciphers"
        | "tls13-ciphers"
        | "tls-max"
        | "curves"
        | "proto"
        | "proto-redir"
        | "proto-default"
        | "etag-save"
        | "etag-compare"
        | "create-file-mode" => Opt::IgnoredArg,
        "proxy"
        | "proxy-user"
        | "proxy-header"
        | "noproxy"
        | "socks5"
        | "socks5-hostname"
        | "preproxy"
        | "cert"
        | "key"
        | "cert-type"
        | "key-type"
        | "pass"
        | "cacert"
        | "capath"
        | "crlfile"
        | "pinnedpubkey"
        | "resolve"
        | "connect-to"
        | "unix-socket"
        | "abstract-unix-socket"
        | "upload-file"
        | "range"
        | "time-cond"
        | "config"
        | "request-target"
        | "aws-sigv4"
        | "variable"
        | "doh-url"
        | "continue-at"
        | "quote"
        | "telnet-option"
        | "ftp-port"
        | "oauth2"
        | "login-options"
        | "sasl-authzid"
        | "service-name"
        | "delegation"
        | "krb"
        | "hostpubmd5"
        | "hostpubsha256"
        | "pubkey"
        | "mail-from"
        | "mail-rcpt"
        | "mail-auth" => Opt::UnsupportedArg,
        "location"
        | "location-trusted"
        | "compressed"
        | "compressed-ssh"
        | "silent"
        | "show-error"
        | "verbose"
        | "include"
        | "fail"
        | "fail-with-body"
        | "fail-early"
        | "no-buffer"
        | "progress-bar"
        | "no-progress-meter"
        | "http1.0"
        | "http1.1"
        | "http2"
        | "http2-prior-knowledge"
        | "http3"
        | "http3-only"
        | "remote-name"
        | "remote-name-all"
        | "remote-header-name"
        | "create-dirs"
        | "no-keepalive"
        | "tcp-nodelay"
        | "tcp-fastopen"
        | "globoff"
        | "path-as-is"
        | "raw"
        | "ipv4"
        | "ipv6"
        | "no-sessionid"
        | "tr-encoding"
        | "styled-output"
        | "no-styled-output"
        | "xattr"
        | "parallel"
        | "parallel-immediate"
        | "show-headers"
        | "basic"
        | "suppress-connect-headers"
        | "disable"
        | "no-alpn"
        | "no-npn"
        | "ssl-no-revoke"
        | "ssl-revoke-best-effort" => Opt::Ignored,
        "insecure"
        | "proxy-insecure"
        | "digest"
        | "ntlm"
        | "negotiate"
        | "anyauth"
        | "netrc"
        | "netrc-optional"
        | "junk-session-cookies"
        | "proxytunnel"
        | "ssl"
        | "ssl-reqd"
        | "tlsv1"
        | "tlsv1.0"
        | "tlsv1.1"
        | "tlsv1.2"
        | "tlsv1.3"
        | "sslv2"
        | "sslv3"
        | "post301"
        | "post302"
        | "post303"
        | "ignore-content-length"
        | "unrestricted-auth" => Opt::Unsupported,
        _ => return None,
    })
}

fn short_option(c: char) -> Option<(Opt, &'static str)> {
    Some(match c {
        'X' => (Opt::Request, "request"),
        'H' => (Opt::Header, "header"),
        'd' => (Opt::Data, "data"),
        'F' => (Opt::Form, "form"),
        'u' => (Opt::User, "user"),
        'b' => (Opt::Cookie, "cookie"),
        'A' => (Opt::UserAgent, "user-agent"),
        'e' => (Opt::Referer, "referer"),
        'm' => (Opt::MaxTime, "max-time"),
        'G' => (Opt::Get, "get"),
        'I' => (Opt::Head, "head"),
        'o' | 'w' | 'D' | 'c' | 'Y' | 'y' => (Opt::IgnoredArg, "output"),
        'x' => (Opt::UnsupportedArg, "proxy"),
        'U' => (Opt::UnsupportedArg, "proxy-user"),
        'E' => (Opt::UnsupportedArg, "cert"),
        'T' => (Opt::UnsupportedArg, "upload-file"),
        'r' => (Opt::UnsupportedArg, "range"),
        'z' => (Opt::UnsupportedArg, "time-cond"),
        'K' => (Opt::UnsupportedArg, "config"),
        't' => (Opt::UnsupportedArg, "telnet-option"),
        'Q' => (Opt::UnsupportedArg, "quote"),
        'P' => (Opt::UnsupportedArg, "ftp-port"),
        'C' => (Opt::UnsupportedArg, "continue-at"),
        'L' | 's' | 'S' | 'v' | 'i' | 'f' | 'N' | '#' | 'g' | '4' | '6' | 'O' | 'J' | 'R' | 'q'
        | '0' | '1' | '2' | '3' | 'l' | 'n' | 'Z' | 'M' | 'V' | 'h' | 'a' | 'B' | 'p' => {
            (Opt::Ignored, "flag")
        }
        'k' => (Opt::Unsupported, "insecure"),
        'j' => (Opt::Unsupported, "junk-session-cookies"),
        _ => return None,
    })
}

#[derive(Default)]
struct State {
    method: Option<String>,
    url: Option<String>,
    headers: Vec<KeyValue>,
    data: Vec<String>,
    url_query: Vec<String>,
    json: bool,
    get: bool,
    head: bool,
    form: bool,
    user: Option<String>,
    cookies: Vec<String>,
    timeout_ms: Option<u64>,
    no_redirects: bool,
    warnings: Vec<String>,
}

impl State {
    fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    fn apply(&mut self, opt: Opt, flag: &str, arg: Option<String>) {
        let arg = arg.unwrap_or_default();
        match opt {
            Opt::Request => self.method = Some(arg),
            Opt::Header => self.header(&arg),
            Opt::Data | Opt::DataBinary if arg.starts_with('@') => self.warn(format!(
                "{flag} {arg}: reading data from a file is not supported; the body was left out"
            )),
            Opt::Data | Opt::DataRaw | Opt::DataBinary => self.data.push(arg),
            Opt::DataUrlencode => match urlencode_arg(&arg) {
                Some(data) => self.data.push(data),
                None => self.warn(format!(
                    "{flag} {arg}: reading data from a file is not supported; it was left out"
                )),
            },
            Opt::Json => {
                if arg.starts_with('@') {
                    self.warn(format!(
                        "{flag} {arg}: reading data from a file is not supported; the body was left out"
                    ));
                } else {
                    self.data.push(arg);
                }
                self.json = true;
            }
            Opt::Form => {
                self.form = true;
                let name = arg.split('=').next().unwrap_or_default();
                self.warn(format!(
                    "{flag} {name}: multipart form fields are not supported yet; left out"
                ));
            }
            Opt::User => self.user = Some(arg),
            Opt::Cookie if arg.contains('=') => self.cookies.push(arg),
            Opt::Cookie => self.warn(format!(
                "{flag} {arg}: reading cookies from a file is not supported; left out"
            )),
            Opt::UserAgent => self.headers.push(KeyValue::new("User-Agent", arg)),
            Opt::Referer => {
                let referer = arg.strip_suffix(";auto").unwrap_or(&arg);
                if !referer.is_empty() {
                    self.headers.push(KeyValue::new("Referer", referer));
                }
            }
            Opt::Url => self.url(arg),
            // `+` means "already encoded".
            Opt::UrlQuery => match arg.strip_prefix('+') {
                Some(raw) => self.url_query.push(raw.to_owned()),
                None => match urlencode_arg(&arg) {
                    Some(query) => self.url_query.push(query),
                    None => self.warn(format!(
                        "{flag} {arg}: reading data from a file is not supported; left out"
                    )),
                },
            },
            Opt::Bearer => self
                .headers
                .push(KeyValue::new("Authorization", format!("Bearer {arg}"))),
            Opt::MaxTime => match arg.parse::<f64>() {
                Ok(secs) if secs.is_finite() && secs > 0.0 => {
                    // Float to integer `as` saturates; a timeout is never negative here.
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let ms = (secs * 1000.0).round() as u64;
                    self.timeout_ms = Some(ms);
                }
                _ => self.warn(format!("{flag} {arg}: not a number of seconds; ignored")),
            },
            Opt::MaxRedirs => {
                if arg.trim() == "0" {
                    self.no_redirects = true;
                }
            }
            Opt::Get => self.get = true,
            Opt::Head => self.head = true,
            Opt::IgnoredArg | Opt::Ignored => {}
            Opt::UnsupportedArg => self.warn(format!("{flag} is not supported; ignored")),
            Opt::Unsupported => self.warn(match flag {
                "-k" | "--insecure" => {
                    format!("{flag}: certificate checks can't be turned off per request; ignored")
                }
                _ => format!("{flag} is not supported; ignored"),
            }),
        }
    }

    fn header(&mut self, raw: &str) {
        if raw.starts_with('@') {
            self.warn(format!(
                "-H {raw}: reading headers from a file is not supported; left out"
            ));
            return;
        }
        if let Some((name, value)) = raw.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() {
                self.warn(format!("-H {raw:?}: not a header; left out"));
            } else if value.is_empty() {
                // `-H 'Accept:'` tells cURL to drop a default header.
                self.warn(format!(
                    "-H {name}: removes one of cURL's default headers; left out"
                ));
            } else if !name.eq_ignore_ascii_case("content-length") {
                self.headers.push(KeyValue::new(name, value));
            }
        } else if let Some(name) = raw.trim().strip_suffix(';') {
            // `-H 'X-Empty;'` sends an empty header.
            self.headers.push(KeyValue::new(name.trim(), ""));
        } else {
            self.warn(format!("-H {raw:?}: not a header; left out"));
        }
    }

    fn url(&mut self, url: String) {
        if self.url.is_none() {
            self.url = Some(url);
        } else {
            self.warn(format!("only the first URL is imported; ignored {url}"));
        }
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(name))
    }

    fn finish(mut self) -> Result<CurlImport, CurlError> {
        let mut url = self.url.take().ok_or(CurlError::NoUrl)?;
        if !url.contains("://") && !url.starts_with("{{") {
            url = format!("http://{url}");
        }
        let mut data = (!self.data.is_empty()).then(|| self.data.join("&"));
        let mut extra_query = std::mem::take(&mut self.url_query);
        if self.get
            && let Some(data) = data.take()
        {
            extra_query.push(data);
        }
        if !extra_query.is_empty() {
            let separator = if url.contains('?') { '&' } else { '?' };
            url = format!("{url}{separator}{}", extra_query.join("&"));
        }

        let method = match self.method.take() {
            Some(m) => Method::new(&m).map_err(|_| CurlError::InvalidMethod(m))?,
            None if self.head => Method::new("HEAD").map_err(|e| CurlError::InvalidMethod(e.0))?,
            None if data.is_some() || self.form => Method::post(),
            None => Method::get(),
        };

        if !self.cookies.is_empty() {
            let cookies = self.cookies.join("; ");
            match self
                .headers
                .iter_mut()
                .find(|h| h.name.eq_ignore_ascii_case("cookie"))
            {
                Some(header) => header.value = format!("{}; {cookies}", header.value),
                None => self.headers.push(KeyValue::new("Cookie", cookies)),
            }
        }
        if let Some(user) = self.user.take() {
            if self.has_header("authorization") {
                self.warn("-u was ignored: an Authorization header is set too");
            } else {
                let encoded = base64::engine::general_purpose::STANDARD.encode(user.as_bytes());
                self.headers
                    .push(KeyValue::new("Authorization", format!("Basic {encoded}")));
            }
        }
        if self.json {
            for name in ["Content-Type", "Accept"] {
                if !self.has_header(name) {
                    self.headers.push(KeyValue::new(name, super::JSON_TYPE));
                }
            }
        }

        let (url, query) = split_url(&url);
        let body = match data {
            Some(data) => body_from(data, &mut self.headers),
            None => Body::None,
        };
        let mut request = Request::new(default_name(method.as_str(), &url), method, url);
        request.query = query;
        request.headers = self.headers;
        request.body = body;
        request.settings.timeout_ms = self.timeout_ms;
        if self.no_redirects {
            request.settings.follow_redirects = Some(false);
        }
        Ok(CurlImport {
            request,
            warnings: self.warnings,
        })
    }
}

/// `--data-urlencode`'s forms: `content`, `=content`, `name=content` (the
/// content is encoded), `@file` and `name@file` (`None`: not supported).
fn urlencode_arg(arg: &str) -> Option<String> {
    let eq = arg.find('=');
    let at = arg.find('@');
    match (eq, at) {
        (Some(i), _) if at.is_none_or(|a| i < a) => {
            let (name, content) = (&arg[..i], &arg[i + 1..]);
            let encoded = encode_component(content);
            Some(if name.is_empty() {
                encoded
            } else {
                format!("{name}={encoded}")
            })
        }
        (_, Some(_)) => None,
        _ => Some(encode_component(arg)),
    }
}

/// Percent-encodes like cURL does for `--data-urlencode`: everything except
/// RFC 3986 unreserved characters.
fn encode_component(s: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const SET: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    utf8_percent_encode(s, SET).to_string()
}

/// Parses a cURL command line. See the module docs for what is supported.
pub fn from_curl(command: &str) -> Result<CurlImport, CurlError> {
    let split = shell::split(command.trim())?;
    let mut words = split.words.into_iter().peekable();
    let first = words.peek().cloned().ok_or(CurlError::Empty)?;
    let program = first.rsplit(['/', '\\']).next().unwrap_or_default();
    if program == "curl" || program == "curl.exe" {
        words.next();
    } else if !first.starts_with('-') && !first.contains("://") {
        return Err(CurlError::NotCurl(first));
    }

    let mut state = State {
        warnings: split.warnings,
        ..State::default()
    };
    if !split.variables.is_empty() {
        state.warn(format!(
            "shell variables became {{{{variables}}}}: {}",
            split.variables.join(", ")
        ));
    }
    let mut options_done = false;
    while let Some(word) = words.next() {
        if options_done || !word.starts_with('-') || word == "-" {
            state.url(word);
            continue;
        }
        if word == "--" {
            options_done = true;
            continue;
        }
        if let Some(name) = word.strip_prefix("--") {
            let opt = long_option(name).or_else(|| {
                name.strip_prefix("no-")
                    .and_then(long_option)
                    .map(|_| Opt::Ignored)
            });
            match opt {
                Some(opt) if opt.takes_argument() => {
                    let arg = words
                        .next()
                        .ok_or_else(|| CurlError::MissingArgument(word.clone()))?;
                    state.apply(opt, &word, Some(arg));
                }
                Some(opt) => state.apply(opt, &word, None),
                None => state.warn(format!("unknown option {word}; ignored")),
            }
            continue;
        }
        // Short options, possibly clustered (`-sSL`) or with an attached
        // argument (`-XPOST`, `-H'Accept: x'`).
        let chars: Vec<char> = word.chars().skip(1).collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let flag = format!("-{c}");
            match short_option(c) {
                Some((opt, _)) if opt.takes_argument() => {
                    let attached: String = chars[i + 1..].iter().collect();
                    let arg = if attached.is_empty() {
                        words
                            .next()
                            .ok_or_else(|| CurlError::MissingArgument(flag.clone()))?
                    } else {
                        attached
                    };
                    state.apply(opt, &flag, Some(arg));
                    break;
                }
                Some((opt, _)) => state.apply(opt, &flag, None),
                None => state.warn(format!("unknown option {flag}; ignored")),
            }
            i += 1;
        }
    }
    state.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RequestSettings;

    fn parse(command: &str) -> CurlImport {
        from_curl(command).unwrap_or_else(|e| panic!("{command}: {e}"))
    }

    fn header<'a>(r: &'a Request, name: &str) -> Option<&'a str> {
        r.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    #[test]
    fn simple_get() {
        let r = parse("curl https://api.example.com/users?page=2").request;
        assert_eq!(r.method, Method::get());
        assert_eq!(r.url, "https://api.example.com/users");
        assert_eq!(r.query, [KeyValue::new("page", "2")]);
        assert_eq!(r.name, "GET /users");
        assert!(r.body.is_none());
    }

    #[test]
    fn method_headers_and_json_body() {
        let r = parse(
            r#"curl -X PUT 'https://x.io/users/1' -H 'Content-Type: application/json' \
               -H "X-Trace: a:b" --data '{"name":"Ada"}'"#,
        )
        .request;
        assert_eq!(r.method.as_str(), "PUT");
        assert_eq!(header(&r, "x-trace"), Some("a:b"));
        assert_eq!(header(&r, "content-type"), None, "implied by the JSON body");
        assert_eq!(
            r.body,
            Body::Json {
                content: r#"{"name":"Ada"}"#.into()
            }
        );
    }

    #[test]
    fn data_implies_post_and_joins_with_ampersands() {
        let r = parse("curl x.io -d a=1 -d b=2 --data-urlencode 'c=hello world&x'").request;
        assert_eq!(r.method, Method::post());
        assert_eq!(r.url, "http://x.io");
        assert_eq!(
            r.body,
            Body::Form {
                fields: vec![
                    KeyValue::new("a", "1"),
                    KeyValue::new("b", "2"),
                    KeyValue::new("c", "hello world&x"),
                ]
            }
        );
    }

    #[test]
    fn get_moves_data_to_the_query() {
        let r = parse("curl -G https://x.io/s?a=1 -d q=rust --data-urlencode 'n=a b'").request;
        assert_eq!(r.method, Method::get());
        assert!(r.body.is_none());
        assert_eq!(
            r.query,
            [
                KeyValue::new("a", "1"),
                KeyValue::new("q", "rust"),
                KeyValue::new("n", "a b"),
            ]
        );
    }

    #[test]
    fn auth_cookies_and_misc_headers() {
        let r = parse(
            "curl -u ada:secret -b 'sid=1; theme=dark' -A agent/1 -e https://ref.io --compressed -L https://x.io",
        )
        .request;
        assert_eq!(header(&r, "authorization"), Some("Basic YWRhOnNlY3JldA=="));
        assert_eq!(header(&r, "cookie"), Some("sid=1; theme=dark"));
        assert_eq!(header(&r, "user-agent"), Some("agent/1"));
        assert_eq!(header(&r, "referer"), Some("https://ref.io"));
        assert_eq!(r.settings, RequestSettings::default());
    }

    #[test]
    fn short_option_clusters_and_attached_arguments() {
        let r = parse("curl -sSLXPOST -H'Accept: */*' -d'{}' https://x.io").request;
        assert_eq!(r.method, Method::post());
        assert_eq!(header(&r, "accept"), Some("*/*"));
        assert!(matches!(r.body, Body::Json { .. }));
    }

    #[test]
    fn head_json_timeout_and_redirects() {
        let r = parse("curl -I https://x.io").request;
        assert_eq!(r.method.as_str(), "HEAD");
        let r = parse(r#"curl --json '{"a":1}' -m 2.5 --max-redirs 0 https://x.io"#).request;
        assert_eq!(r.method, Method::post());
        assert_eq!(header(&r, "accept"), Some("application/json"));
        assert_eq!(header(&r, "content-type"), None, "implied by the JSON body");
        assert_eq!(r.settings.timeout_ms, Some(2500));
        assert_eq!(r.settings.follow_redirects, Some(false));
    }

    #[test]
    fn unsupported_things_are_warnings() {
        let out = parse(
            "curl -k -F file=@a.png -x http://proxy:1 --frobnicate -d @body.json -b jar.txt https://x.io",
        );
        assert_eq!(out.request.method, Method::post(), "-F implies POST");
        assert!(out.request.body.is_none());
        let joined = out.warnings.join("\n");
        for needle in [
            "-k",
            "multipart",
            "-x",
            "--frobnicate",
            "@body.json",
            "jar.txt",
        ] {
            assert!(joined.contains(needle), "{needle} not in {joined}");
        }
    }

    #[test]
    fn empty_and_removed_headers() {
        let out = parse("curl -H 'X-Empty;' -H 'Accept:' -H 'Content-Length: 3' https://x.io");
        assert_eq!(out.request.headers, [KeyValue::new("X-Empty", "")]);
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn shell_variables_become_placeholders() {
        let out = parse(r#"curl "$BASE_URL/users" -H "Authorization: Bearer ${TOKEN}""#);
        assert_eq!(out.request.url, "{{BASE_URL}}/users");
        assert_eq!(
            header(&out.request, "authorization"),
            Some("Bearer {{TOKEN}}")
        );
        assert!(
            out.warnings[0].contains("BASE_URL, TOKEN"),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn errors() {
        assert_eq!(from_curl("  ").unwrap_err(), CurlError::Empty);
        assert_eq!(from_curl("curl -s").unwrap_err(), CurlError::NoUrl);
        assert_eq!(
            from_curl("wget https://x.io").unwrap_err(),
            CurlError::NotCurl("wget".into())
        );
        assert_eq!(
            from_curl("curl -X 'BAD METHOD' x.io").unwrap_err(),
            CurlError::InvalidMethod("BAD METHOD".into())
        );
        assert_eq!(
            from_curl("curl x.io -H").unwrap_err(),
            CurlError::MissingArgument("-H".into())
        );
        assert!(matches!(
            from_curl("curl 'x.io").unwrap_err(),
            CurlError::Shell(_)
        ));
        // No `curl` but clearly a command line.
        assert!(from_curl("-X POST https://x.io").is_ok());
        assert!(from_curl("/usr/bin/curl https://x.io").is_ok());
    }

    /// Chrome 120+ "Copy as cURL (bash)" of a JSON POST.
    const CHROME_POST: &str = r#"curl 'https://api.example.com/v1/items?view=full' \
  -H 'accept: application/json, text/plain, */*' \
  -H 'accept-language: en-US,en;q=0.9' \
  -H 'authorization: Bearer eyJhbGciOiJIUzI1NiJ9.e30.abc' \
  -H 'content-type: application/json' \
  -b 'session=s%3Aabc; _ga=GA1.1.1' \
  -H 'origin: https://app.example.com' \
  -H 'priority: u=1, i' \
  -H 'sec-ch-ua: "Chromium";v="131", "Not_A Brand";v="24"' \
  -H 'sec-fetch-mode: cors' \
  -H 'user-agent: Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)' \
  --data-raw $'{"name":"it\'s","tags":["a","b"],"note":"line1\\nline2"}'"#;

    #[test]
    fn chrome_copy_as_curl_bash() {
        let out = parse(CHROME_POST);
        let r = out.request;
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(r.method, Method::post());
        assert_eq!(r.url, "https://api.example.com/v1/items");
        assert_eq!(r.query, [KeyValue::new("view", "full")]);
        assert_eq!(header(&r, "cookie"), Some("session=s%3Aabc; _ga=GA1.1.1"));
        assert_eq!(
            header(&r, "sec-ch-ua"),
            Some(r#""Chromium";v="131", "Not_A Brand";v="24""#)
        );
        assert_eq!(header(&r, "content-type"), None);
        assert_eq!(
            r.body,
            Body::Json {
                content: r#"{"name":"it's","tags":["a","b"],"note":"line1\nline2"}"#.into()
            }
        );
    }

    /// Chrome's GET with `-X` omitted, Firefox's style with `-X` and
    /// `--compressed`.
    #[test]
    fn firefox_copy_as_curl() {
        let out = parse(
            "curl 'https://x.io/api/me' --compressed -X POST -H 'User-Agent: Mozilla/5.0' \
             -H 'Accept: */*' -H 'Content-Type: application/x-www-form-urlencoded; charset=UTF-8' \
             -H 'Connection: keep-alive' --data-raw 'a=1&b=two%20words'",
        );
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let r = out.request;
        assert_eq!(
            r.body,
            Body::Form {
                fields: vec![KeyValue::new("a", "1"), KeyValue::new("b", "two words")]
            }
        );
        assert_eq!(
            header(&r, "content-type"),
            Some("application/x-www-form-urlencoded; charset=UTF-8")
        );
    }
}
