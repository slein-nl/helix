//! A panel: a tree with details, drawn over the panes, whose content comes
//! from a provider program.
//!
//! The provider is started when the panel first opens and keeps running, so
//! opening it again, searching and moving around never wait for a start.
//! It speaks JSON lines on its standard input and output.
//!
//! The window sends:
//!
//! - `{"op":"refresh"}` when the panel opens, and when the window becomes
//!   active again while it is open;
//! - `{"op":"query","text":"…"}` as the search box changes;
//! - `{"op":"select","id":"…"}` when the selection moves;
//! - `{"op":"key","key":"g","id":"…"}` for a key the panel does not use
//!   itself, `"enter"` included (on an item without children; Enter on one
//!   with children folds it). `id` is the selected item, or null.
//!
//! The provider sends:
//!
//! - `{"op":"tree","items":[ITEM…]}`, the whole tree, which replaces the last;
//! - `{"op":"detail","id":"…","lines":[LINE…]}`, newer details for an item;
//! - `{"op":"hello","search":"placeholder","hints":[["g","lazygit"],…]}`;
//! - `{"op":"status","text":"…"}`, shown at the bottom until replaced;
//! - `{"op":"notice","text":"…","level":"info|warning|error"}`, shown briefly;
//! - `{"op":"close"}`, to close the panel (after opening something, say).
//!
//! An ITEM is `{"id","label":LINE,"children":[ITEM…],"expanded":bool,
//! "detail":[LINE…]}`; only `id` and `label` are required. A LINE is a list
//! of spans, each a string or `{"text","style"}`, where the style holds
//! words like `bold`, `italic`, `dim`, `reverse` and a colour (`red`,
//! `green`, `yellow`, `blue`, `magenta`, `cyan`, `white`, or `bright_` one).
//! The window keeps what is folded and selected by id across trees.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::ops::Range;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use gpui_kit::base::input::{InputEvent, InputState};
use gpui_kit::{prelude::*, *};
use serde::Deserialize;
use serde_json::json;

use crate::theme::Theme;

pub enum PanelEvent {
    Close,
}

actions!(
    panel,
    [Up, Down, PageUp, PageDown, First, Last, Collapse, Expand, Activate, FocusSearch, Escape, ToList]
);

const LIST_CONTEXT: &str = "PanelList";
const SEARCH_CONTEXT: &str = "PanelSearch";
const PAGE: isize = 15;

/// The panel's keys. Bound in its own contexts so they win over keys the
/// window or the search box bind for themselves.
pub fn init(cx: &mut App) {
    let list = Some(LIST_CONTEXT);
    let search = Some("PanelSearch > Input");
    cx.bind_keys([
        KeyBinding::new("up", Up, list),
        KeyBinding::new("down", Down, list),
        KeyBinding::new("pageup", PageUp, list),
        KeyBinding::new("pagedown", PageDown, list),
        KeyBinding::new("home", First, list),
        KeyBinding::new("end", Last, list),
        KeyBinding::new("left", Collapse, list),
        KeyBinding::new("right", Expand, list),
        KeyBinding::new("enter", Activate, list),
        KeyBinding::new("/", FocusSearch, list),
        KeyBinding::new("escape", Escape, list),
        KeyBinding::new("escape", Escape, search),
        KeyBinding::new("down", ToList, search),
    ]);
}

