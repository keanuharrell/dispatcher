//! The workspace tree: folders and requests with method badges.

use std::{collections::HashMap, rc::Rc};

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use crate::{
    model::{Method, Node},
    ui::{
        self, ActiveTheme as _, IconName, ListItem, Sizable as _, StyledExt as _, TreeItem,
        TreeState,
    },
};

/// Emitted when the user selects a request (by click or keyboard).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarEvent {
    RequestSelected(SharedString),
}

pub struct Sidebar {
    workspace_name: SharedString,
    tree: Entity<TreeState>,
    /// The method of each request row, by tree item id. Folders are absent.
    methods: Rc<HashMap<SharedString, Method>>,
    selected: Option<SharedString>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(workspace_name: &str, nodes: &[Node], cx: &mut Context<Self>) -> Self {
        let mut methods = HashMap::new();
        let items = tree_items(nodes, &mut methods);
        let tree = cx.new(|cx| TreeState::new(cx).items(items));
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
            workspace_name: workspace_name.to_owned().into(),
            tree,
            methods: Rc::new(methods),
            selected: None,
        }
    }

    /// Selects the request with `id`, as if the user had clicked it.
    pub fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.tree.update(cx, |tree, cx| {
            let ix = tree.index_of(&SharedString::from(id.to_owned()));
            tree.set_selected_index(ix, cx);
        });
    }

    #[cfg(test)]
    pub fn selected(&self) -> Option<&SharedString> {
        self.selected.as_ref()
    }
}

fn tree_items(nodes: &[Node], methods: &mut HashMap<SharedString, Method>) -> Vec<TreeItem> {
    nodes
        .iter()
        .map(|node| match node {
            Node::Folder { id, name, children } => TreeItem::new(id.clone(), name.clone())
                .expanded(true)
                .children(tree_items(children, methods)),
            Node::Request(r) => {
                methods.insert(r.id.clone().into(), r.method);
                TreeItem::new(r.id.clone(), r.name.clone())
            }
        })
        .collect()
}

fn method_badge(method: Method, cx: &App) -> impl IntoElement {
    div()
        .w(px(40.))
        .flex_none()
        .whitespace_nowrap()
        .text_xs()
        .font_semibold()
        .text_color(ui::badge_color(method.badge_tone(), cx))
        .child(method.badge_label())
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
                    .px_3()
                    .gap_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.sidebar_border)
                    .child(ui::Icon::new(IconName::LayoutDashboard).small())
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(self.workspace_name.clone()),
                    ),
            )
            .child(div().flex_1().min_h_0().p_1().child(ui::tree(
                &self.tree,
                move |ix, entry, _selected, _window, cx| {
                    let item = entry.item();
                    let leading = match methods.get(&item.id) {
                        Some(method) => method_badge(*method, cx).into_any_element(),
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
