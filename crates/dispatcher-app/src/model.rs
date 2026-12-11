//! In-memory fake workspace and responses for the M1 app shell.
//!
//! Plain data with no GPUI types, so it is testable on its own. It is replaced
//! by `dispatcher-core` model types once the app talks to the `Host`.

use std::fmt;

/// An HTTP method, as shown in the method select and the sidebar badges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
}

/// The palette slot a method badge uses. The `ui` module maps it to a theme
/// color, so the mapping itself stays testable without a theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Green,
    Yellow,
    Blue,
    Magenta,
    Red,
    Cyan,
    Muted,
}

impl Method {
    pub const ALL: [Method; 7] = [
        Method::Get,
        Method::Post,
        Method::Put,
        Method::Patch,
        Method::Delete,
        Method::Head,
        Method::Options,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
            Method::Options => "OPTIONS",
        }
    }

    pub fn parse(s: &str) -> Option<Method> {
        Method::ALL
            .into_iter()
            .find(|m| m.as_str().eq_ignore_ascii_case(s))
    }

    /// The short label drawn in sidebar badges, which have room for 3-4 chars.
    pub fn badge_label(self) -> &'static str {
        match self {
            Method::Delete => "DEL",
            Method::Options => "OPT",
            other => other.as_str(),
        }
    }

    /// Follows the convention most HTTP clients share, so users read it at a glance.
    pub fn badge_tone(self) -> BadgeTone {
        match self {
            Method::Get => BadgeTone::Green,
            Method::Post => BadgeTone::Yellow,
            Method::Put => BadgeTone::Blue,
            Method::Patch => BadgeTone::Magenta,
            Method::Delete => BadgeTone::Red,
            Method::Head => BadgeTone::Cyan,
            Method::Options => BadgeTone::Muted,
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A key/value row in the Query or Headers tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyValue {
    pub key: String,
    pub value: String,
}

impl KeyValue {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// A saved request, or the editor's current contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub name: String,
    pub method: Method,
    pub url: String,
    pub query: Vec<KeyValue>,
    pub headers: Vec<KeyValue>,
    pub body: String,
}

/// A node of the workspace tree.
#[derive(Clone, Debug)]
pub enum Node {
    Folder {
        id: String,
        name: String,
        children: Vec<Node>,
    },
    Request(Request),
}

impl Node {
    #[cfg(test)]
    pub fn id(&self) -> &str {
        match self {
            Node::Folder { id, .. } => id,
            Node::Request(r) => &r.id,
        }
    }
}

/// Finds a request anywhere in the tree by id.
pub fn find_request<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Request> {
    nodes.iter().find_map(|node| match node {
        Node::Request(r) if r.id == id => Some(r),
        Node::Request(_) => None,
        Node::Folder { children, .. } => find_request(children, id),
    })
}

/// Every request in the tree, depth first.
pub fn requests(nodes: &[Node]) -> Vec<&Request> {
    let mut out = Vec::new();
    collect_requests(nodes, &mut out);
    out
}

fn collect_requests<'a>(nodes: &'a [Node], out: &mut Vec<&'a Request>) {
    for node in nodes {
        match node {
            Node::Request(r) => out.push(r),
            Node::Folder { children, .. } => collect_requests(children, out),
        }
    }
}

/// A received response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub status_text: &'static str,
    pub elapsed_ms: u64,
    pub headers: Vec<KeyValue>,
    pub body: String,
}

impl Response {
    pub fn size_bytes(&self) -> usize {
        self.body.len()
    }