impl EventEmitter<PanelEvent> for Panel {}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "SpanForm")]
pub struct Span {
    text: String,
    style: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SpanForm {
    Plain(String),
    Styled {
        text: String,
        #[serde(default)]
        style: String,
    },
}

impl From<SpanForm> for Span {
    fn from(form: SpanForm) -> Self {
        match form {
            SpanForm::Plain(text) => Span {
                text,
                style: String::new(),
            },
            SpanForm::Styled { text, style } => Span { text, style },
        }
    }
}

type Line = Vec<Span>;

#[derive(Debug, Deserialize)]
struct Item {
    id: String,
    label: Line,
    #[serde(default)]
    children: Vec<Item>,
    #[serde(default)]
    expanded: bool,
    #[serde(default)]
    detail: Vec<Line>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum FromProvider {
    Hello {
        #[serde(default)]
        search: Option<String>,
        #[serde(default)]
        hints: Vec<(String, String)>,
    },
    Tree {
        items: Vec<Item>,
    },
    Detail {
        id: String,
        lines: Vec<Line>,
    },
    Status {
        #[serde(default)]
        text: String,
    },
    Notice {
        text: String,
        #[serde(default)]
        level: String,
    },
    Close,
}

/// An item of the tree, flattened.
struct Node {
    id: String,
    label: Line,
    detail: Vec<Line>,
    expanded: bool,
    children: Vec<usize>,
}

/// A visible row: a node and its depth.
#[derive(Clone, Copy)]
struct Row {
    node: usize,
    depth: usize,
}

struct Provider {
    child: Child,
    input: ChildStdin,
}

impl Drop for Provider {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

pub struct Panel {
    command: Command,
    theme: Theme,
    provider: Option<Provider>,
    nodes: Vec<Node>,
    roots: Vec<usize>,
    rows: Vec<Row>,
    /// Folds the user changed, by id; others follow the provider.
    folds: HashMap<String, bool>,
    selected: Option<String>,
    /// Details sent after the tree, by id.
    details: HashMap<String, Vec<Line>>,
    hints: Vec<(String, String)>,
    status: String,
    notice: Option<(String, String)>,
    search: Entity<InputState>,
    list: FocusHandle,
    scroll: UniformListScrollHandle,
    received: bool,
    /// Select the first row of the next tree (it answers a new search).
    to_top: bool,
    _reader: Option<Task<()>>,
    _notice: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

const ROW_HEIGHT: f32 = 22.;
const INDENT: f32 = 18.;

impl Panel {
    /// `command` is the provider, ready to start (environment and folder set).
    pub fn new(command: Command, theme: Theme, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let mut subscriptions = vec![cx.subscribe_in(
            &search,
            window,
            |this, search, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let text = search.read(cx).value().to_string();
                    this.query(text, cx);
                }
                InputEvent::PressEnter { .. } => this.focus_list(window, cx),
                _ => {}
            },
        )];
        // Coming back to the window: what the provider shows may have moved.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh(cx);
            }
        }));
        Self {
            command,
            theme,
            provider: None,
            nodes: Vec::new(),
            roots: Vec::new(),
            rows: Vec::new(),
            folds: HashMap::new(),
            selected: None,
            details: HashMap::new(),
            hints: Vec::new(),
            status: String::new(),
            notice: None,
            search,
            list: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            received: false,
            to_top: false,
            _reader: None,
            _notice: None,
            _subscriptions: subscriptions,
        }
    }

    /// Show: start the provider if it is not running, and ask for news.
    /// Opens with the search box focused; Down or Enter moves to the list.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.provider.is_none() {
            self.start(window, cx);
        }
        self.refresh(cx);
        self.search.update(cx, |input, cx| input.focus(window, cx));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.send(json!({ "op": "refresh" }), cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = match self.command.spawn() {
            Ok(child) => child,
            Err(e) => {
                let program = self.command.get_program().to_string_lossy().into_owned();
                self.show_notice(format!("{program}: {e}"), "error", cx);
                return;
            }
        };
        let input = child.stdin.take().expect("piped");
        let output = child.stdout.take().expect("piped");
        let (lines, received) = async_channel::unbounded::<String>();
        std::thread::Builder::new()
            .name("panel-provider".into())
            .spawn(move || {
                for line in BufReader::new(output).lines() {
                    let Ok(line) = line else { break };
                    if lines.send_blocking(line).is_err() {
                        break;
                    }
                }
            })
            .ok();
        self._reader = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(line) = received.recv().await {
                let alive = this
                    .update_in(cx, |this, window, cx| this.receive(&line, window, cx))
                    .is_ok();
                if !alive {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.provider = None;
                this.show_notice("the provider stopped; it starts again on the next open".into(), "error", cx);
            });
        }));
        self.provider = Some(Provider { child, input });
        // A search typed before a restart applies again.
        let text = self.search.read(cx).value().to_string();
        if !text.is_empty() {
            self.send(json!({ "op": "query", "text": text }), cx);
        }
    }

    /// A new search: its results start at the top.
    fn query(&mut self, text: String, cx: &mut Context<Self>) {
        self.to_top = true;
        self.send(json!({ "op": "query", "text": text }), cx);
    }

    fn send(&mut self, message: serde_json::Value, cx: &mut Context<Self>) {
        let Some(provider) = &mut self.provider else {
            return;
        };
        let mut line = message.to_string();
        line.push('\n');
        if provider
            .input
            .write_all(line.as_bytes())
            .and_then(|_| provider.input.flush())
            .is_err()
        {
            self.provider = None;
            self.show_notice("the provider stopped".into(), "error", cx);
        }
    }

    fn receive(&mut self, line: &str, window: &mut Window, cx: &mut Context<Self>) {
        let message = match serde_json::from_str::<FromProvider>(line.trim_start_matches('\u{feff}')) {
            Ok(message) => message,
            Err(e) => {
                self.show_notice(format!("provider: {e}"), "error", cx);
                return;
            }
        };
        match message {
            FromProvider::Hello { search, hints } => {
                if let Some(placeholder) = search {
                    self.search.update(cx, |input, cx| {
                        input.set_placeholder(placeholder, window, cx);
                    });
                }
                self.hints = hints;
            }
            FromProvider::Tree { items } => self.set_tree(items, cx),
            FromProvider::Detail { id, lines } => {
                self.details.insert(id, lines);
            }
            FromProvider::Status { text } => self.status = text,
            FromProvider::Notice { text, level } => self.show_notice(text, &level, cx),
            FromProvider::Close => cx.emit(PanelEvent::Close),
        }
        cx.notify();
    }

    fn show_notice(&mut self, text: String, level: &str, cx: &mut Context<Self>) {
        self.notice = Some((text, level.to_owned()));
        self._notice = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                this.notice = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn set_tree(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        let selected_row = self.selected_row();
        self.nodes.clear();
        self.details.clear();
        self.roots = items.into_iter().map(|item| self.add(item)).collect();
        self.received = true;
        self.layout();
        // After a new search, the top; else the selection stays on its id,
        // failing that on its row.
        if std::mem::take(&mut self.to_top) {
            let id = self.rows.first().map(|r| self.nodes[r.node].id.clone());
            self.selected = None;
            self.select(id, cx);
        } else if self.selected_row().is_none() {
            let row = selected_row.unwrap_or(0).min(self.rows.len().saturating_sub(1));
            let id = self.rows.get(row).map(|r| self.nodes[r.node].id.clone());
            self.select(id, cx);
        }
    }

    fn add(&mut self, item: Item) -> usize {
        let index = self.nodes.len();
        self.nodes.push(Node {
            id: item.id,
            label: item.label,
            detail: item.detail,
            expanded: item.expanded,
            children: Vec::new(),
        });
        let children = item.children.into_iter().map(|c| self.add(c)).collect();
        self.nodes[index].children = children;
        index
    }

    fn is_expanded(&self, node: &Node) -> bool {
        self.folds.get(&node.id).copied().unwrap_or(node.expanded)
    }

    fn layout(&mut self) {
        fn walk(panel: &Panel, node: usize, depth: usize, rows: &mut Vec<Row>) {
            rows.push(Row { node, depth });
            let n = &panel.nodes[node];
            if panel.is_expanded(n) {
                for &child in &n.children {
                    walk(panel, child, depth + 1, rows);
                }
            }
        }
        let mut rows = Vec::new();
        for &root in &self.roots {
            walk(self, root, 0, &mut rows);
        }
        self.rows = rows;
    }

    fn selected_row(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.rows.iter().position(|r| &self.nodes[r.node].id == id)
    }

    fn select(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if id == self.selected {
            return;
        }
        self.selected = id;
        if let Some(row) = self.selected_row() {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
        if let Some(id) = self.selected.clone() {
            self.send(json!({ "op": "select", "id": id }), cx);
        }
        cx.notify();
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some(r) = self.rows.get(row) {
            let id = self.nodes[r.node].id.clone();
            self.select(Some(id), cx);
        }
    }

    fn move_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let current = self.selected_row().unwrap_or(0) as isize;
        let row = (current + delta).clamp(0, self.rows.len() as isize - 1) as usize;
        self.select_row(row, cx);
    }

    fn set_fold(&mut self, row: usize, expanded: bool, cx: &mut Context<Self>) {
        let Some(r) = self.rows.get(row).copied() else {
            return;
        };
        let node = &self.nodes[r.node];
        if node.children.is_empty() {
            return;
        }
        self.folds.insert(node.id.clone(), expanded);
        self.layout();
        cx.notify();
    }

    /// Enter or a double click: fold an item with children, else hand the
    /// provider an `enter`.
    fn activate(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(r) = self.rows.get(row).copied() else {
            return;
        };
        let node = &self.nodes[r.node];
        if node.children.is_empty() {
            let id = node.id.clone();
            self.send(json!({ "op": "key", "key": "enter", "id": id }), cx);
        } else {
            let expanded = self.is_expanded(node);
            self.set_fold(row, !expanded, cx);
        }
    }

    fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.focus(window, cx);
    }

    /// A key the panel does not use itself goes to the provider.
    fn list_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let m = keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        let Some(text) = keystroke.key_char.as_ref().filter(|t| t.chars().count() == 1) else {
            return;
        };
        let id = self.selected.clone();
        self.send(json!({ "op": "key", "key": text, "id": id }), cx);
        cx.stop_propagation();
    }

    fn collapse(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row() else { return };
        let r = self.rows[row];
        let node = &self.nodes[r.node];
        if !node.children.is_empty() && self.is_expanded(node) {
            self.set_fold(row, false, cx);
        } else if let Some(parent) = (0..row).rev().find(|&i| self.rows[i].depth < r.depth) {
            self.select_row(parent, cx);
        }
    }

    /// Esc clears the search first, then closes.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let searching = !self.search.read(cx).value().is_empty();
        if searching {
            // Setting the value from here raises no change event.
            self.search.update(cx, |input, cx| input.set_value("", window, cx));
            self.query(String::new(), cx);
            self.focus_list(window, cx);
        } else {
            cx.emit(PanelEvent::Close);
        }
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let selected = self.selected_row();
        let selected_bg = self.theme.color("panel-selected");
        let dim = self.theme.color("dim");
        range
            .filter_map(|i| {
                let row = *self.rows.get(i)?;
                let node = &self.nodes[row.node];
                let marker = match (node.children.is_empty(), self.is_expanded(node)) {
                    (true, _) => " ",
                    (false, true) => "\u{25BE}",
                    (false, false) => "\u{25B8}",
                };
                Some(
                    div()
                        .id(("panel-row", i))
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(ROW_HEIGHT))
                        .pl(px(8. + INDENT * row.depth as f32))
                        .pr(px(8.))
                        .when(selected == Some(i), |d| d.bg(rgb(selected_bg)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.focus_list(window, cx);
                                this.select_row(i, cx);
                                if event.click_count == 2 {
                                    this.activate(i, cx);
                                }
                            }),
                        )
                        .child(
                            div()
                                .w(px(16.))
                                .flex_shrink_0()
                                .text_color(rgb(dim))
                                .child(marker),
                        )
                        .child(render_line(&node.label, &self.theme))
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn detail(&self) -> &[Line] {
        let Some(row) = self.selected_row() else {
            return &[];
        };
        let node = &self.nodes[self.rows[row].node];
        self.details
            .get(&node.id)
            .map(Vec::as_slice)
            .unwrap_or(&node.detail)
    }
}

