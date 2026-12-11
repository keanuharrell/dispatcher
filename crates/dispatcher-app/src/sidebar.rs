//! The workspace tree: folders and requests with method badges, from the
//! `tree` that `workspace.open` returns.

use std::{collections::HashMap, rc::Rc};

use dispatcher_core::TreeNode;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use crate::{
    present,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, IconName, ListItem, Sizable as _,
        StyledExt as _, TreeItem, TreeState,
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
        Self {
            workspace_name: "No workspace".into(),
            tree,
            methods: Rc::new(HashMap::new()),
            selected: None,
        }
    }

    /// Replaces the tree, keeping the selection if the request still exists.
    pub fn set_tree(&mut self, workspace_name: &str, nodes: &[TreeNode], cx: &mut Context<Self>) {
        let mut methods = HashMap::new();
        let items = tree_items(nodes, &mut methods);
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

    #[cfg(test)]
    pub fn request_ids(&self) -> Vec<SharedString> {
        let mut ids: Vec<_> = self.methods.keys().cloned().collect();
        ids.sort();
        ids
    }
}

fn tree_items(nodes: &[TreeNode], methods: &mut HashMap<SharedString, String>) -> Vec<TreeItem> {
    nodes
        .iter()
        .map(|node| match node {
            // Folder ids get a prefix that request ids can't contain, so a
            // folder and a request never share an id.
            TreeNode::Folder {
                name,
                path,
                children,
            } => TreeItem::new(format!("dir:{path}"), name.clone())
                .expanded(true)
                .children(tree_items(children, methods)),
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
        .child(present::badge_label(method).to_owned())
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