    pub fn status_class(&self) -> StatusClass {
        match self.status {
            200..=299 => StatusClass::Success,
            300..=399 => StatusClass::Redirect,
            400..=499 => StatusClass::ClientError,
            _ => StatusClass::ServerError,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusClass {
    Success,
    Redirect,
    ClientError,
    ServerError,
}

/// Formats a byte count the way the status line shows it: `512 B`, `1.2 KB`.
pub fn format_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    // Precision loss is irrelevant for a human-readable size.
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

/// Builds the fake response the shell shows for `request`.
pub fn fake_response(request: &Request) -> Response {
    let (status, status_text) = match request.method {
        Method::Post => (201, "Created"),
        Method::Delete => (204, "No Content"),
        _ => (200, "OK"),
    };
    let body = if status == 204 {
        String::new()
    } else {
        format!(
            r#"{{
  "id": "usr_7f3a9c",
  "object": "user",
  "request": {{
    "method": "{}",
    "url": "{}"
  }},
  "name": "Ada Lovelace",
  "email": "ada@example.com",
  "roles": ["admin", "billing"],
  "settings": {{
    "theme": "dark",
    "notifications": {{
      "email": true,
      "push": false
    }}
  }},
  "created_at": "2026-12-11T09:24:13Z"
}}"#,
            request.method, request.url
        )
    };
    let headers = vec![
        KeyValue::new("content-type", "application/json; charset=utf-8"),
        KeyValue::new("content-length", body.len().to_string()),
        KeyValue::new("date", "Fri, 11 Dec 2026 09:24:13 GMT"),
        KeyValue::new("server", "fake/1.0"),
        KeyValue::new("x-request-id", "req_01JF8Z6Q2W"),
        KeyValue::new("cache-control", "no-store"),
    ];
    Response {
        status,
        status_text,
        elapsed_ms: 142,
        headers,
        body,
    }
}

fn req(id: &str, name: &str, method: Method, url: &str, query: Vec<KeyValue>, body: &str) -> Node {
    let mut headers = vec![
        KeyValue::new("Accept", "application/json"),
        KeyValue::new("Authorization", "Bearer {{token}}"),
    ];
    if !body.is_empty() {
        headers.push(KeyValue::new("Content-Type", "application/json"));
    }
    Node::Request(Request {
        id: id.into(),
        name: name.into(),
        method,
        url: url.into(),
        query,
        headers,
        body: body.into(),
    })
}

fn folder(id: &str, name: &str, children: Vec<Node>) -> Node {
    Node::Folder {
        id: id.into(),
        name: name.into(),
        children,
    }
}

/// The fake workspace the shell renders until it loads real ones.
pub fn fake_workspace() -> Vec<Node> {
    let base = "{{base_url}}";
    vec![
        folder(
            "users",
            "Users",
            vec![
                req(
                    "users.list",
                    "List users",
                    Method::Get,
                    &format!("{base}/v1/users"),
                    vec![KeyValue::new("limit", "20"), KeyValue::new("page", "1")],
                    "",
                ),
                req(
                    "users.get",
                    "Get user",
                    Method::Get,
                    &format!("{base}/v1/users/usr_7f3a9c"),
                    vec![],
                    "",
                ),
                req(
                    "users.create",
                    "Create user",
                    Method::Post,
                    &format!("{base}/v1/users"),
                    vec![],
                    "{\n  \"name\": \"Ada Lovelace\",\n  \"email\": \"ada@example.com\",\n  \"roles\": [\"admin\"]\n}",
                ),
                req(
                    "users.update",
                    "Update user",
                    Method::Patch,
                    &format!("{base}/v1/users/usr_7f3a9c"),
                    vec![],
                    "{\n  \"roles\": [\"admin\", \"billing\"]\n}",
                ),
                req(
                    "users.delete",
                    "Delete user",
                    Method::Delete,
                    &format!("{base}/v1/users/usr_7f3a9c"),
                    vec![],
                    "",
                ),
            ],
        ),
        folder(
            "billing",
            "Billing",
            vec![
                req(
                    "billing.invoices",
                    "List invoices",
                    Method::Get,
                    &format!("{base}/v1/invoices"),
                    vec![KeyValue::new("status", "open")],
                    "",
                ),
                req(
                    "billing.plan",
                    "Replace plan",
                    Method::Put,
                    &format!("{base}/v1/subscriptions/sub_42/plan"),
                    vec![],
                    "{\n  \"plan\": \"team\",\n  \"seats\": 12\n}",
                ),
                folder(
                    "billing.webhooks",
                    "Webhooks",
                    vec![req(
                        "billing.webhooks.ping",
                        "Ping endpoint",
                        Method::Post,
                        &format!("{base}/v1/webhooks/ping"),
                        vec![],
                        "{\n  \"event\": \"ping\"\n}",
                    )],
                ),
            ],
        ),
        req(
            "health",
            "Health check",
            Method::Head,
            &format!("{base}/healthz"),
            vec![],
            "",
        ),
        req(
            "cors",
            "CORS preflight",
            Method::Options,
            &format!("{base}/v1/users"),
            vec![],
            "",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_has_a_distinct_badge_tone() {
        let tones: Vec<_> = Method::ALL.iter().map(|m| m.badge_tone()).collect();
        for (i, a) in tones.iter().enumerate() {
            for b in &tones[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(Method::Get.badge_tone(), BadgeTone::Green);
        assert_eq!(Method::Delete.badge_tone(), BadgeTone::Red);
    }

    #[test]
    fn badge_labels_are_short() {
        for m in Method::ALL {
            assert!(m.badge_label().len() <= 5, "{m}");
        }
    }

    #[test]
    fn method_round_trips_through_its_name() {
        for m in Method::ALL {
            assert_eq!(Method::parse(m.as_str()), Some(m));
        }
        assert_eq!(Method::parse("get"), Some(Method::Get));
        assert_eq!(Method::parse("BREW"), None);
    }

    #[test]
    fn finds_nested_requests() {
        let ws = fake_workspace();
        let ping = find_request(&ws, "billing.webhooks.ping").map(|r| r.method);
        assert_eq!(ping, Some(Method::Post));
        assert!(
            find_request(&ws, "billing").is_none(),
            "folders are not requests"
        );
        assert!(requests(&ws).len() >= 8);
    }

    #[test]
    fn node_ids_are_unique() {
        fn walk<'a>(nodes: &'a [Node], ids: &mut Vec<&'a str>) {
            for n in nodes {
                ids.push(n.id());
                if let Node::Folder { children, .. } = n {
                    walk(children, ids);
                }
            }
        }
        let ws = fake_workspace();
        let mut ids = Vec::new();
        walk(&ws, &mut ids);
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n);
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
    }

    #[test]
    fn fake_response_matches_method() {
        let ws = fake_workspace();
        let create = find_request(&ws, "users.create").cloned();
        let create = create.map(|r| fake_response(&r));
        assert_eq!(create.as_ref().map(|r| r.status), Some(201));
        let delete = find_request(&ws, "users.delete").map(fake_response);
        assert_eq!(delete.as_ref().map(|r| r.body.is_empty()), Some(true));
        assert_eq!(delete.map(|r| r.status_class()), Some(StatusClass::Success));
    }
}
