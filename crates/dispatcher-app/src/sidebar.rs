//! The workspace tree: folders and requests with method badges, from the
//! `tree` that `workspace.open` returns.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use dispatcher_core::TreeNode;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use crate::{
    present,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, IconName, ListItem, Sizable as _,
        StyledExt as _, TreeEvent, TreeItem, TreeState,
    },
};

/// What the sidebar asks of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarEvent {
    /// The user selected a request (by click or keyboard).
    RequestSelected(SharedString),
    /// The user pressed "New request".
    NewRequest,
}

pub struct Sidebar {
    workspace_name: SharedString,
    /// The workspace the tree shows, keying `collapsed`.
    workspace_id: Option<String>,
    /// The folders (`dir:<path>` ids) the user collapsed, per workspace, for
    /// this session. Folders start expanded, so only collapses are kept.
    collapsed: HashMap<String, HashSet<SharedString>>,
    tree: Entity<TreeState>,
    /// The method of each request row, by tree item id. Folders are absent.
    methods: Rc<HashMap<SharedString, String>>,
    selected: Option<SharedString>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        // TreeState has no selection event; it notifies on every change, so
        // compare against the last selection we reported.
        cx.observe(&tree, |this: &mut Self, tree, cx| {
            let selected = tree.read(cx).selected_item().map(|item| item.id.clone());
            if selected != this.selected {
                this.selected.clone_from(&selected);
                if let Some(id) = selected.filter(|id| this.methods.contains_key(id)) {
                    cx.emit(SidebarEvent::RequestSelected(id));
                }
            }
        })
        .detach();
        cx.subscribe(&tree, |this: &mut Self, _, event: &TreeEvent, _| {
            let Some(collapsed) = this.collapsed_mut() else {
                return;
            };
            match event {
                TreeEvent::Collapsed(id) => {
                    collapsed.insert(id.clone());
                }
                TreeEvent::Expanded(id) => {
                    collapsed.remove(id);
                }
            }
        })
        .detach();
        Self {
            workspace_name: "No workspace".into(),
            workspace_id: None,
            collapsed: HashMap::new(),
            tree,
            methods: Rc::new(HashMap::new()),
            selected: None,
        }
    }

    fn collapsed_mut(&mut self) -> Option<&mut HashSet<SharedString>> {
        let id = self.workspace_id.clone()?;
        Some(self.collapsed.entry(id).or_default())
    }

    /// Replaces the tree, keeping the selection if the request still exists
    /// and the folders the user collapsed (folders that are gone are
    /// forgotten; new ones start expanded).
    pub fn set_tree(
        &mut self,
        workspace_id: &str,
        workspace_name: &str,
        nodes: &[TreeNode],
        cx: &mut Context<Self>,
    ) {
        self.workspace_id = Some(workspace_id.to_owned());
        let collapsed = self.collapsed.entry(workspace_id.to_owned()).or_default();
        retain_present(collapsed, &folder_ids(nodes));
        let mut methods = HashMap::new();
        let items = tree_items(nodes, collapsed, &mut methods);
        let keep = self.selected.clone().filter(|id| methods.contains_key(id));
        self.workspace_name = workspace_name.to_owned().into();
        self.methods = Rc::new(methods);
        // Set before the tree notifies, so re-selecting the same row is not
        // reported as a new selection.
        self.selected.clone_from(&keep);
        self.tree.update(cx, |tree, cx| {
            tree.set_items(items, cx);
            let ix = keep.as_ref().and_then(|id| tree.index_of(id));
            tree.set_selected_index(ix, cx);
        });
        cx.notify();
    }

    /// Selects the request with `id`, as if the user had clicked it.
    pub fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.tree.update(cx, |tree, cx| {
            let ix = tree.index_of(&SharedString::from(id.to_owned()));
            tree.set_selected_index(ix, cx);
        });
    }

    /// The ids of the folders the user collapsed in the open workspace.
    #[cfg(test)]
    pub fn collapsed_folders(&self) -> Vec<SharedString> {
        let mut ids: Vec<_> = self
            .workspace_id
            .as_ref()
            .and_then(|id| self.collapsed.get(id))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        ids.sort();
        ids
    }

    /// Whether the folder with tree id `id` is expanded, `None` when the
    /// tree shows no such folder.
    #[cfg(test)]
    pub fn folder_expanded(&self, id: &str, cx: &App) -> Option<bool> {
        let tree = self.tree.read(cx);
        let ix = tree.index_of(&SharedString::from(id.to_owned()))?;
        tree.entry(ix).map(|entry| entry.is_expanded())
    }

    /// Selects the folder row with tree id `id` and focuses the tree, so
    /// key presses reach it as they would after a click.
    #[cfg(test)]
    pub fn focus_folder(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.tree.update(cx, |tree, cx| {
            let ix = tree.index_of(&SharedString::from(id.to_owned()));
            tree.set_selected_index(ix, cx);
            tree.focus(window, cx);
        });
    }

    /// The labels of the visible rows, top to bottom.
    #[cfg(test)]
    pub fn row_labels(&self, cx: &App) -> Vec<String> {
        let tree = self.tree.read(cx);
        (0..)
            .map_while(|ix| tree.entry(ix))
            .map(|entry| entry.item().label.to_string())
            .collect()
    }

    /// The id of the selected tree row.
    #[cfg(test)]
    pub fn selected_row(&self, cx: &App) -> Option<SharedString> {
        self.tree
            .read(cx)
            .selected_item()
            .map(|item| item.id.clone())
    }

    #[cfg(test)]
    pub fn request_ids(&self) -> Vec<SharedString> {
        let mut ids: Vec<_> = self.methods.keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// The tree id of the folder at `path`. Folder ids get a prefix that
/// request ids can't contain, so a folder and a request never share an id.
fn folder_id(path: &str) -> SharedString {
    format!("dir:{path}").into()
}

/// Every folder id in `nodes`, at any depth.
fn folder_ids(nodes: &[TreeNode]) -> HashSet<SharedString> {
    let mut ids = HashSet::new();
    let mut stack: Vec<&TreeNode> = nodes.iter().collect();
    while let Some(node) = stack.pop() {
        if let TreeNode::Folder { path, children, .. } = node {
            ids.insert(folder_id(path));
            stack.extend(children);
        }
    }
    ids
}

/// Forgets collapsed folders that are no longer in the tree, so a folder
/// that comes back later (or a new one at that path) starts expanded.
fn retain_present(collapsed: &mut HashSet<SharedString>, present: &HashSet<SharedString>) {
    collapsed.retain(|id| present.contains(id));
}

fn tree_items(
    nodes: &[TreeNode],
    collapsed: &HashSet<SharedString>,
    methods: &mut HashMap<SharedString, String>,
) -> Vec<TreeItem> {
    nodes
        .iter()
        .map(|node| match node {
            TreeNode::Folder {
                name,
                path,
                children,
                ..
            } => {
                let id = folder_id(path);
                let expanded = !collapsed.contains(&id);
                TreeItem::new(id, name.clone())
                    .expanded(expanded)
                    .children(tree_items(children, collapsed, methods))
            }
            TreeNode::Request { id, name, method } => {
                let id: SharedString = id.to_string().into();
                methods.insert(id.clone(), method.as_str().to_owned());
                TreeItem::new(id, name.clone())
            }
        })
        .collect()
}

fn method_badge(method: &str, cx: &App) -> impl IntoElement {
    div()
        .w(px(40.))
        .flex_none()
        .whitespace_nowrap()
        .text_xs()
        .font_semibold()
        .text_color(ui::badge_color(present::badge_tone(method), cx))
        .child(present::badge_label(method).to_string())
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let methods = self.methods.clone();
        let theme = cx.theme();
        ui::v_flex()
            .size_full()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(
                ui::h_flex()
                    .h(px(36.))
                    .pl_3()
                    .pr_1()
                    .gap_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.sidebar_border)
                    .child(ui::Icon::new(IconName::LayoutDashboard).small())
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_sm()
                            .font_semibold()
                            .child(self.workspace_name.clone()),
                    )
                    .child(
                        Button::new("new-request")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New request")
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SidebarEvent::NewRequest);
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().p_1().child(ui::tree(
                &self.tree,
                move |ix, entry, _selected, _window, cx| {
                    let item = entry.item();
                    let leading = match methods.get(&item.id) {
                        Some(method) => method_badge(method, cx).into_any_element(),
                        None => ui::Icon::new(if entry.is_expanded() {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .small()
                        .text_color(cx.theme().muted_foreground)
                        .into_any_element(),
                    };
                    ListItem::new(ix)
                        .w_full()
                        .h(px(26.))
                        .rounded(cx.theme().radius)
                        .px_2()
                        .pl(px(14.) * entry.depth() + px(8.))
                        .child(
                            ui::h_flex()
                                .gap_1p5()
                                .text_sm()
                                .child(leading)
                                .child(div().truncate().child(item.label.clone())),
                        )
                },
            )))
    }
}

