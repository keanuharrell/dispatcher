//! Accessibility snapshots sized for an LLM's context (ARCHITECTURE.md
//! §8d, "Actions"): `Accessibility.getFullAXTree` rendered as an indented
//! outline, one line per meaningful node, with `ref`s on interactive ones.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::Value;

/// The default `max_chars`.
pub const DEFAULT_MAX_CHARS: usize = 12_000;
/// The largest `max_chars`.
pub const MAX_MAX_CHARS: usize = 100_000;

/// Roles an agent can act on: they get a `ref`.
const INTERACTIVE: &[&str] = &[
    "button",
    "checkbox",
    "combobox",
    "link",
    "listbox",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "radio",
    "searchbox",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "textbox",
    "treeitem",
    "popupbutton",
    "textfield",
];

/// Roles that only structure the tree: their children move up a level.
const TRANSPARENT: &[&str] = &[
    "none",
    "generic",
    "genericcontainer",
    "presentation",
    "ignored",
    "linebreak",
    "inlinetextbox",
    "div",
    "section",
    "group",
    "layouttable",
    "layouttablerow",
    "layouttablecell",
    "labeltext",
    "rootwebarea",
    "webarea",
    "iframe",
];

const TEXT_ROLES: &[&str] = &["statictext", "text"];

/// Longest name or value shown.
const MAX_TEXT: usize = 200;

/// A rendered snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub text: String,
    /// How many `ref`s it has.
    pub refs: usize,
    pub truncated: bool,
}

/// The `ref` of a DOM node: `e<backendDOMNodeId>`.
pub fn node_ref(backend_node_id: i64) -> String {
    format!("e{backend_node_id}")
}

/// The backend node id of a `ref` (`e42` → 42).
pub fn parse_ref(r: &str) -> Option<i64> {
    r.trim()
        .strip_prefix('e')
        .and_then(|n| n.parse().ok())
        .filter(|n| *n > 0)
}

struct Node<'a> {
    ignored: bool,
    role: String,
    name: String,
    value: String,
    props: Vec<(&'a str, &'a Value)>,
    children: Vec<&'a str>,
    backend: Option<i64>,
}