impl Render for Panel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.rows.len();
        let empty = if !self.received {
            Some("Loading\u{2026}")
        } else if count == 0 {
            Some("Nothing here")
        } else {
            None
        };
        let hints = self
            .hints
            .iter()
            .map(|(key, label)| format!("{key} {label}"))
            .collect::<Vec<_>>()
            .join("  \u{B7}  ");
        let theme = &self.theme;
        let (background, border, text, dim) = (
            theme.color("panel-background"),
            theme.color("panel-border"),
            theme.color("panel-text"),
            theme.color("dim"),
        );
        let notice = self.notice.clone().map(|(notice, level)| {
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_color(rgb(match level.as_str() {
                    "error" => theme.color("error"),
                    "warning" => theme.color("bright_yellow"),
                    _ => theme.color("bright_cyan"),
                }))
                .child(notice)
        });
        div()
            .id("panel")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(background))
            .text_color(rgb(text))
            .font_family(theme.font_family.clone())
            .text_size(px(13.))
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.escape(window, cx)))
            .on_action(cx.listener(|this, _: &ToList, window, cx| this.focus_list(window, cx)))
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(8.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(rgb(border))
                    .font_family(theme.ui_font_family.clone())
                    .key_context(SEARCH_CONTEXT)
                    .child(gpui_cn::Input::new(&self.search)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .id("panel-list")
                            .track_focus(&self.list)
                            .key_context(LIST_CONTEXT)
                            .on_key_down(cx.listener(Self::list_key))
                            .on_action(cx.listener(|this, _: &Up, _, cx| this.move_by(-1, cx)))
                            .on_action(cx.listener(|this, _: &Down, _, cx| this.move_by(1, cx)))
                            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.move_by(-PAGE, cx)))
                            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.move_by(PAGE, cx)))
                            .on_action(cx.listener(|this, _: &First, _, cx| this.select_row(0, cx)))
                            .on_action(cx.listener(|this, _: &Last, _, cx| {
                                this.select_row(this.rows.len().saturating_sub(1), cx)
                            }))
                            .on_action(cx.listener(|this, _: &Collapse, _, cx| this.collapse(cx)))
                            .on_action(cx.listener(|this, _: &Expand, _, cx| {
                                if let Some(row) = this.selected_row() {
                                    this.set_fold(row, true, cx);
                                }
                            }))
                            .on_action(cx.listener(|this, _: &Activate, _, cx| {
                                if let Some(row) = this.selected_row() {
                                    this.activate(row, cx);
                                }
                            }))
                            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                                this.search.update(cx, |input, cx| input.focus(window, cx))
                            }))
                            .flex_grow(1.)
                            .flex_basis(relative(0.6))
                            .min_w(px(0.))
                            .h_full()
                            .py(px(4.))
                            .children(empty.map(|text| {
                                div().px(px(12.)).text_color(rgb(dim)).child(text)
                            }))
                            .child(
                                uniform_list("panel-rows", count, cx.processor(|this, range, _, cx| {
                                    this.render_rows(range, cx)
                                }))
                                .track_scroll(&self.scroll)
                                .size_full(),
                            ),
                    )
                    .child(
                        div()
                            .id("panel-detail")
                            .flex_grow(1.)
                            .flex_basis(relative(0.4))
                            .min_w(px(0.))
                            .h_full()
                            .overflow_y_scroll()
                            .border_l_1()
                            .border_color(rgb(border))
                            .px(px(12.))
                            .py(px(8.))
                            .children(self.detail().iter().map(|line| {
                                div().min_h(px(18.)).child(styled_line(line, theme))
                            })),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .gap(px(16.))
                    .px(px(10.))
                    .py(px(4.))
                    .border_t_1()
                    .border_color(rgb(border))
                    .font_family(theme.ui_font_family.clone())
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(rgb(dim))
                            .child(format!("/ search  \u{B7}  Esc close  \u{B7}  {hints}")),
                    )
                    .children(notice)
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_color(rgb(dim))
                            .child(self.status.clone()),
                    ),
            )
    }
}