#[cfg(test)]
mod tests {
    use dispatcher_core::{Method, RequestId};

    use super::*;

    fn request(id: &str) -> TreeNode {
        TreeNode::Request {
            id: RequestId::new(id).unwrap(),
            name: id.to_owned(),
            method: Method::get(),
        }
    }

    fn folder(path: &str, children: Vec<TreeNode>) -> TreeNode {
        TreeNode::Folder {
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            path: path.to_owned(),
            order: Vec::new(),
            children,
        }
    }

    fn tree() -> Vec<TreeNode> {
        vec![
            folder(
                "users",
                vec![
                    folder("users/admin", vec![request("users/admin/ban")]),
                    request("users/list"),
                ],
            ),
            request("health"),
        ]
    }

    fn set(ids: &[&str]) -> HashSet<SharedString> {
        ids.iter()
            .map(|id| SharedString::from(id.to_string()))
            .collect()
    }

    #[test]
    fn folder_ids_cover_every_depth() {
        assert_eq!(folder_ids(&tree()), set(&["dir:users", "dir:users/admin"]));
    }

    #[test]
    fn collapsed_folders_that_are_gone_are_forgotten() {
        let mut collapsed = set(&["dir:users/admin", "dir:old"]);
        retain_present(&mut collapsed, &folder_ids(&tree()));
        assert_eq!(collapsed, set(&["dir:users/admin"]));
    }

    #[test]
    fn items_start_expanded_unless_collapsed() {
        let mut methods = HashMap::new();
        let items = tree_items(&tree(), &set(&["dir:users/admin"]), &mut methods);
        assert!(items[0].is_expanded(), "new folders start expanded");
        assert!(!items[0].children[0].is_expanded(), "a collapse is kept");
        assert_eq!(methods.len(), 3);
    }
}