fn text_of(v: Option<&Value>) -> String {
    match v.and_then(|v| v.get("value")) {
        Some(Value::String(s)) => s.split_whitespace().collect::<Vec<_>>().join(" "),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn parse(nodes: &[Value]) -> (Vec<&str>, HashMap<&str, Node<'_>>) {
    let mut map = HashMap::new();
    let mut order = Vec::new();
    for n in nodes {
        let Some(id) = n.get("nodeId").and_then(Value::as_str) else {
            continue;
        };
        let props = n
            .get("properties")
            .and_then(Value::as_array)
            .map(|ps| {
                ps.iter()
                    .filter_map(|p| Some((p.get("name")?.as_str()?, p.get("value")?.get("value")?)))
                    .collect()
            })
            .unwrap_or_default();
        map.insert(
            id,
            Node {
                ignored: n.get("ignored").and_then(Value::as_bool).unwrap_or(false),
                role: text_of(n.get("role")).to_ascii_lowercase(),
                name: text_of(n.get("name")),
                value: text_of(n.get("value")),
                props,
                children: n
                    .get("childIds")
                    .and_then(Value::as_array)
                    .map(|c| c.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default(),
                backend: n.get("backendDOMNodeId").and_then(Value::as_i64),
            },
        );
        order.push(id);
    }
    (order, map)
}

fn clip(s: &str) -> String {
    if s.chars().count() <= MAX_TEXT {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(MAX_TEXT - 1).collect();
        out.push('…');
        out
    }
}

/// Whether a value is a masked password (Chrome reports bullets).
fn is_masked(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| matches!(c, '•' | '*' | '●'))
}

struct Renderer<'a> {
    nodes: &'a HashMap<&'a str, Node<'a>>,
    out: String,
    refs: usize,
    max: usize,
    truncated: bool,
}

impl<'a> Renderer<'a> {
    /// All the text below `id`, if it is only text.
    fn only_text(&self, id: &str, depth: usize) -> Option<String> {
        let node = self.nodes.get(id)?;
        if depth > 0 && TEXT_ROLES.contains(&node.role.as_str()) {
            return Some(node.name.clone());
        }
        if depth > 0 && !node.ignored && !TRANSPARENT.contains(&node.role.as_str()) {
            return None;
        }
        let mut parts = Vec::new();
        for child in &node.children {
            let t = self.only_text(child, depth + 1)?;
            if !t.is_empty() {
                parts.push(t);
            }
        }
        Some(parts.join(" "))
    }

    fn line(&mut self, depth: usize, line: &str) {
        if self.truncated {
            return;
        }
        let indent = "  ".repeat(depth.min(20));
        if self.out.len() + indent.len() + line.len() + 1 > self.max {
            self.truncated = true;
            return;
        }
        let _ = writeln!(self.out, "{indent}{line}");
    }

    fn render(&mut self, id: &str, depth: usize, guard: usize) {
        if self.truncated || guard > 200 {
            return;
        }
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        let role = node.role.as_str();
        let transparent = node.ignored || TRANSPARENT.contains(&role) || role.is_empty();
        let document = matches!(role, "rootwebarea" | "webarea" | "iframe");
        if TEXT_ROLES.contains(&role) {
            if !node.name.is_empty() {
                self.line(depth, &format!("- text: {}", clip(&node.name)));
            }
            return;
        }
        if node.ignored || document || (transparent && node.name.is_empty()) {
            for child in node.children.clone() {
                self.render(child, depth, guard + 1);
            }
            return;
        }

        let interactive = INTERACTIVE.contains(&role);
        let mut line = format!("- {role}");
        if !node.name.is_empty() {
            let _ = write!(line, " {:?}", clip(&node.name));
        }
        for (name, value) in &node.props {
            match (*name, value) {
                ("level", Value::Number(n)) => {
                    let _ = write!(line, " [level={n}]");
                }
                ("checked" | "pressed", Value::String(s)) if s == "true" || s == "mixed" => {
                    let _ = write!(line, " [{name}={s}]");
                }
                (
                    "checked" | "pressed" | "selected" | "disabled" | "required",
                    Value::Bool(true),
                ) => {
                    let _ = write!(line, " [{name}]");
                }
                ("expanded", Value::Bool(b)) => {
                    line.push_str(if *b { " [expanded]" } else { " [collapsed]" });
                }
                ("focused", Value::Bool(true)) => line.push_str(" [focused]"),
                _ => {}
            }
        }
        if interactive && let Some(backend) = node.backend {
            self.refs += 1;
            let _ = write!(line, " [ref={}]", node_ref(backend));
        }
        let mut skip_children = false;
        if is_masked(&node.value) {
            line.push_str(" [password]");
        } else if !node.value.is_empty() && node.value != node.name {
            let _ = write!(line, ": {}", clip(&node.value));
        } else if node.name.is_empty() {
            // A paragraph, cell, list item…: inline its text.
            if let Some(text) = self.only_text(id, 0)
                && !text.is_empty()
            {
                let _ = write!(line, ": {}", clip(&text));
                skip_children = true;
            }
        }
        if !skip_children && !node.name.is_empty() {
            // Text that only repeats the name adds nothing.
            skip_children = self
                .only_text(id, 0)
                .is_some_and(|t| t.is_empty() || node.name.contains(&t) || t.contains(&node.name));
        }
        self.line(depth, &line);
        if !skip_children {
            for child in node.children.clone() {
                self.render(child, depth + 1, guard + 1);
            }
        }
    }
}

/// Renders the `nodes` of `Accessibility.getFullAXTree`, at most
/// `max_chars` long.
pub fn render(nodes: &[Value], max_chars: usize) -> Snapshot {
    let (order, map) = parse(nodes);
    // The root: the first node no other node lists as a child.
    let children: std::collections::HashSet<&str> = map
        .values()
        .flat_map(|n| n.children.iter().copied())
        .collect();
    let root = order.iter().find(|id| !children.contains(*id)).copied();
    let mut r = Renderer {
        nodes: &map,
        out: String::new(),
        refs: 0,
        max: max_chars.clamp(100, MAX_MAX_CHARS),
        truncated: false,
    };
    if let Some(root) = root {
        r.render(root, 0, 0);
    }
    Snapshot {
        text: r.out,
        refs: r.refs,
        truncated: r.truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: &str, role: &str, name: &str, children: &[&str], backend: Option<i64>) -> Value {
        let mut n = json!({
            "nodeId": id,
            "ignored": false,
            "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name},
            "childIds": children,
        });
        if let Some(b) = backend {
            n["backendDOMNodeId"] = json!(b);
        }
        n
    }

    fn page() -> Vec<Value> {
        let mut heading = node("3", "heading", "Example Domain", &["4"], Some(10));
        heading["properties"] =
            json!([{"name": "level", "value": {"type": "integer", "value": 1}}]);
        let mut password = node("12", "textbox", "Password", &[], Some(31));
        password["value"] = json!({"type": "string", "value": "••••••"});
        let mut email = node("11", "textbox", "Email", &[], Some(30));
        email["value"] = json!({"type": "string", "value": "ada@example.com"});
        let mut box_ = node("13", "checkbox", "Remember me", &[], Some(32));
        box_["properties"] =
            json!([{"name": "checked", "value": {"type": "tristate", "value": "true"}}]);
        vec![
            node("1", "RootWebArea", "Example", &["2"], Some(1)),
            node(
                "2",
                "generic",
                "",
                &["3", "5", "7", "9", "11", "12", "13"],
                Some(2),
            ),
            heading,
            node("4", "StaticText", "Example Domain", &[], None),
            node("5", "paragraph", "", &["6"], Some(11)),
            node(
                "6",
                "StaticText",
                "This domain is for use in   illustrative examples.",
                &[],
                None,
            ),
            node("7", "link", "More information...", &["8"], Some(20)),
            node("8", "StaticText", "More information...", &[], None),
            json!({"nodeId": "9", "ignored": true, "childIds": ["10"]}),
            node("10", "button", "Hidden child of ignored", &[], Some(21)),
            email,
            password,
            box_,
        ]
    }

    #[test]
    fn renders_an_outline_with_refs() {
        let s = render(&page(), DEFAULT_MAX_CHARS);
        assert_eq!(
            s.text,
            "- heading \"Example Domain\" [level=1]\n\
             - paragraph: This domain is for use in illustrative examples.\n\
             - link \"More information...\" [ref=e20]\n\
             - button \"Hidden child of ignored\" [ref=e21]\n\
             - textbox \"Email\" [ref=e30]: ada@example.com\n\
             - textbox \"Password\" [ref=e31] [password]\n\
             - checkbox \"Remember me\" [checked=true] [ref=e32]\n"
        );
        assert_eq!(s.refs, 5);
        assert!(!s.truncated);
    }

    #[test]
    fn password_values_never_appear() {
        let s = render(&page(), DEFAULT_MAX_CHARS);
        assert!(!s.text.contains('•'));
    }

    #[test]
    fn output_is_capped() {
        let mut nodes = vec![node(
            "root",
            "RootWebArea",
            "",
            &(0..500)
                .map(|i| Box::leak(format!("n{i}").into_boxed_str()) as &str)
                .collect::<Vec<_>>(),
            None,
        )];
        for i in 0..500 {
            nodes.push(node(
                &format!("n{i}"),
                "link",
                &format!("Link number {i}"),
                &[],
                Some(100 + i),
            ));
        }
        let s = render(&nodes, 1000);
        assert!(s.truncated);
        assert!(s.text.len() <= 1000, "{}", s.text.len());
        assert!(s.text.ends_with('\n'));
    }

    #[test]
    fn refs_round_trip() {
        assert_eq!(parse_ref(&node_ref(42)), Some(42));
        assert_eq!(parse_ref("x1"), None);
        assert_eq!(parse_ref("e0"), None);
        assert_eq!(parse_ref("e-3"), None);
    }
}