impl Focusable for Panel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.list.clone()
    }
}

/// One line of spans as one text, which wraps where its container lets it.
fn styled_line(line: &[Span], theme: &Theme) -> StyledText {
    let (text_color, dim_color, background) = (
        theme.color("panel-text"),
        theme.color("dim"),
        theme.color("panel-background"),
    );
    let mut text = String::new();
    let mut highlights = Vec::new();
    for span in line {
        let start = text.len();
        text.push_str(&span.text);
        let look = Look::parse(&span.style, theme);
        let mut color = look.color.unwrap_or(text_color);
        if look.dim {
            color = look.color.map(|c| dim(c, background)).unwrap_or(dim_color);
        }
        let mut style = HighlightStyle::default();
        if look.reverse {
            style.background_color = Some(rgb(color).into());
            style.color = Some(rgb(background).into());
        } else {
            style.color = Some(rgb(color).into());
        }
        if look.bold {
            style.font_weight = Some(FontWeight::BOLD);
        }
        if look.italic {
            style.font_style = Some(FontStyle::Italic);
        }
        highlights.push((start..text.len(), style));
    }
    StyledText::new(text).with_highlights(highlights)
}

/// A tree row's label: one line, clipped.
fn render_line(line: &[Span], theme: &Theme) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .whitespace_nowrap()
        .child(styled_line(line, theme))
}

#[derive(Default)]
struct Look {
    color: Option<u32>,
    bold: bool,
    italic: bool,
    dim: bool,
    reverse: bool,
}

impl Look {
    fn parse(style: &str, theme: &Theme) -> Self {
        let mut look = Look::default();
        for word in style.split_whitespace() {
            match word {
                "bold" => look.bold = true,
                "italic" => look.italic = true,
                "dim" => look.dim = true,
                "reverse" => look.reverse = true,
                color => look.color = theme.named(color).or(look.color),
            }
        }
        look
    }
}

/// A colour a third of the way to the background.
fn dim(color: u32, background: u32) -> u32 {
    let mix = |shift: u32| {
        let c = (color >> shift) & 0xFF;
        let b = (background >> shift) & 0xFF;
        (c * 2 / 3 + b / 3) << shift
    };
    mix(16) | mix(8) | mix(0)
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;

    #[test]
    fn messages_parse() {
        let tree: FromProvider = serde_json::from_str(
            r#"{"op":"tree","items":[{"id":"a","label":["x",{"text":"y","style":"bold red"}],
                "children":[{"id":"b","label":["z"]}],"expanded":true}]}"#,
        )
        .unwrap();
        let FromProvider::Tree { items } = tree else {
            panic!("not a tree")
        };
        assert_eq!(items[0].label[1].style, "bold red");
        assert_eq!(items[0].children[0].id, "b");
        let hello: FromProvider =
            serde_json::from_str(r#"{"op":"hello","search":"Find","hints":[["g","lazygit"]]}"#)
                .unwrap();
        assert!(matches!(hello, FromProvider::Hello { hints, .. } if hints[0].0 == "g"));
        let look = Look::parse("bold bright_magenta", &Theme::default());
        assert!(look.bold && look.color == Some(0xF27AF2));
    }
}
