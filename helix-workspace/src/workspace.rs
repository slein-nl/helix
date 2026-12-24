//! Tabs of split and stacked terminal panes, parked panes, the session
//! bar, pickers, key bindings and the control requests that drive them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_cn::terminal::{
    Engine, EngineOptions, FrameHandle, FrameSink, FrameSource, LocalPty, LocalTerminalOptions,
    ShellIntegration, StartOptions, TerminalConfig, TerminalEvent, TerminalState, TerminalStatus,
    WorkingDirectory, frame::CursorShape,
};
use gpui_cn::{CommandDialog, CommandEvent, CommandItem, CommandState};
use gpui_kit::{prelude::*, *};
use hx_workspace::{
    Direction, EditorInfo, Foreground, Listing, PANE_ENV, PaneId, PaneInfo, Placement, Request,
    Response, SOCKET_ENV, StackInfo, StackOp, TabInfo, TextPos, TextRange,
};
use serde_json::Value;

use crate::config::{Builtin, Config, KeyAction, Pick, PickSource, fill};
use crate::helix::{HelixLaunch, HelixPane};
use crate::ide;
use crate::panel::{Panel, PanelEvent};
use crate::pshost::{self, PsHost};
use crate::session::{Saved, SavedPane, SavedTab};
use crate::theme::{Cursor, Theme};
use crate::layout::{Axis, Node};

// A PTY carries text. Paste a local path so attachment-aware clients can open the
// image themselves. The pane owns the file until its process has finished.
fn clipboard_image_path(image: &gpui_kit::Image) -> std::io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("hx-clipboard-")
        .suffix(&format!(".{}", image.format.extension()))
        .tempfile()?;
    file.write_all(&image.bytes)?;
    Ok(file.into_temp_path())
}

pub type Ask = (Request, async_channel::Sender<Response>);

/// What a pane shows: a program in a terminal, or Helix drawn natively.
#[derive(Clone)]
enum PaneView {
    Terminal(Entity<TerminalState>),
    Helix(Entity<HelixPane>),
}

impl PaneView {
    fn alive(&self, cx: &App) -> bool {
        !matches!(
            self.status(cx),
            TerminalStatus::Exited(_) | TerminalStatus::Failed(_)
        ) && !self.is_closed(cx)
    }

    fn close(&self, cx: &mut App) {
        match self {
            Self::Terminal(t) => t.update(cx, |t, cx| t.close(cx)),
            Self::Helix(h) => h.update(cx, |h, _| h.close()),
        }
    }

    fn set_visible(&self, visible: bool, cx: &mut App) {
        if let Self::Terminal(t) = self {
            t.update(cx, |t, cx| t.set_visible(visible, cx));
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = match self {
            Self::Terminal(t) => t.read(cx).focus_handle().clone(),
            Self::Helix(h) => h.read(cx).focus_handle().clone(),
        };
        handle.focus(window, cx);
    }

    fn title(&self, cx: &App) -> String {
        match self {
            Self::Terminal(t) => t.read(cx).title().to_string(),
            Self::Helix(h) => h.read(cx).title().to_string(),
        }
    }

    fn status(&self, cx: &App) -> TerminalStatus {
        match self {
            Self::Terminal(t) => t.read(cx).status().clone(),
            Self::Helix(h) => h.read(cx).status().clone(),
        }
    }

    fn is_closed(&self, cx: &App) -> bool {
        match self {
            Self::Terminal(t) => t.read(cx).is_closed(),
            Self::Helix(h) => h.read(cx).is_closed(),
        }
    }

    fn cwd(&self, cx: &App) -> Option<PathBuf> {
        match self {
            Self::Terminal(t) => t.read(cx).cwd().map(Into::into),
            Self::Helix(_) => None,
        }
    }

    fn foreground(&self, cx: &App) -> Option<Foreground> {
        match self {
            Self::Terminal(t) => t.read(cx).foreground().map(|f| Foreground {
                pid: f.pid(),
                name: f.name().to_owned(),
                shell: f.is_shell(),
            }),
            Self::Helix(_) => None,
        }
    }

    fn send_text(&self, text: String, cx: &mut App) {
        match self {
            Self::Terminal(t) => t.update(cx, |t, cx| t.send_text(text, cx)),
            Self::Helix(h) => h.update(cx, |h, _| h.send_text(text)),
        }
    }

    fn text(&self, cx: &App) -> String {
        match self {
            Self::Terminal(t) => t.read(cx).frame().text(),
            Self::Helix(h) => h.read(cx).text(),
        }
    }

    fn any_view(&self) -> AnyView {
        match self {
            Self::Terminal(t) => AnyView::from(t.clone()),
            Self::Helix(h) => AnyView::from(h.clone()),
        }
    }
}

/// Copy only the fields the profile has designated for a new editor.
fn editor_metadata(meta: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    meta.iter()
        .filter_map(|(key, value)| {
            Some((key.strip_prefix("editor-meta.")?.to_owned(), value.clone()))
        })
        .collect()
}

struct Pane {
    view: PaneView,
    launch: Launch,
    /// What to run instead of `launch` when restoring.
    restore: Option<Vec<String>>,
    /// What scripts said about the program in this pane. It belongs to the
    /// pane, not its tab, so it survives parking and moving the pane.
    session: Session,
    /// Closed along with this pane.
    owner: Option<PaneId>,
    label: String,
    meta: BTreeMap<String, String>,
    pasted_images: Vec<tempfile::TempPath>,
    _events: Subscription,
}

#[derive(Default)]
struct Session {
    title: String,
    repo: String,
    summary: String,
    status: String,
    /// The clock when last prompted, 0 for never.
    prompted: u64,
}

impl Session {
    fn is_set(&self) -> bool {
        self.prompted != 0
            || [&self.title, &self.repo, &self.summary, &self.status]
                .iter()
                .any(|v| !v.is_empty())
    }
}

struct Tab {
    id: u64,
    root: Node,
    focused: PaneId,
    zoomed: Option<PaneId>,
    attention: bool,
    /// The clock when created; a pane's prompt makes its tab more recent.
    created: u64,
}

impl Tab {
    fn show_editor(
        &mut self,
        editor: PaneId,
        restore: bool,
        width: f32,
        terminal: Option<(PaneId, f32)>,
    ) {
        if restore || !self.root.contains(editor) {
            self.root = self.root.editor_right(editor, width, terminal);
        }
        self.root.reveal(editor);
        if !restore || !self.root.visible_panes().contains(&self.focused) {
            self.focused = editor;
        }
        if restore || self.zoomed != Some(editor) {
            self.zoomed = None;
        }
    }
}

enum Choice {
    Run(Vec<String>),
    Tab(u64),
    Member(PaneId),
}

struct Picker {
    state: Entity<CommandState>,
    choices: Vec<Choice>,
    _events: Subscription,
    loading: Option<Task<()>>,
}

pub struct Workspace {
    panes: BTreeMap<PaneId, Pane>,
    tabs: Vec<Tab>,
    active: Option<u64>,
    next_pane: PaneId,
    next_tab: u64,
    clock: u64,
    launch_dir: PathBuf,
    socket: PathBuf,
    settings: Config,
    terminal_config: TerminalConfig,
    picker: Option<Picker>,
    folders: Option<(Entity<crate::folder_picker::FolderPicker>, Subscription)>,
    /// Panels by provider command; they keep running while closed.
    panels: HashMap<Vec<String>, (Entity<Panel>, Subscription)>,
    /// The panel shown over the panes.
    panel: Option<Entity<Panel>>,
    /// Whether one is: for wheel handlers of the panes under it.
    panel_shown: Rc<Cell<bool>>,
    /// Focus the active pane at the next render, once a picker has gone.
    refocus: bool,
    /// A problem to show on the status line for a while.
    notice: Option<String>,
    _notice: Option<Task<()>>,
    /// Where each split of the active tab was laid out, by its path from
    /// the root, for turning a divider drag into a ratio.
    split_bounds: Rc<RefCell<HashMap<Vec<bool>, Bounds<Pixels>>>>,
    /// The divider being dragged: its tab and its split's path.
    drag: Option<(u64, Vec<bool>, Axis)>,
    session: Option<PathBuf>,
    /// The pending save, which a newer change replaces.
    saving: Option<Task<()>>,
    /// Wheel movement not yet sent to a program that reads the mouse, by
    /// pane (see `wheel_step`).
    wheel: Rc<RefCell<HashMap<PaneId, Rc<Cell<f32>>>>>,
    /// Where the session bar is scrolled to, when its cards overflow.
    bar_scroll: ScrollHandle,
    /// The tab whose card was last scrolled into view.
    bar_revealed: Cell<Option<u64>>,
    /// The repo strip under the window buttons: its scroll, and the member
    /// last scrolled into view.
    strip_scroll: ScrollHandle,
    strip_revealed: Cell<Option<PaneId>>,
    /// When each stack member (by its first pane) was last shown, for the
    /// stack picker's order; and each stack's shown member, to notice changes.
    shown_at: HashMap<PaneId, u64>,
    shown_now: HashMap<(u64, String), PaneId>,
    shown_clock: u64,
    /// Answers control requests from other threads, for the IDE servers.
    requester: ide::Requester,
    /// Each terminal pane's IDE server, which Claude Code connects to.
    ide: HashMap<PaneId, ide::Server>,
    /// Where bindings' PowerShell scripts run, when the config says so.
    powershell: Option<PsHost>,
    _requests: Task<()>,
}

/// What the first tab runs, unless a saved session is restored.
pub enum Startup {
    Folder { dir: PathBuf, fresh: bool },
    Picker { fresh: bool, selected_profile: std::sync::mpsc::Sender<std::process::Child> },
    Program { argv: Vec<String>, cwd: Option<PathBuf>, session: Option<PathBuf>, fresh: bool },
}

/// How a pane was started, to start it again on restore.
#[derive(Clone)]
struct Launch {
    argv: Vec<String>,
    cwd: PathBuf,
    helix: bool,
}

impl Workspace {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        launch_dir: PathBuf,
        socket: PathBuf,
        settings: Config,
        startup: Startup,
        terminal_config: TerminalConfig,
        requests: async_channel::Receiver<Ask>,
        requester: ide::Requester,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let _requests = cx.spawn_in(window, async move |this, cx| {
            while let Ok((request, reply)) = requests.recv().await {
                let response = this
                    .update_in(cx, |this, window, cx| this.handle(request, window, cx))
                    .unwrap_or_else(|_| Response::error("the window is closing"));
                let _ = reply.send(response).await;
            }
        });
        let powershell = settings.powershell_host.then(|| {
            let host = PsHost::new();
            host.warm();
            host
        });
        let notice = (!settings.errors.is_empty())
            .then(|| format!("config: {}", settings.errors.join("; ")));
        let mut this = Self {
            panes: BTreeMap::new(),
            tabs: Vec::new(),
            active: None,
            next_pane: 1,
            next_tab: 1,
            clock: 0,
            launch_dir,
            socket,
            settings,
            terminal_config,
            picker: None,
            folders: None,
            panels: HashMap::new(),
            panel: None,
            panel_shown: Rc::default(),
            refocus: false,
            notice: None,
            _notice: None,
            split_bounds: Rc::default(),
            drag: None,
            session: None,
            saving: None,
            wheel: Rc::default(),
            bar_scroll: ScrollHandle::new(),
            bar_revealed: Cell::new(None),
            strip_scroll: ScrollHandle::new(),
            strip_revealed: Cell::new(None),
            shown_at: HashMap::new(),
            shown_now: HashMap::new(),
            shown_clock: 0,
            requester,
            ide: HashMap::new(),
            powershell,
            _requests,
        };
        match startup {
            Startup::Folder { dir, fresh } => this.open_folder(dir, fresh, window, cx),
            Startup::Picker { fresh, selected_profile } => this.choose_folder(fresh, selected_profile, window, cx),
            Startup::Program { argv, cwd, session, fresh } => {
                this.session = session;
                if !this.restore_session(fresh, window, cx) {
                    let pane = this.spawn(cwd, argv, window, cx);
                    this.add_tab(pane);
                }
                this.changed(true, window, cx);
            }
        }
        if let Some(notice) = notice {
            this.show_notice(notice, cx);
        }
        this
    }

    /// Show a problem on the status line, cleared after ten seconds.
    fn show_notice(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice = Some(text);
        self._notice = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(10))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn restore_session(&mut self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        !fresh && self.session.as_deref().and_then(crate::session::load)
            .is_some_and(|saved| self.restore(saved, window, cx))
    }

    fn open_folder(&mut self, dir: PathBuf, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = crate::folders::remember(&dir) {
            self.show_notice(format!("Cannot save recent folders: {e}"), cx);
        }
        self.folders = None;
        self.session = self.settings.restore.then(|| crate::folders::session_file(&dir));
        self.launch_dir = dir;
        if self.restore_session(fresh, window, cx) {
            self.changed(true, window, cx);
            return;
        }

        let editor = self.spawn_helix(None, vec![".".into()], window, cx);
        self.add_tab(editor);
        self.changed(true, window, cx);
    }

    fn choose_folder(&mut self, fresh: bool, selected_profile: std::sync::mpsc::Sender<std::process::Child>, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.new(|cx| crate::folder_picker::FolderPicker::new(
            self.launch_dir.clone(), self.settings.theme.clone(), window, cx,
        ));
        let events = cx.subscribe_in(&picker, window, move |this, _, dir: &PathBuf, window, cx| {
            let root = match crate::folders::root(dir) {
                Ok(root) => root,
                Err(e) => {
                    this.show_notice(format!("Cannot open {}: {e}", dir.display()), cx);
                    return;
                }
            };
            match crate::folders::launch_profile(&this.settings, &root, fresh) {
                Ok(Some(child)) => {
                    // The launcher owns the new window. Keep its process attached
                    // to the original caller after retiring the empty picker.
                    let _ = selected_profile.send(child);
                    this.close_all(cx);
                    cx.quit();
                }
                Ok(None) => this.open_folder(root, fresh, window, cx),
                Err(e) => this.show_notice(e.to_string(), cx),
            }
        });
        self.folders = Some((picker, events));
    }

    // ---------- session ----------

    /// Start the saved panes again and rebuild their tabs. False when
    /// nothing could be restored.
    fn restore(&mut self, saved: Saved, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut ids = HashMap::new();
        // Prompt and tab order come back as the same order of new clock values.
        let mut order: Vec<u64> = saved
            .panes
            .iter()
            .map(|p| p.prompted)
            .chain(saved.tabs.iter().map(|t| t.created))
            .filter(|&v| v != 0)
            .collect();
        order.sort_unstable();
        order.dedup();
        let base = self.clock;
        let tick = |v: u64| match v {
            0 => 0,
            v => base + 1 + order.binary_search(&v).unwrap_or(0) as u64,
        };
        for p in &saved.panes {
            let cwd = p.cwd.clone().filter(|dir| dir.is_dir());
            let id = if p.helix {
                self.spawn_helix(cwd, p.argv.clone(), window, cx)
            } else {
                self.spawn(cwd, p.argv.clone(), window, cx)
            };
            ids.insert(p.id, id);
            let pane = self.panes.get_mut(&id).unwrap();
            pane.label = p.label.clone();
            pane.meta = p.meta.clone();
            pane.session.title = p.title.clone();
            pane.session.repo = p.repo.clone();
            pane.session.summary = p.summary.clone();
            pane.session.prompted = tick(p.prompted);
        }
        for p in &saved.panes {
            let owner = p.owner.and_then(|o| ids.get(&o).copied());
            self.panes.get_mut(&ids[&p.id]).unwrap().owner = owner;
        }
        self.clock = base + order.len() as u64 + 1;
        let map = |old: PaneId| ids.get(&old).copied();
        for (index, saved_tab) in saved.tabs.iter().enumerate() {
            let Some(root) = saved_tab.root.remap(&map) else {
                continue;
            };
            let id = self.next_tab;
            self.next_tab += 1;
            let visible = root.visible_panes();
            let focused = map(saved_tab.focused)
                .filter(|f| visible.contains(f))
                .unwrap_or(visible[0]);
            self.tabs.push(Tab {
                id,
                root,
                focused,
                zoomed: saved_tab.zoomed.and_then(map),
                attention: false,
                created: tick(saved_tab.created).max(1),
            });
            if saved.active == Some(index) {
                self.active = Some(id);
            }
        }
        !self.tabs.is_empty()
    }

    fn snapshot(&self, cx: &App) -> Saved {
        // Panes whose program ended are not started again.
        let ended = |p: &Pane| {
            matches!(
                p.view.status(cx),
                TerminalStatus::Exited(_) | TerminalStatus::Failed(_)
            )
        };
        let panes = self
            .panes
            .iter()
            .filter(|(_, p)| !ended(p))
            .map(|(&id, p)| SavedPane {
                id,
                argv: p.restore.clone().unwrap_or_else(|| p.launch.argv.clone()),
                cwd: Some(p.launch.cwd.clone()),
                helix: p.launch.helix,
                owner: p.owner,
                label: p.label.clone(),
                meta: p.meta.clone(),
                title: p.session.title.clone(),
                repo: p.session.repo.clone(),
                summary: p.session.summary.clone(),
                prompted: p.session.prompted,
            })
            .collect();
        let tabs: Vec<SavedTab> = self
            .tabs
            .iter()
            .map(|t| SavedTab {
                root: t.root.clone(),
                focused: t.focused,
                zoomed: t.zoomed,
                created: t.created,
            })
            .collect();
        Saved {
            panes,
            active: self.active_index(),
            tabs,
            ..Saved::default()
        }
    }

    /// Save the arrangement shortly, once a burst of changes settles.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.session.clone() else {
            return;
        };
        self.saving = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            let Ok(saved) = this.update(cx, |this, cx| this.snapshot(cx)) else {
                return;
            };
            cx.background_executor()
                .spawn(async move { crate::session::store(&path, saved) })
                .await
                .ok();
        }));
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn spawn(
        &mut self,
        cwd: Option<PathBuf>,
        argv: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let id = self.next_pane;
        self.next_pane += 1;

        let cwd = cwd.unwrap_or_else(|| self.launch_dir.clone());
        let mut options = LocalTerminalOptions::default()
            .with_cwd(WorkingDirectory::Path(cwd.clone()))
            .with_abnormal_exit_runtime(std::time::Duration::ZERO)
            .with_env(SOCKET_ENV, self.socket.to_string_lossy().into_owned())
            .with_env(PANE_ENV, id.to_string());
        if let Some(path) = path_with_exe_dir() {
            options = options.with_env("PATH", path);
        }
        match ide::Server::start(id, &cwd, self.requester.clone()) {
            Ok(server) => {
                for (name, value) in ide::env(&server) {
                    options = options.with_env(name, value);
                }
                self.ide.insert(id, server);
            }
            Err(e) => self.show_notice(format!("no IDE connection for pane {id}: {e}"), cx),
        }
        let argv = if argv.is_empty() {
            self.shell()
        } else {
            argv
        };
        if let Some((program, args)) = argv.split_first() {
            options = options
                .with_program(program, args.to_vec())
                .with_shell_integration(ShellIntegration::None)
                .with_login(false);
        }
        let launch = Launch {
            argv,
            cwd,
            helix: false,
        };

        let config = self.terminal_config.clone();
        let engine = Engine::new(LocalPty::new(options), EngineOptions::default())
            .with_abnormal_exit_runtime(std::time::Duration::ZERO);
        let shape = match self.settings.theme.cursor {
            Cursor::Bar => CursorShape::Bar,
            Cursor::Block => CursorShape::Block,
            Cursor::Underline => CursorShape::Underline,
        };
        let source = DefaultCursor(engine, shape);
        let terminal = cx.new(|cx| {
            let mut terminal = TerminalState::new(source, config, window, cx);
            // File links open in the tab's editor (see `open_link`).
            terminal.set_host_links(true);
            terminal
        });
        self.add_pane(id, PaneView::Terminal(terminal), launch, window, cx);
        id
    }

    /// Helix drawn by the window: an `hx-pane` process given `args`.
    fn spawn_helix(
        &mut self,
        cwd: Option<PathBuf>,
        args: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let id = self.next_pane;
        self.next_pane += 1;

        let cwd = cwd.unwrap_or_else(|| self.launch_dir.clone());
        let (program, mut leading) = match self.settings.helix.split_first() {
            Some((program, rest)) => (PathBuf::from(program), rest.to_vec()),
            None => (default_hx_pane(), Vec::new()),
        };
        leading.extend(args.iter().cloned());
        let mut env = BTreeMap::from([
            (SOCKET_ENV.to_owned(), self.socket.to_string_lossy().into_owned()),
            (PANE_ENV.to_owned(), id.to_string()),
        ]);
        if let Some(path) = path_with_exe_dir() {
            env.insert("PATH".into(), path);
        }
        let title = format!(
            "hx {}",
            cwd.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())
        );
        let record = Launch {
            argv: args,
            cwd: cwd.clone(),
            helix: true,
        };
        let launch = HelixLaunch {
            program,
            args: leading,
            cwd,
            env,
            title,
        };
        let appearance = self.terminal_config.appearance().clone();
        let colors = self.terminal_config.colors().clone();
        let helix = cx.new(|cx| HelixPane::new(launch, &appearance, colors, window, cx));
        self.add_pane(id, PaneView::Helix(helix), record, window, cx);
        id
    }

    fn add_pane(
        &mut self,
        id: PaneId,
        view: PaneView,
        launch: Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let on_event = move |this: &mut Self, event: &TerminalEvent, window: &mut Window, cx: &mut Context<Self>| {
            this.terminal_event(id, event, window, cx)
        };
        let _events = match &view {
            PaneView::Terminal(t) => cx.subscribe_in(t, window, move |this, _, e, w, cx| on_event(this, e, w, cx)),
            PaneView::Helix(h) => cx.subscribe_in(h, window, move |this, _, e, w, cx| on_event(this, e, w, cx)),
        };
        self.panes.insert(
            id,
            Pane {
                view,
                launch,
                restore: None,
                session: Session::default(),
                owner: None,
                label: String::new(),
                meta: BTreeMap::new(),
                pasted_images: Vec::new(),
                _events,
            },
        );
    }

    /// The configured shell, else the platform's.
    fn shell(&self) -> Vec<String> {
        if !self.settings.shell.is_empty() {
            self.settings.shell.clone()
        } else if cfg!(windows) {
            vec!["powershell.exe".into(), "-NoLogo".into()]
        } else {
            Vec::new()
        }
    }

    fn add_tab(&mut self, pane: PaneId) -> u64 {
        let id = self.next_tab;
        self.next_tab += 1;
        let created = self.tick();
        self.tabs.push(Tab {
            id,
            root: Node::Leaf(pane),
            focused: pane,
            zoomed: None,
            attention: false,
            created,
        });
        self.active = Some(id);
        id
    }

    fn tab_of(&self, pane: PaneId) -> Option<usize> {
        self.tabs.iter().position(|t| t.root.contains(pane))
    }

    fn active_index(&self) -> Option<usize> {
        self.tabs.iter().position(|t| Some(t.id) == self.active)
    }

    fn focused_pane(&self) -> Option<PaneId> {
        self.active_index().map(|i| self.tabs[i].focused)
    }

    /// Note which member each stack shows now, stamping the ones that just
    /// came into view.
    fn note_shown(&mut self) {
        for tab in &self.tabs {
            for (name, members, current) in tab.root.stacks() {
                let Some(&pane) = members.get(current).and_then(|m| m.first()) else {
                    continue;
                };
                let key = (tab.id, name);
                if self.shown_now.get(&key) != Some(&pane) {
                    self.shown_clock += 1;
                    self.shown_at.insert(pane, self.shown_clock);
                    self.shown_now.insert(key, pane);
                }
            }
        }
    }

    /// Tab indices in session-bar order: most recent first.
    fn bar_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.tabs.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.recency(&self.tabs[i])));
        order
    }

    fn recency(&self, tab: &Tab) -> u64 {
        tab.root
            .panes()
            .iter()
            .filter_map(|id| self.panes.get(id))
            .map(|p| p.session.prompted)
            .fold(tab.created, u64::max)
    }

    /// The session a tab's card shows: the focused pane's, else the first
    /// pane's that has one.
    fn session(&self, tab: &Tab) -> Option<&Session> {
        std::iter::once(tab.focused)
            .chain(tab.root.panes())
            .filter_map(|id| self.panes.get(&id))
            .map(|p| &p.session)
            .find(|s| s.is_set())
    }

    fn activate_tab(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.attention = false;
            self.active = Some(tab.id);
        }
    }

    /// Take `pane` out of its tab, removing the tab when it empties.
    fn detach(&mut self, pane: PaneId) {
        let Some(index) = self.tab_of(pane) else {
            return;
        };
        let tab = &mut self.tabs[index];
        let root = std::mem::replace(&mut tab.root, Node::Leaf(0));
        match root.without(pane) {
            Some(root) => {
                tab.root = root;
                if tab.zoomed == Some(pane) {
                    tab.zoomed = None;
                }
                if tab.focused == pane {
                    tab.focused = tab.root.visible_panes()[0];
                }
            }
            None => {
                let id = self.tabs.remove(index).id;
                if self.active == Some(id) {
                    self.active = self.bar_order().first().map(|&i| self.tabs[i].id);
                }
            }
        }
    }

    /// Mention the tab's editor selection to its agent (`@file#L40-52` in
    /// Claude Code's prompt) and focus the agent. The editor is the focused
    /// pane when it is Helix; the agent is the focused pane when it has one
    /// connected, else the tab's agent on screen or shown last.
    fn mention_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_index() else {
            return;
        };
        let focused = self.tabs[index].focused;
        let agent = self.tabs[index]
            .root
            .panes()
            .into_iter()
            .filter(|id| self.ide.get(id).is_some_and(ide::Server::connected))
            .max_by_key(|id| {
                let visible = self.tabs[index].root.visible_panes().contains(id);
                (*id == focused, visible, self.shown_at.get(id).copied().unwrap_or(0))
            });
        let Some(agent) = agent else {
            self.show_notice("no Claude Code in this tab is connected to the window".into(), cx);
            return;
        };
        let editor = match self.editor_for(focused, None, cx) {
            Ok(editor) => editor,
            Err(_) => match self.editor_for(agent, None, cx) {
                Ok(editor) => editor,
                Err(e) => return self.show_notice(e, cx),
            },
        };
        let PaneView::Helix(helix) = &self.panes[&editor].view else {
            unreachable!("editor_for returns Helix panes");
        };
        let state = helix.read(cx).state().cloned();
        let Some((path, range)) = state.and_then(|state| {
            let range = state.selections.get(state.primary as usize).copied()?;
            Some((PathBuf::from(state.path?), range))
        }) else {
            return self.show_notice("the editor has no file open".into(), cx);
        };
        // A selection of whole lines ends at the start of the next one.
        let last = if range.end.column == 0 && range.end.line > range.start.line {
            range.end.line - 1
        } else {
            range.end.line
        };
        if !self.ide[&agent].mention(&path, range.start.line, last) {
            return self.show_notice("the agent has disconnected".into(), cx);
        }
        let tab = &mut self.tabs[index];
        tab.focused = agent;
        if tab.zoomed.is_some_and(|z| z != agent) {
            tab.zoomed = None;
        }
        self.changed(true, window, cx);
    }

    /// Close `pane` and every pane it owns.
    fn close_pane(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        self.detach(pane);
        self.ide.remove(&pane);
        if let Some(closed) = self.panes.remove(&pane) {
            closed.view.close(cx);
        }
        let owned: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.owner == Some(pane))
            .map(|(&id, _)| id)
            .collect();
        for id in owned {
            self.close_pane(id, cx);
        }
    }

    /// End every pane's program, as the window goes away.
    pub fn close_all(&mut self, cx: &mut App) {
        for (_, pane) in std::mem::take(&mut self.panes) {
            pane.view.close(cx);
        }
        self.ide.clear();
        let _ = std::fs::remove_file(&self.socket);
    }

    /// Bring visibility, focus and the title in line with the layout.
    /// `focus` moves keyboard focus to the active tab's focused pane.
    fn changed(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            self.close_all(cx);
            cx.quit();
            return;
        }
        self.note_shown();
        if self.active_index().is_none() {
            let first = self.bar_order()[0];
            self.activate_tab(first);
        }
        // A pane in a hidden stack member can be neither zoomed nor focused.
        for tab in &mut self.tabs {
            let visible = tab.root.visible_panes();
            if tab.zoomed.is_some_and(|z| !visible.contains(&z)) {
                tab.zoomed = None;
            }
            if !visible.contains(&tab.focused) {
                tab.focused = visible[0];
            }
        }
        let tab = &self.tabs[self.active_index().unwrap()];
        let shown: Vec<PaneId> = match tab.zoomed {
            Some(pane) => vec![pane],
            None => tab.root.visible_panes(),
        };
        let focused = tab.focused;
        let title = self.card_text(tab, cx).0;
        for (id, pane) in &self.panes {
            let visible = shown.contains(id);
            pane.view.set_visible(visible, cx);
        }
        if focus && (self.picker.is_some() || self.panel.is_some()) {
            // Not from under a picker or panel: the pane gets focus once it closes.
            self.refocus = true;
        } else if focus && let Some(pane) = self.panes.get(&focused) {
            pane.view.focus(window, cx);
        }
        window.set_window_title(&format!("{title} - Helix Workspace"));
        self.schedule_save(cx);
        cx.notify();
    }

    fn terminal_event(
        &mut self,
        pane: PaneId,
        event: &TerminalEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalEvent::Focused => {
                if let Some(index) = self.tab_of(pane) {
                    self.tabs[index].focused = pane;
                    self.activate_tab(index);
                    self.changed(false, window, cx);
                }
            }
            TerminalEvent::Bell | TerminalEvent::Notification { .. } => {
                if let Some(index) = self.tab_of(pane) {
                    let seen =
                        Some(self.tabs[index].id) == self.active && window.is_window_active();
                    if !seen {
                        self.tabs[index].attention = true;
                        cx.notify();
                    }
                }
            }
            TerminalEvent::Exited(status) if status.code() == Some(0) => {
                self.close_pane(pane, cx);
                self.changed(true, window, cx);
            }
            TerminalEvent::TitleChanged | TerminalEvent::Exited(_) | TerminalEvent::Failed(_) => {
                cx.notify()
            }
            TerminalEvent::ImagePasted(image) => {
                let Some(pane) = self.panes.get_mut(&pane) else {
                    return;
                };
                let PaneView::Terminal(terminal) = &pane.view else {
                    return;
                };
                match clipboard_image_path(image) {
                    Ok(path) => {
                        terminal.update(cx, |t, cx| t.paste_text(path.to_string_lossy(), cx));
                        pane.pasted_images.push(path);
                    }
                    Err(e) => self.show_notice(format!("Could not paste clipboard image: {e}"), cx),
                }
            }
            TerminalEvent::LinkClicked(url) => self.open_link(pane, url, window, cx),
            _ => {}
        }
    }

    /// Open a link clicked in `pane`: a file in the tab's editor, at its
    /// line and column when the link has them, and focus it; anything else,
    /// or a file when the tab has no editor, with the platform opener.
    fn open_link(&mut self, pane: PaneId, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((path, at)) = file_link(url)
            && path.is_file()
            && self.editor_for(pane, Some(&path), cx).is_ok()
        {
            let selection = at.map(|at| TextRange { start: at, end: at });
            let request = Request::Open {
                pane,
                path,
                selection,
                focus: true,
            };
            if let Err(e) = self.apply(request, window, cx) {
                self.show_notice(e, cx);
            }
            return;
        }
        match file_link(url) {
            // A bare path is no URL the opener understands.
            Some((path, _)) if !url.contains("://") => cx.open_url(&path.to_string_lossy()),
            _ => cx.open_url(url),
        }
    }

    // ---------- keys ----------

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() || self.folders.is_some() {
            return;
        }
        let pressed = &event.keystroke;
        let Some(action) = self
            .settings
            .keys
            .iter()
            .find(|(bound, _)| same_key(bound, pressed))
            .map(|(_, action)| action.clone())
        else {
            // Typing into a session that waits for input answers it.
            if let Some(id) = self.focused_pane()
                && let Some(pane) = self.panes.get_mut(&id)
                && pane.session.status == "waiting"
            {
                pane.session.status = "working".into();
                cx.notify();
            }
            return;
        };
        cx.stop_propagation();
        match action {
            KeyAction::Builtin(builtin) => self.builtin(builtin, window, cx),
            KeyAction::Run(argv) => self.run(argv, cx),
            KeyAction::Pick(pick) => self.open_picker(pick, window, cx),
            KeyAction::Panel(argv) => self.toggle_panel(argv, window, cx),
        }
    }

    /// Show the panel of this provider, or close it if it is the one shown.
    fn toggle_panel(&mut self, argv: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let panel = match self.panels.get(&argv) {
            Some((panel, _)) => panel.clone(),
            None => {
                let (program, args) = argv.split_first().expect("checked when loading");
                let mut command = self.command(program, args);
                // It outlives the pane that was focused when it started.
                command.env_remove(PANE_ENV);
                let theme = self.settings.theme.clone();
                let panel = cx.new(|cx| Panel::new(command, theme, window, cx));
                let events = cx.subscribe_in(&panel, window, |this, _, event, _, cx| match event {
                    PanelEvent::Close => this.close_panel(cx),
                });
                self.panels.insert(argv, (panel.clone(), events));
                panel
            }
        };
        if self.panel.as_ref() == Some(&panel) {
            self.close_panel(cx);
            return;
        }
        self.panel = Some(panel.clone());
        self.panel_shown.set(true);
        panel.update(cx, |panel, cx| panel.open(window, cx));
        cx.notify();
    }

    fn close_panel(&mut self, cx: &mut Context<Self>) {
        self.panel_shown.set(false);
        if self.panel.take().is_some() {
            self.refocus = true;
            cx.notify();
        }
    }

    fn builtin(&mut self, builtin: Builtin, window: &mut Window, cx: &mut Context<Self>) {
        // Built-ins act on the panes, so a panel over them gives way.
        self.close_panel(cx);
        match builtin {
            Builtin::NewTab => self.new_tab(window, cx),
            Builtin::OpenEditor | Builtin::RestoreLayout => {
                self.open_editor(builtin == Builtin::RestoreLayout, window, cx);
            }
            Builtin::MentionSelection => self.mention_selection(window, cx),
            Builtin::SplitRight => self.split_focused(Direction::Right, window, cx),
            Builtin::SplitDown => self.split_focused(Direction::Down, window, cx),
            Builtin::ClosePane => {
                if let Some(pane) = self.focused_pane() {
                    self.close_pane(pane, cx);
                    self.changed(true, window, cx);
                }
            }
            Builtin::CloseTab => {
                if let Some(index) = self.active_index() {
                    for pane in self.tabs[index].root.panes() {
                        self.close_pane(pane, cx);
                    }
                    self.changed(true, window, cx);
                }
            }
            Builtin::Zoom => {
                if let Some(index) = self.active_index() {
                    let tab = &mut self.tabs[index];
                    tab.zoomed = match tab.zoomed {
                        Some(_) => None,
                        None if tab.root.visible_panes().len() > 1 => Some(tab.focused),
                        None => None,
                    };
                    self.changed(true, window, cx);
                }
            }
            Builtin::FocusLeft => self.move_focus(Direction::Left, window, cx),
            Builtin::FocusRight => self.move_focus(Direction::Right, window, cx),
            Builtin::FocusUp => self.move_focus(Direction::Up, window, cx),
            Builtin::FocusDown => self.move_focus(Direction::Down, window, cx),
            Builtin::NextTab => self.cycle_tab(1, window, cx),
            Builtin::PreviousTab => self.cycle_tab(-1, window, cx),
            Builtin::Tab(position) => {
                if let Some(&index) = self.bar_order().get(position) {
                    self.activate_tab(index);
                    self.changed(true, window, cx);
                }
            }
            Builtin::StackNext | Builtin::StackPrevious => {
                let step = if builtin == Builtin::StackNext { 1 } else { -1 };
                if let Some(pane) = self.focused_pane() {
                    let op = StackOp::Next;
                    let _ = self.stack(pane, None, op, step, window, cx);
                }
            }
            Builtin::ResizeLeft | Builtin::ResizeRight | Builtin::ResizeUp | Builtin::ResizeDown => {
                let (axis, delta) = match builtin {
                    Builtin::ResizeLeft => (Axis::Row, -RESIZE_STEP),
                    Builtin::ResizeRight => (Axis::Row, RESIZE_STEP),
                    Builtin::ResizeUp => (Axis::Column, -RESIZE_STEP),
                    _ => (Axis::Column, RESIZE_STEP),
                };
                if let Some(index) = self.active_index() {
                    let tab = &mut self.tabs[index];
                    if tab.root.move_divider(tab.focused, axis, delta) {
                        self.schedule_save(cx);
                        cx.notify();
                    }
                }
            }
        }
    }

    fn drag_divider(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((tab_id, path, axis)) = &self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let Some(bounds) = self.split_bounds.borrow().get(path).copied() else {
            return;
        };
        let ratio = match axis {
            Axis::Row => (event.position.x - bounds.origin.x) / bounds.size.width,
            Axis::Column => (event.position.y - bounds.origin.y) / bounds.size.height,
        };
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == *tab_id)
            && let Some(split) = tab.root.split_at_mut(path)
        {
            split.set_ratio(ratio);
            self.schedule_save(cx);
            cx.notify();
        }
    }

    fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (argv, cwd) = match &self.settings.tab {
            Some(program) => (program.argv.clone(), program.cwd.clone()),
            None => (Vec::new(), None),
        };
        let pane = self.spawn(cwd, argv, window, cx);
        self.add_tab(pane);
        self.changed(true, window, cx);
    }

    fn open_editor(&mut self, restore: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_index() else {
            return;
        };
        let tab = &self.tabs[index];
        let focused = tab.focused;
        let terminals: Vec<_> = tab
            .root
            .visible_panes()
            .into_iter()
            .filter(|id| !self.panes[id].launch.helix)
            .collect();
        let layout = self.settings.layout;
        let terminal = match terminals.as_slice() {
            [a, b] if restore => {
                let shell = if self.panes[a].owner == Some(*b) {
                    *a
                } else {
                    *b
                };
                Some((shell, layout.terminal))
            }
            _ => None,
        };
        let profile = terminals
            .iter()
            .map(|id| &self.panes[id].meta)
            .find_map(|meta| meta.get("editor-cwd").map(|dir| (Path::new(dir), meta)));
        let existing = self
            .editor_for(focused, profile.map(|(dir, _)| dir), cx)
            .ok();
        let editor = if let Some(editor) = existing {
            editor
        } else {
            let (cwd, meta) = match profile {
                Some((dir, meta)) if dir.is_absolute() && dir.is_dir() => {
                    (Some(dir.to_owned()), editor_metadata(meta))
                }
                Some((dir, _)) => {
                    return self
                        .show_notice(format!("Invalid editor directory {}", dir.display()), cx);
                }
                None => (None, BTreeMap::new()),
            };
            let editor = self.spawn_helix(cwd, vec![".".into()], window, cx);
            self.panes.get_mut(&editor).unwrap().meta = meta;
            editor
        };
        self.tabs[index].show_editor(editor, restore, layout.editor, terminal);
        self.changed(true, window, cx);
    }

    fn split_focused(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_index() else {
            return;
        };
        let target = self.tabs[index].focused;
        let cwd = self
            .panes
            .get(&target)
            .and_then(|p| p.view.cwd(cx));
        let pane = self.spawn(cwd, Vec::new(), window, cx);
        let tab = &mut self.tabs[index];
        tab.zoomed = None;
        tab.root.split(target, pane, direction, 0.5);
        tab.focused = pane;
        self.changed(true, window, cx);
    }

    fn move_focus(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_index() else {
            return;
        };
        let tab = &mut self.tabs[index];
        if let Some(next) = tab.root.neighbor(tab.focused, direction) {
            tab.zoomed = None;
            tab.focused = next;
            self.changed(true, window, cx);
        }
    }

    fn cycle_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.bar_order();
        let Some(current) = order
            .iter()
            .position(|&i| Some(self.tabs[i].id) == self.active)
        else {
            return;
        };
        let next = (current as isize + step).rem_euclid(order.len() as isize) as usize;
        self.activate_tab(order[next]);
        self.changed(true, window, cx);
    }

    /// Cycle or pick a stack's member. `name` picks the stack in `pane`'s
    /// tab; without it, the stack containing `pane`, else the tab's first.
    fn stack(
        &mut self,
        pane: PaneId,
        name: Option<String>,
        op: StackOp,
        step: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let index = self
            .tab_of(pane)
            .ok_or(format!("pane {pane} is not in a tab"))?;
        let tab = &mut self.tabs[index];
        let name = name
            .or_else(|| tab.root.stack_of(pane).map(str::to_owned))
            .or_else(|| tab.root.stacks().first().map(|s| s.0.clone()))
            .ok_or("no stack in this tab")?;
        let stack = tab
            .root
            .find_stack_mut(&name)
            .ok_or(format!("no stack {name} in this tab"))?;
        match op {
            StackOp::Next => stack.cycle(step),
            StackOp::Previous => stack.cycle(-step),
            StackOp::Show => {
                if !stack.show_member(pane) {
                    return Err(format!("pane {pane} is not in stack {name}"));
                }
            }
        }
        let member = stack.current_member_panes();
        tab.zoomed = None;
        tab.focused = if op == StackOp::Show {
            pane
        } else {
            member[0]
        };
        self.activate_tab(index);
        self.changed(true, window, cx);
        Ok(())
    }

    // ---------- commands and pickers ----------

    /// Start a program for a binding or a picked item, with the window's
    /// socket and the focused pane in its environment.
    fn run(&mut self, argv: Vec<String>, cx: &mut Context<Self>) {
        if let Some(job) = self.powershell_job(&argv) {
            let result = self.powershell.as_ref().expect("checked").ask(job);
            cx.spawn(async move |this, cx| {
                // A script that fails and says why shows it on the status line.
                let problem = match result.recv().await {
                    Ok(Err(e)) => Some(e),
                    Ok(Ok(reply)) if reply.code != 0 && !reply.err.trim().is_empty() => {
                        Some(reply.err.trim().to_owned())
                    }
                    _ => None,
                };
                if let Some(problem) = problem {
                    let _ = this.update(cx, |this, cx| this.show_notice(problem, cx));
                }
            })
            .detach();
            return;
        }
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let mut command = self.command(program, args);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match command.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(e) => self.show_notice(format!("{program}: {e}"), cx),
        }
    }

    /// `argv` for the PowerShell host, when there is one and `argv` runs a
    /// script it can: with the environment and directory `command` gives.
    fn powershell_job(&self, argv: &[String]) -> Option<pshost::Job> {
        self.powershell.as_ref()?;
        let (script, args) = pshost::script_of(argv)?;
        let mut env = vec![
            (SOCKET_ENV.to_owned(), Some(self.socket.to_string_lossy().into_owned())),
            (PANE_ENV.to_owned(), self.focused_pane().map(|p| p.to_string())),
        ];
        if let Some(path) = path_with_exe_dir() {
            env.push(("PATH".into(), Some(path)));
        }
        Some(pshost::Job {
            script,
            args,
            env,
            cwd: self.settings.dir.clone().unwrap_or_else(|| self.launch_dir.clone()),
        })
    }

    fn command(&self, program: &str, args: &[String]) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .current_dir(self.settings.dir.as_ref().unwrap_or(&self.launch_dir))
            .env(SOCKET_ENV, &self.socket);
        if let Some(pane) = self.focused_pane() {
            command.env(PANE_ENV, pane.to_string());
        }
        if let Some(path) = path_with_exe_dir() {
            command.env("PATH", path);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }

    fn open_picker(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = pick.title.clone();
        let state = cx.new(|cx| CommandState::new(placeholder, window, cx));
        let _events = cx.subscribe_in(&state, window, |this, _, event, window, cx| {
            if let CommandEvent::Confirmed(key) = event {
                this.choose(key, window, cx);
            }
        });
        let mut picker = Picker {
            state: state.clone(),
            choices: Vec::new(),
            _events,
            loading: None,
        };

        let mut items = Vec::new();
        match &pick.source {
            PickSource::Tabs => {
                for index in self.bar_order() {
                    let tab = &self.tabs[index];
                    let (heading, detail) = self.card_text(tab, cx);
                    items.push(join_label(&heading, &detail));
                    picker.choices.push(Choice::Tab(tab.id));
                }
            }
            PickSource::Stack => {
                if let Some(index) = self.active_index() {
                    let tab = &self.tabs[index];
                    let name = tab.root.stack_of(tab.focused).map(str::to_owned);
                    let stacks = tab.root.stacks();
                    let stack = stacks
                        .iter()
                        .find(|s| Some(&s.0) == name.as_ref())
                        .or(stacks.first());
                    if let Some((_, members, _)) = stack {
                        // Most recently shown first, as Alt+Tab orders windows;
                        // members never shown keep their order, after those.
                        let mut members = members.clone();
                        members.sort_by_key(|m| {
                            std::cmp::Reverse(m.first().and_then(|p| self.shown_at.get(p)).copied().unwrap_or(0))
                        });
                        for member in &members {
                            items.push(self.member_label(member, cx));
                            picker.choices.push(Choice::Member(member[0]));
                        }
                    }
                }
            }
            PickSource::Command(argv) => {
                let label = pick.label.clone();
                let template = pick.run.clone();
                let output: Task<Result<(String, String), String>> =
                    if let Some(job) = self.powershell_job(argv) {
                        let result = self.powershell.as_ref().expect("checked").ask(job);
                        cx.background_spawn(async move {
                            let reply = result.recv().await.map_err(|_| "PowerShell host stopped".to_owned())??;
                            Ok((reply.out, reply.err))
                        })
                    } else {
                        let (program, args) = argv.split_first().expect("checked when loading");
                        let mut command = self.command(program, args);
                        cx.background_spawn(async move {
                            let out = command.output().map_err(|e| e.to_string())?;
                            Ok((
                                String::from_utf8_lossy(&out.stdout).into_owned(),
                                String::from_utf8_lossy(&out.stderr).into_owned(),
                            ))
                        })
                    };
                picker.loading = Some(cx.spawn_in(window, async move |this, cx| {
                    let output = output.await;
                    let _ = this.update_in(cx, |this, _, cx| {
                        this.fill_picker(output, &label, &template, cx)
                    });
                }));
            }
        }
        set_items(&state, items, cx);
        self.picker = Some(picker);
        cx.notify();
    }

    fn fill_picker(
        &mut self,
        output: Result<(String, String), String>,
        label: &str,
        template: &[String],
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        picker.loading = None;
        let parsed = output
            .and_then(|(stdout, stderr)| {
                let text = stdout.trim().trim_start_matches('\u{feff}');
                if text.is_empty() {
                    let err = stderr.trim();
                    return Err(format!("no output{}", if err.is_empty() { String::new() } else { format!(": {err}") }));
                }
                serde_json::from_str::<Value>(text).map_err(|e| format!("bad JSON: {e}"))
            });
        let items = match parsed {
            Ok(Value::Array(items)) => items,
            // A single object is a list of one: ConvertTo-Json unwraps arrays of one.
            Ok(item @ Value::Object(_)) => vec![item],
            Ok(_) => Vec::new(),
            Err(e) => {
                self.show_notice(format!("picker: {e}"), cx);
                self.picker = None;
                self.refocus = true;
                cx.notify();
                return;
            }
        };
        let mut labels = Vec::new();
        picker.choices.clear();
        for item in items {
            let item = match item {
                Value::String(s) => serde_json::json!({ "label": s, "value": s }),
                other => other,
            };
            let text = match item.get(label) {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => continue,
            };
            let argv = match item.get("run") {
                Some(Value::Array(_)) => fill(
                    &item["run"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>(),
                    &item,
                ),
                _ => fill(template, &item),
            };
            labels.push(text);
            picker.choices.push(Choice::Run(argv));
        }
        let state = picker.state.clone();
        set_items(&state, labels, cx);
    }

    fn choose(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.picker.take() else {
            return;
        };
        self.refocus = true;
        let Some(choice) = key
            .parse::<usize>()
            .ok()
            .and_then(|i| picker.choices.into_iter().nth(i))
        else {
            return;
        };
        match choice {
            Choice::Run(argv) => {
                self.run(argv, cx);
                cx.notify();
            }
            Choice::Tab(id) => {
                if let Some(index) = self.tabs.iter().position(|t| t.id == id) {
                    self.activate_tab(index);
                    self.changed(true, window, cx);
                }
            }
            Choice::Member(pane) => {
                let _ = self.stack(pane, None, StackOp::Show, 0, window, cx);
            }
        }
    }

    fn close_picker(&mut self, cx: &mut Context<Self>) {
        if self.picker.take().is_some() {
            self.refocus = true;
            cx.notify();
        }
    }

    fn member_label(&self, member: &[PaneId], cx: &App) -> String {
        member
            .iter()
            .filter_map(|id| self.panes.get(id))
            .find_map(|p| (!p.label.is_empty()).then(|| p.label.clone()))
            .or_else(|| {
                let first = self.panes.get(member.first()?)?;
                [first.session.repo.clone(), first.view.title(cx)]
                    .into_iter()
                    .find(|s| !s.is_empty())
            })
            .unwrap_or_else(|| format!("#{}", member.first().copied().unwrap_or(0)))
    }

    // ---------- control requests ----------

    fn handle(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) -> Response {
        if self.folders.is_some() && !matches!(request, Request::List) {
            return Response::error("choose a workspace first");
        }
        match self.apply(request, window, cx) {
            Ok(response) => response,
            Err(message) => Response::error(message),
        }
    }

    /// The Helix pane that `pane` means when it asks about or opens `path`:
    /// itself when it is one; otherwise, of the Helix panes in its tab
    /// (hidden stack members too), the one started in the directory that
    /// holds `path` most closely, then one on screen, then the one shown last.
    fn editor_for(&self, pane: PaneId, path: Option<&Path>, cx: &App) -> Result<PaneId, String> {
        let live_editor = |id: &PaneId| {
            let view = &self.panes[id].view;
            matches!(view, PaneView::Helix(_)) && view.alive(cx)
        };
        if live_editor(&pane) {
            return Ok(pane);
        }
        let index = self
            .tab_of(pane)
            .ok_or(format!("pane {pane} is not in a tab"))?;
        let root = &self.tabs[index].root;
        let visible = root.visible_panes();
        root.panes()
            .into_iter()
            .filter(live_editor)
            .max_by_key(|id| {
                let depth = path
                    .and_then(|path| within(path, &self.panes[id].launch.cwd))
                    .unwrap_or(0);
                (depth, visible.contains(id), self.shown_at.get(id).copied().unwrap_or(0))
            })
            .ok_or(format!("no Helix pane in the tab of pane {pane}"))
    }

    fn known(&self, pane: PaneId) -> Result<(), String> {
        if self.panes.contains_key(&pane) {
            Ok(())
        } else {
            Err(format!("no pane {pane}"))
        }
    }

    fn apply(
        &mut self,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Response, String> {
        match request {
            Request::List => Ok(Response {
                list: Some(self.listing(window, cx)),
                ..Response::ok()
            }),
            Request::Spawn {
                cwd,
                argv,
                placement,
                focus,
                stack,
                owner,
                label,
                meta,
                helix,
            } => {
                if let Some(owner) = owner {
                    self.known(owner)?;
                }
                // Check the target before starting a process.
                let split_target = match &placement {
                    Placement::Split { pane, .. } => {
                        let target = match pane {
                            Some(pane) => *pane,
                            None => self.focused_pane().ok_or("no tab to split")?,
                        };
                        self.tab_of(target)
                            .ok_or(format!("pane {target} is not in a tab"))?;
                        Some(target)
                    }
                    Placement::Parked if stack.is_some() => {
                        return Err("a stack member cannot be parked".into());
                    }
                    _ => None,
                };
                let pane = if helix {
                    self.spawn_helix(cwd, argv, window, cx)
                } else {
                    self.spawn(cwd, argv, window, cx)
                };
                {
                    let p = self.panes.get_mut(&pane).unwrap();
                    p.owner = owner;
                    p.label = label.unwrap_or_default();
                    p.meta = meta;
                }
                match placement {
                    Placement::Tab => {
                        let previous = self.active;
                        let id = self.add_tab(pane);
                        if let Some(name) = &stack {
                            let index = self.tabs.iter().position(|t| t.id == id).unwrap();
                            self.tabs[index].root.wrap_in_stack(pane, name);
                        }
                        if !focus {
                            self.active = previous;
                        }
                    }
                    Placement::Split {
                        direction, percent, ..
                    } => {
                        let target = split_target.unwrap();
                        let index = self.tab_of(target).unwrap();
                        let share = percent.map_or(0.5, |p| f32::from(p) / 100.0);
                        let tab = &mut self.tabs[index];
                        tab.zoomed = None;
                        match stack.as_deref().and_then(|n| tab.root.find_stack_mut(n)) {
                            // An existing stack gets a new member, shown only
                            // when it takes focus.
                            Some(existing) => existing.push_member(Node::Leaf(pane), focus),
                            None => {
                                tab.root.split(target, pane, direction, share);
                                if let Some(name) = &stack {
                                    tab.root.wrap_in_stack(pane, name);
                                }
                            }
                        }
                        if focus {
                            tab.focused = pane;
                            self.activate_tab(index);
                        }
                    }
                    Placement::Parked => {}
                }
                self.changed(focus, window, cx);
                Ok(Response::pane(pane))
            }
            Request::Show {
                pane,
                beside,
                direction,
                percent,
                tab,
            } => {
                self.known(pane)?;
                if beside == Some(pane) {
                    return Err("a pane cannot go beside itself".into());
                }
                if let Some(beside) = beside {
                    self.tab_of(beside)
                        .ok_or(format!("pane {beside} is not in a tab"))?;
                } else if !tab {
                    return Err("show needs --beside or --tab".into());
                }
                self.detach(pane);
                let index = match beside {
                    Some(beside) => {
                        let index = self.tab_of(beside).unwrap();
                        let share = percent.map_or(0.5, |p| f32::from(p) / 100.0);
                        let t = &mut self.tabs[index];
                        t.zoomed = None;
                        t.root.split(beside, pane, direction, share);
                        index
                    }
                    None => {
                        let id = self.add_tab(pane);
                        self.tabs.iter().position(|t| t.id == id).unwrap()
                    }
                };
                self.tabs[index].root.reveal(pane);
                self.tabs[index].focused = pane;
                self.activate_tab(index);
                self.changed(true, window, cx);
                Ok(Response::ok())
            }
            Request::Park { pane } => {
                self.known(pane)?;
                self.detach(pane);
                self.changed(true, window, cx);
                Ok(Response::ok())
            }
            Request::Focus { pane } => {
                self.known(pane)?;
                let index = self
                    .tab_of(pane)
                    .ok_or(format!("pane {pane} is parked; show it first"))?;
                let tab = &mut self.tabs[index];
                tab.root.reveal(pane);
                if tab.zoomed.is_some_and(|z| z != pane) {
                    tab.zoomed = None;
                }
                tab.focused = pane;
                self.activate_tab(index);
                window.activate_window();
                self.changed(true, window, cx);
                Ok(Response::ok())
            }
            Request::Zoom { pane, zoom } => {
                self.known(pane)?;
                let index = self.tab_of(pane).ok_or(format!("pane {pane} is parked"))?;
                let tab = &mut self.tabs[index];
                tab.root.reveal(pane);
                let on = zoom.unwrap_or(tab.zoomed != Some(pane));
                tab.zoomed = on.then_some(pane);
                if on {
                    tab.focused = pane;
                }
                let active = Some(tab.id) == self.active;
                self.changed(active, window, cx);
                Ok(Response::ok())
            }
            Request::SendText { pane, text } => {
                self.known(pane)?;
                self.panes[&pane].view.clone().send_text(text, cx);
                Ok(Response::ok())
            }
            Request::Close { pane } => {
                self.known(pane)?;
                self.close_pane(pane, cx);
                self.changed(true, window, cx);
                Ok(Response::ok())
            }
            Request::Session {
                pane,
                title,
                repo,
                summary,
                status,
                prompted,
            } => {
                self.known(pane)?;
                let tick = prompted.then(|| self.tick());
                let s = &mut self.panes.get_mut(&pane).unwrap().session;
                for (field, value) in [
                    (&mut s.title, title),
                    (&mut s.repo, repo),
                    (&mut s.summary, summary),
                    (&mut s.status, status),
                ] {
                    if let Some(value) = value {
                        *field = value;
                    }
                }
                if let Some(tick) = tick {
                    s.prompted = tick;
                }
                self.schedule_save(cx);
                if self.active.is_some()
                    && let Some(index) = self.active_index()
                {
                    let title = self.card_text(&self.tabs[index], cx).0;
                    window.set_window_title(&format!("{title} - Helix Workspace"));
                }
                cx.notify();
                Ok(Response::ok())
            }
            Request::Attention { pane, on } => {
                self.known(pane)?;
                let index = self.tab_of(pane).ok_or(format!("pane {pane} is parked"))?;
                let seen = Some(self.tabs[index].id) == self.active && window.is_window_active();
                self.tabs[index].attention = on && !seen;
                cx.notify();
                Ok(Response::ok())
            }
            Request::Stack { pane, name, op } => {
                self.known(pane)?;
                self.stack(pane, name, op, 1, window, cx)?;
                Ok(Response::ok())
            }
            Request::Editor { pane } => {
                self.known(pane)?;
                let editor = self.editor_for(pane, None, cx)?;
                let PaneView::Helix(helix) = &self.panes[&editor].view else {
                    unreachable!("editor_for returns Helix panes");
                };
                let state = helix
                    .read(cx)
                    .state()
                    .cloned()
                    .ok_or(format!("the editor in pane {editor} has not reported yet"))?;
                Ok(Response {
                    editor: Some(editor_info(editor, state)),
                    ..Response::ok()
                })
            }
            Request::Open {
                pane,
                path,
                selection,
                focus,
            } => {
                self.known(pane)?;
                let editor = self.editor_for(pane, Some(&path), cx)?;
                let PaneView::Helix(helix) = &self.panes[&editor].view else {
                    unreachable!("editor_for returns Helix panes");
                };
                let at = |p: TextPos| helix_pane_protocol::TextPos {
                    line: p.line,
                    column: p.column,
                };
                let selection = match selection {
                    Some(range) => helix_pane_protocol::TextRange {
                        start: at(range.start),
                        end: at(range.end),
                    },
                    None => helix_pane_protocol::TextRange::default(),
                };
                helix
                    .read(cx)
                    .open(path.to_string_lossy().into_owned(), selection);
                if let Some(index) = self.tab_of(editor) {
                    let tab = &mut self.tabs[index];
                    tab.root.reveal(editor);
                    if tab.zoomed.is_some_and(|z| z != editor) {
                        tab.zoomed = None;
                    }
                    if focus {
                        tab.focused = editor;
                        self.activate_tab(index);
                    }
                }
                self.changed(focus, window, cx);
                Ok(Response::pane(editor))
            }
            Request::GetText { pane } => {
                self.known(pane)?;
                Ok(Response {
                    text: Some(self.panes[&pane].view.text(cx)),
                    ..Response::ok()
                })
            }
            Request::RestoreAs { pane, argv } => {
                self.known(pane)?;
                self.panes.get_mut(&pane).unwrap().restore = (!argv.is_empty()).then_some(argv);
                self.schedule_save(cx);
                Ok(Response::ok())
            }
            Request::Meta { pane, set, label } => {
                self.known(pane)?;
                let p = self.panes.get_mut(&pane).unwrap();
                for (key, value) in set {
                    if value.is_empty() {
                        p.meta.remove(&key);
                    } else {
                        p.meta.insert(key, value);
                    }
                }
                if let Some(label) = label {
                    p.label = label;
                }
                self.schedule_save(cx);
                cx.notify();
                Ok(Response::ok())
            }
        }
    }

    fn listing(&self, window: &Window, cx: &App) -> Listing {
        let focused = self.focused_pane().filter(|_| window.is_window_active());
        let panes = self
            .panes
            .iter()
            .map(|(&id, pane)| {
                let v = &pane.view;
                let foreground = v.foreground(cx);
                PaneInfo {
                    id,
                    tab: self.tab_of(id).map(|i| self.tabs[i].id),
                    title: v.title(cx),
                    cwd: v.cwd(cx),
                    busy: foreground.as_ref().is_some_and(|f| !f.shell),
                    foreground,
                    alive: v.alive(cx),
                    focused: focused == Some(id),
                    owner: pane.owner,
                    label: pane.label.clone(),
                    meta: pane.meta.clone(),
                }
            })
            .collect();
        let tabs = self
            .bar_order()
            .into_iter()
            .map(|i| {
                let tab = &self.tabs[i];
                let empty = Session::default();
                let s = self.session(tab).unwrap_or(&empty);
                TabInfo {
                    id: tab.id,
                    active: Some(tab.id) == self.active,
                    panes: tab.root.panes(),
                    title: s.title.clone(),
                    repo: s.repo.clone(),
                    summary: s.summary.clone(),
                    status: s.status.clone(),
                    attention: tab.attention,
                    stacks: tab
                        .root
                        .stacks()
                        .into_iter()
                        .map(|(name, members, current)| StackInfo {
                            name,
                            members,
                            current,
                        })
                        .collect(),
                }
            })
            .collect();
        Listing { panes, tabs }
    }

    // ---------- rendering ----------

    /// The card's heading and second line. Session fields set by scripts win;
    /// a plain shell falls back to the focused terminal's title.
    fn card_text(&self, tab: &Tab, cx: &App) -> (String, String) {
        let term_title = self
            .panes
            .get(&tab.focused)
            .map(|p| p.view.title(cx))
            .unwrap_or_default();
        let empty = Session::default();
        let s = self.session(tab).unwrap_or(&empty);
        let heading = [&s.repo, &s.title, &term_title]
            .into_iter()
            .find(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| "shell".into());
        let detail = if !s.summary.is_empty() {
            s.summary.clone()
        } else if heading != term_title {
            term_title
        } else {
            String::new()
        };
        (heading, detail)
    }

    fn status(&self, tab: &Tab, cx: &App) -> String {
        if let Some(s) = self.session(tab)
            && !s.status.is_empty()
        {
            return s.status.clone();
        }
        match self
            .panes
            .get(&tab.focused)
            .map(|p| p.view.status(cx))
        {
            Some(TerminalStatus::Exited(status)) => match status.code() {
                Some(code) => format!("exited {code}"),
                None => "exited".into(),
            },
            Some(TerminalStatus::Failed(_)) => "failed".into(),
            _ => String::new(),
        }
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.settings.theme;
        // Its empty space drags the window (see `render_top`); the cards
        // occlude it so clicks reach them.
        let mut bar = div()
            .id("session-bar")
            .flex()
            .flex_row()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .items_center()
            .gap(px(4.))
            .px(px(6.))
            .overflow_x_scroll()
            .track_scroll(&self.bar_scroll);
        for (position, index) in self.bar_order().into_iter().enumerate() {
            let tab = &self.tabs[index];
            let active = Some(tab.id) == self.active;
            // A newly active card comes into view, whichever way it was chosen.
            if active && self.bar_revealed.get() != Some(tab.id) {
                self.bar_revealed.set(Some(tab.id));
                self.bar_scroll.scroll_to_item(position);
            }
            let (heading, detail) = self.card_text(tab, cx);
            let status = self.status(tab, cx);
            let id = tab.id;
            let hint = if position < 9 {
                format!("{}", position + 1)
            } else {
                String::new()
            };
            let border = if tab.attention {
                rgb(theme.color("attention"))
            } else if active {
                rgb(theme.color("accent"))
            } else {
                rgb(theme.color("card"))
            };
            bar = bar.child(
                div()
                    .id(("card", id))
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .w(px(230.))
                    .px(px(8.))
                    .py(px(4.))
                    .gap(px(1.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .bg(rgb(theme.color(if active { "card-active" } else { "card" })))
                    .font_family(theme.ui_font_family.clone())
                    .cursor_pointer()
                    .occlude()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(index) = this.tabs.iter().position(|t| t.id == id) {
                            this.close_panel(cx);
                            this.activate_tab(index);
                            this.changed(true, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .size(px(8.))
                                    .rounded_full()
                                    .bg(rgb(theme.status_color(&status))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.color(if active { "text-active" } else { "text" })))
                                    .child(heading),
                            )
                            .child(div().text_size(px(11.)).text_color(rgb(theme.color("dim"))).child(
                                if tab.attention {
                                    format!("\u{1F514} {hint}")
                                } else {
                                    hint
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.))
                            .text_size(px(11.))
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(rgb(theme.color("text")))
                                    .child(detail),
                            )
                            .child(div().text_color(rgb(theme.status_color(&status))).child(status)),
                    ),
            );
        }
        bar
    }

    /// The title bar: session cards, then the window buttons with the
    /// status line under them. Empty space drags the window, and Windows
    /// handles the buttons itself (snap layouts on maximize included).
    fn render_top(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        // With the system's title bar, the bar is just the cards and status.
        let custom = !self.settings.theme.system_titlebar;
        div()
            .id("titlebar")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .h(px(TITLEBAR_HEIGHT))
            .bg(rgb(self.settings.theme.color("bar")))
            .when(custom, |d| d.window_control_area(WindowControlArea::Drag))
            .child(self.render_bar_area(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .flex_shrink_0()
                    .max_w(px(STATUS_MAX_WIDTH))
                    .when(custom, |d| d.child(render_window_buttons(window, &self.settings.theme)))
                    .when(!custom, |d| d.justify_center().h_full())
                    .children(self.render_status(cx)),
            )
    }

    /// The session bar, scrolled sideways by the wheel when its cards
    /// overflow. The cards block the mouse (so the title bar's drag area
    /// under them doesn't take their clicks), which keeps the wheel from the
    /// bar's own scrolling; a listener over the whole area handles it instead.
    fn render_bar_area(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll = self.bar_scroll.clone();
        div()
            .flex()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .relative()
            .child(self.render_bar(cx))
            .child(wheel_scroller(scroll))
    }

    /// The active tab's stacks, each member clickable and the shown one
    /// marked, in a strip that scrolls sideways (the wheel too) and keeps the
    /// shown member in view; and any notice, before it.
    fn render_status(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let theme = &self.settings.theme;
        let stacks: Vec<(Vec<Vec<PaneId>>, usize)> = self
            .active_index()
            .map(|i| {
                self.tabs[i]
                    .root
                    .stacks()
                    .into_iter()
                    .filter(|(_, members, _)| members.len() > 1)
                    .map(|(_, members, current)| (members, current))
                    .collect()
            })
            .unwrap_or_default();
        if stacks.is_empty() && self.notice.is_none() {
            return None;
        }
        let mut strip = div()
            .id("stack-strip")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&self.strip_scroll);
        let mut child = 0;
        for (n, (members, current)) in stacks.iter().enumerate() {
            if n > 0 {
                strip = strip.child(
                    div()
                        .flex_shrink_0()
                        .px(px(6.))
                        .text_color(rgb(theme.color("dim")))
                        .child("|"),
                );
                child += 1;
            }
            for (i, member) in members.iter().enumerate() {
                let Some(&pane) = member.first() else { continue };
                let shown = i == *current;
                // A newly shown member comes into view.
                if shown && n == 0 && self.strip_revealed.get() != Some(pane) {
                    self.strip_revealed.set(Some(pane));
                    self.strip_scroll.scroll_to_item(child);
                }
                strip = strip.child(
                    div()
                        .id(("stack-member", pane))
                        .flex_shrink_0()
                        .px(px(6.))
                        .rounded(px(3.))
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .occlude()
                        .text_color(rgb(theme.color(if shown { "text-active" } else { "text" })))
                        .when(shown, |d| d.bg(rgb(theme.color("card-active"))))
                        .hover(|d| d.bg(rgb(theme.color("card"))))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let _ = this.stack(pane, None, StackOp::Show, 0, window, cx);
                        }))
                        .child(self.member_label(member, cx)),
                );
                child += 1;
            }
        }
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .max_w_full()
                .min_w(px(0.))
                .px(px(6.))
                .gap(px(12.))
                .font_family(theme.ui_font_family.clone())
                .text_size(px(12.))
                .children(self.notice.clone().map(|notice| {
                    div()
                        .flex_shrink(1.)
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(rgb(theme.color("error")))
                        .child(notice)
                }))
                .when(!stacks.is_empty(), |d| {
                    d.child(
                        // The members block the mouse (the title bar drags
                        // under them), so the wheel is taken over the area.
                        div()
                            .flex_shrink(1.)
                            .min_w(px(0.))
                            .h(px(STRIP_HEIGHT))
                            .relative()
                            .child(strip)
                            .child(wheel_scroller(self.strip_scroll.clone())),
                    )
                }),
        )
    }

    /// `path` leads from the tab's root to `node` through split children.
    fn render_node(
        &self,
        node: &Node,
        focused: PaneId,
        single: bool,
        path: Vec<bool>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            Node::Leaf(id) => {
                let Some(pane) = self.panes.get(id) else {
                    return div().into_any_element();
                };
                let border = self.settings.theme.color(if *id == focused && !single {
                    "accent"
                } else {
                    "background"
                });
                // Registered before the terminal's own wheel handler, so it
                // sees each wheel event first.
                let wheel = match &pane.view {
                    PaneView::Terminal(terminal) => {
                        let terminal = terminal.downgrade();
                        let pending = self.wheel.borrow_mut().entry(*id).or_default().clone();
                        let covered = self.panel_shown.clone();
                        let line = px(self.settings.theme.font_size * 96. / 72. * 1.2);
                        Some(
                            canvas(
                                |_, _, _| {},
                                move |bounds, _, window, _| {
                                    window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                                        if phase != DispatchPhase::Capture
                                            || !bounds.contains(&event.position)
                                            || event.modifiers.shift
                                            // The wheel is the panel's then.
                                            || covered.get()
                                        {
                                            return;
                                        }
                                        let reports_mouse = terminal
                                            .upgrade()
                                            .is_some_and(|t| t.read(cx).frame().modes.mouse_reporting);
                                        if !reports_mouse {
                                            pending.set(0.);
                                            return;
                                        }
                                        let lines = event.delta.pixel_delta(line).y / line;
                                        if !wheel_step(&pending, lines, wheel_lines()) {
                                            cx.stop_propagation();
                                        }
                                    });
                                },
                            )
                            .absolute()
                            .size_full(),
                        )
                    }
                    PaneView::Helix(_) => None,
                };
                div()
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .border_1()
                    .border_color(rgb(border))
                    .children(wheel)
                    .child(
                        pane.view
                            .any_view()
                            .cached(StyleRefinement::default().size_full()),
                    )
                    .into_any_element()
            }
            Node::Stack {
                members, current, ..
            } => match members.get(*current) {
                Some(member) => self.render_node(member, focused, single, path, cx),
                None => div().into_any_element(),
            },
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let mut first_path = path.clone();
                first_path.push(false);
                let mut second_path = path.clone();
                second_path.push(true);
                let first = self.render_node(first, focused, single, first_path, cx);
                let second = self.render_node(second, focused, single, second_path, cx);

                // Record where the split was laid out, for dragging its divider.
                let bounds = Rc::clone(&self.split_bounds);
                let key = path.clone();
                let probe = canvas(
                    move |b, _, _| {
                        bounds.borrow_mut().insert(key, b);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full();

                // A divider wider than its line, so it is easy to grab.
                let tab = self.active.unwrap_or(0);
                let grab = (path.clone(), *axis);
                let divider = div()
                    .id(SharedString::from(format!("divider-{path:?}")))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .items_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.drag = Some((tab, grab.0.clone(), grab.1));
                            cx.stop_propagation();
                        }),
                    );
                let container = div().relative().flex().size_full().overflow_hidden();
                match axis {
                    Axis::Row => container
                        .flex_row()
                        .child(
                            div()
                                .h_full()
                                .w(relative(*ratio))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .child(first),
                        )
                        .child(
                            divider
                                .h_full()
                                .w(px(DIVIDER_GRAB))
                                .cursor_col_resize()
                                .child(div().h_full().w(px(1.)).bg(rgb(self.settings.theme.color("divider")))),
                        )
                        .child(div().h_full().flex_1().overflow_hidden().child(second)),
                    Axis::Column => container
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .h(relative(*ratio))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .child(first),
                        )
                        .child(
                            divider
                                .w_full()
                                .h(px(DIVIDER_GRAB))
                                .cursor_row_resize()
                                .child(div().w_full().h(px(1.)).bg(rgb(self.settings.theme.color("divider")))),
                        )
                        .child(div().w_full().flex_1().overflow_hidden().child(second)),
                }
                .child(probe)
                .into_any_element()
            }
        }
    }
}

/// The file a link names, and where in it (from 0) when the link says: a
/// `file://` URL, with `#L12`, `#L12C5` or `#L12-20` after it, or a bare
/// absolute path, with `(12,5)`, `(12)`, `:12:5` or `:12` after it.
fn file_link(url: &str) -> Option<(PathBuf, Option<TextPos>)> {
    let number = |s: &str| s.parse::<u32>().ok().filter(|&n| n > 0).map(|n| n - 1);
    let at = |line: Option<u32>, column: Option<u32>| {
        line.map(|line| TextPos {
            line,
            column: column.unwrap_or(0),
        })
    };
    if let Some(rest) = url.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let (path, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let mut path = percent_decoded(path)?;
        // `/C:/x` is `C:/x`.
        if cfg!(windows) && path.as_bytes().get(2) == Some(&b':') && path.starts_with('/') {
            path.remove(0);
        }
        let place = fragment.strip_prefix('L').map(|lines| {
            let first = lines.split(['-', ',']).next().unwrap_or("");
            let (line, column) = first.split_once('C').unwrap_or((first, ""));
            at(number(line), number(column))
        });
        return match place.flatten() {
            Some(place) => Some((PathBuf::from(path), Some(place))),
            None => Some(bare_path(&path).unwrap_or((PathBuf::from(path), None))),
        };
    }
    if url.contains("://") {
        return None;
    }
    bare_path(url)
}

/// A path with an optional `(12,5)`, `(12)`, `:12:5` or `:12` after it.
fn bare_path(text: &str) -> Option<(PathBuf, Option<TextPos>)> {
    let number = |s: &str| s.parse::<u32>().ok().filter(|&n| n > 0).map(|n| n - 1);
    let place = |line: &str, column: &str| {
        Some(TextPos {
            line: number(line)?,
            column: number(column).unwrap_or(0),
        })
    };
    if let Some(inner) = text.strip_suffix(')')
        && let Some((path, inner)) = inner.rsplit_once('(')
    {
        let (line, column) = inner.split_once(',').unwrap_or((inner, ""));
        if let Some(at) = place(line, column) {
            return Some((PathBuf::from(path), Some(at)));
        }
    }
    // Colons after the drive's: `C:\x.rs:12:5`.
    let skip = if text.as_bytes().get(1) == Some(&b':') { 2 } else { 0 };
    let parts: Vec<&str> = text[skip..].rsplitn(3, ':').collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (path, at) = match parts.as_slice() {
        [column, line, path] if digits(line) && digits(column) => (*path, place(line, column)),
        [line, rest @ ..] if digits(line) && !rest.is_empty() => {
            let path = &text[skip..text.len() - line.len() - 1];
            (path, place(line, ""))
        }
        _ => (&text[skip..], None),
    };
    (!path.is_empty()).then(|| (PathBuf::from(format!("{}{path}", &text[..skip])), at))
}

fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// How deep `dir` is when it holds `path` (its number of components),
/// comparing without regard to case or separator on Windows.
fn within(path: &Path, dir: &Path) -> Option<usize> {
    let key = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let part = c.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    part.to_lowercase()
                } else {
                    part.into_owned()
                }
            })
            .filter(|c| c != "\\" && c != "/")
            .collect()
    };
    let (path, dir) = (key(path), key(dir));
    (!dir.is_empty() && path.starts_with(&dir)).then_some(dir.len())
}

fn editor_info(pane: PaneId, state: helix_pane_protocol::EditorState) -> EditorInfo {
    let pos = |p: helix_pane_protocol::TextPos| TextPos {
        line: p.line,
        column: p.column,
    };
    EditorInfo {
        pane,
        cwd: state.cwd.into(),
        path: state.path.map(PathBuf::from),
        modified: state.modified,
        selections: state
            .selections
            .into_iter()
            .map(|r| TextRange {
                start: pos(r.start),
                end: pos(r.end),
            })
            .collect(),
        primary: state.primary as usize,
        text: state.text,
    }
}

fn set_items(state: &Entity<CommandState>, labels: Vec<String>, cx: &mut App) {
    let items: Vec<CommandItem> = labels
        .into_iter()
        .enumerate()
        .map(|(i, label)| CommandItem::new(i.to_string(), label))
        .collect();
    state.update(cx, |state, cx| state.set_entries(items, cx));
}

fn join_label(heading: &str, detail: &str) -> String {
    if detail.is_empty() {
        heading.to_owned()
    } else {
        format!("{heading}  \u{00B7}  {detail}")
    }
}

/// A pressed key against a bound one, by modifiers and key name.
fn same_key(bound: &Keystroke, pressed: &Keystroke) -> bool {
    let (a, b) = (&bound.modifiers, &pressed.modifiers);
    a.control == b.control
        && a.alt == b.alt
        && a.shift == b.shift
        && a.platform == b.platform
        && bound.key.eq_ignore_ascii_case(&pressed.key)
}

/// Minimize, maximize or restore, and close, drawn like the system's.
/// Each is marked as that button for Windows, which then handles clicks,
/// hovering for snap layouts and the like; they occlude the drag area.
fn render_window_buttons(window: &Window, theme: &Theme) -> impl IntoElement {
    let (text, hover) = (theme.color("text-active"), theme.color("card-active"));
    // Segoe Fluent Icons (Windows 11) has the caption glyphs at these points.
    let button = |id: &'static str, glyph: char, area: WindowControlArea| {
        let close = matches!(area, WindowControlArea::Close);
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(46.))
            .h(px(CAPTION_HEIGHT))
            .font_family("Segoe Fluent Icons")
            .text_size(px(10.))
            .text_color(rgb(text))
            .occlude()
            .window_control_area(area)
            .hover(move |style| {
                if close {
                    style.bg(rgb(0xC42B1C)).text_color(rgb(0xFFFFFF))
                } else {
                    style.bg(rgb(hover))
                }
            })
            .child(glyph.to_string())
    };
    let maximize = if window.is_maximized() {
        '\u{E923}'
    } else {
        '\u{E922}'
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .child(button("minimize", '\u{E921}', WindowControlArea::Min))
        .child(button("maximize", maximize, WindowControlArea::Max))
        .child(button("close", '\u{E8BB}', WindowControlArea::Close))
}

/// Whether a wheel event of `lines` goes on to a program that reads the
/// mouse. The terminal sends such a program one scroll per wheel event,
/// whatever its size, so a touchpad's or high-resolution wheel's many small
/// events would each scroll a whole step. Movement is collected instead,
/// and one event goes through per notch's worth (`notch` lines), as an
/// ordinary wheel sends it. A change of direction starts over.
fn wheel_step(pending: &Cell<f32>, lines: f32, notch: f32) -> bool {
    if lines == 0. {
        return false;
    }
    let mut total = pending.get();
    if total != 0. && total.signum() != lines.signum() {
        total = 0.;
    }
    total += lines;
    let through = total.abs() + 1e-3 >= notch;
    if through {
        total -= notch * total.signum();
    }
    pending.set(total);
    through
}

/// Lines one wheel notch scrolls, from the system setting (3 by default).
fn wheel_lines() -> f32 {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, value: *mut std::ffi::c_void, ini: u32) -> i32;
        }
        const SPI_GETWHEELSCROLLLINES: u32 = 0x0068;
        let mut lines: u32 = 3;
        // SAFETY: the value points at a u32, as this action asks.
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&mut lines as *mut u32).cast(), 0)
        };
        // u32::MAX means "a page"; one step is enough of a notch there.
        if ok != 0 && lines > 0 && lines != u32::MAX {
            return lines as f32;
        }
    }
    3.
}

/// Scrolls `scroll` sideways with the wheel anywhere over the element it is
/// laid over (absolutely, filling it): sideways input as it is, else the wheel
/// turned sideways. For strips whose items block the mouse.
fn wheel_scroller(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                    return;
                }
                let delta = event.delta.pixel_delta(px(BAR_SCROLL_LINE));
                let step = if delta.x.is_zero() { delta.y } else { delta.x };
                let mut offset = scroll.offset();
                let max = scroll.max_offset().x;
                offset.x = (offset.x + step).clamp(-max, px(0.));
                if offset != scroll.offset() {
                    scroll.set_offset(offset);
                    window.refresh();
                }
                cx.stop_propagation();
            });
        },
    )
    // Pinned to the corner: an absolute element without insets sits where
    // it would have flowed, which in a block container is below the strip.
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// How far one wheel line scrolls a strip (a notch is three).
const BAR_SCROLL_LINE: f32 = 40.;
/// The repo strip's height, under the window buttons.
const STRIP_HEIGHT: f32 = 20.;
/// The widest the window buttons' column (and the strip under them) gets.
const STATUS_MAX_WIDTH: f32 = 520.;
/// The title bar, as tall as the session cards.
const TITLEBAR_HEIGHT: f32 = 52.;
/// The window buttons, at the top of the title bar's right end.
const CAPTION_HEIGHT: f32 = 30.;
/// How wide a divider is to the pointer, around its 1px line.
const DIVIDER_GRAB: f32 = 5.;
/// What one resize key moves a divider by, as a share of its split.
const RESIZE_STEP: f32 = 0.05;

/// A source whose programs start with `shape` as the cursor and can still
/// change it, as WezTerm's default cursor style works. (The element's
/// appearance setting would override what programs ask for, Helix included.)
struct DefaultCursor<S>(S, CursorShape);

impl<S: FrameSource> FrameSource for DefaultCursor<S> {
    fn start(
        self: Box<Self>,
        sink: FrameSink,
        options: StartOptions,
    ) -> std::io::Result<Box<dyn FrameHandle>> {
        let options = options.with_cursor(self.1, false);
        Box::new(self.0).start(sink, options)
    }
}

/// `hx-pane` beside this executable, else whichever the PATH finds.
fn default_hx_pane() -> PathBuf {
    let name = if cfg!(windows) { "hx-pane.exe" } else { "hx-pane" };
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(name)))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// PATH with this executable's directory first, so `hxw` works in panes.
fn path_with_exe_dir() -> Option<String> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let mut paths = vec![dir];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    std::env::join_paths(paths)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.is_window_active()
            && let Some(index) = self.active_index()
        {
            self.tabs[index].attention = false;
        }
        if self.refocus && self.picker.is_none() && self.panel.is_none() {
            self.refocus = false;
            if let Some(pane) = self.focused_pane().and_then(|id| self.panes.get(&id)) {
                pane.view.focus(window, cx);
            }
        }
        let body = match self.active_index() {
            Some(index) => {
                let tab = &self.tabs[index];
                self.split_bounds.borrow_mut().clear();
                match tab.zoomed {
                    Some(pane) => self.render_node(&Node::Leaf(pane), pane, true, Vec::new(), cx),
                    None => {
                        let single = tab.root.visible_panes().len() == 1;
                        let root = tab.root.clone();
                        self.render_node(&root, tab.focused, single, Vec::new(), cx)
                    }
                }
            }
            None => div().size_full().flex().justify_center().items_center()
                .children(self.folders.as_ref().map(|(picker, _)| picker.clone())).into_any_element(),
        };
        let picker = self.picker.as_ref().map(|picker| {
            let this = cx.entity().downgrade();
            CommandDialog::new("picker", &picker.state)
                .open(true)
                .empty(if picker.loading.is_some() {
                    "Loading\u{2026}"
                } else {
                    "Nothing matches."
                })
                .on_open_change(move |open, _, cx| {
                    if !open {
                        let _ = this.update(cx, |this, cx| this.close_picker(cx));
                    }
                })
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.settings.theme.color("background")))
            .capture_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(Self::drag_divider))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .child(self.render_top(window, cx))
            .child(
                div()
                    .flex_1()
                    .relative()
                    .overflow_hidden()
                    .child(body)
                    .children(self.panel.clone().map(|panel| {
                        // Blocks the mouse for the panes under it: a click
                        // there would otherwise focus a pane, and keys would
                        // go to it unseen.
                        div().absolute().inset_0().occlude().child(panel)
                    })),
            )
            .children(picker)
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;

    #[test]
    fn opening_focuses_without_moving_and_restoring_moves_without_refocusing() {
        let mut tab = Tab {
            id: 1,
            root: Node::Leaf(1),
            focused: 1,
            zoomed: Some(1),
            attention: false,
            created: 1,
        };
        tab.root.split(1, 2, Direction::Down, 0.3);
        let original = tab.root.clone();
        tab.show_editor(2, false, 0.6, None);
        assert_eq!(tab.root, original);
        assert_eq!(tab.focused, 2);
        assert_eq!(tab.zoomed, None);

        tab.focused = 1;
        tab.zoomed = Some(1);
        tab.show_editor(2, true, 0.6, None);
        assert_eq!(tab.root.neighbor(1, Direction::Right), Some(2));
        assert_eq!(tab.focused, 1);
        assert_eq!(tab.zoomed, None);
    }

    #[test]
    fn reopened_editor_gets_only_its_profile_fields() {
        let meta = BTreeMap::from([
            ("editor-cwd".into(), "/project".into()),
            ("display".into(), "private".into()),
            ("editor-meta.task".into(), "123".into()),
            ("editor-meta.role".into(), "editor".into()),
        ]);
        assert_eq!(
            editor_metadata(&meta),
            BTreeMap::from([
                ("task".into(), "123".into()),
                ("role".into(), "editor".into()),
            ])
        );
    }

    #[test]
    fn wheel_steps_once_per_notch() {
        let pending = Cell::new(0.);
        // An ordinary notch goes straight through.
        assert!(wheel_step(&pending, 3., 3.));
        assert_eq!(pending.get(), 0.);
        // A touchpad's quarter notches: one in four goes through.
        let through: Vec<bool> = (0..8).map(|_| wheel_step(&pending, 0.75, 3.)).collect();
        assert_eq!(through, [false, false, false, true, false, false, false, true]);
        // Turning back starts over.
        assert!(!wheel_step(&pending, 2., 3.));
        assert!(!wheel_step(&pending, -2., 3.));
        assert!(wheel_step(&pending, -1., 3.));
    }

    #[test]
    fn file_links_give_their_path_and_place() {
        let at = |line, column| Some(TextPos { line, column });
        let link = |url: &str| file_link(url).map(|(p, at)| (p.to_string_lossy().into_owned(), at));
        let (root_uri, root_path) = if cfg!(windows) {
            ("file:///C:/Users", "C:/Users")
        } else {
            ("file:///home", "/home")
        };
        assert_eq!(
            link(&format!("{root_uri}/A%20B/x.cs#L12")),
            Some((format!("{root_path}/A B/x.cs"), at(11, 0)))
        );
        assert_eq!(
            link(&format!("{root_uri}/x.cs#L12C5-L20")),
            Some((format!("{root_path}/x.cs"), at(11, 4)))
        );
        assert_eq!(link(&format!("{root_uri}/x.cs")), Some((format!("{root_path}/x.cs"), None)));
        assert_eq!(link(r"C:\src\a.cs(42,16)"), Some((r"C:\src\a.cs".into(), at(41, 15))));
        assert_eq!(link(r"C:\src\a.cs(42)"), Some((r"C:\src\a.cs".into(), at(41, 0))));
        assert_eq!(link("D:/x/b.rs:12:5"), Some(("D:/x/b.rs".into(), at(11, 4))));
        assert_eq!(link("D:/x/b.rs:12"), Some(("D:/x/b.rs".into(), at(11, 0))));
        assert_eq!(link(r"E:\c.txt"), Some((r"E:\c.txt".into(), None)));
        assert_eq!(link("https://example.com/a.rs"), None);
    }

    #[test]
    fn a_path_is_within_the_deepest_directory_holding_it() {
        let file = Path::new("git/Plugins/Shop/src/Order.cs");
        assert_eq!(within(file, Path::new("git/Plugins/Shop")), Some(3));
        assert_eq!(within(file, Path::new("git")), Some(1));
        assert_eq!(within(file, Path::new("git/Plugins/Shopify")), None);
        assert_eq!(within(file, Path::new("")), None);
        if cfg!(windows) {
            let file = Path::new(r"C:\git\Plugins\Shop\src\Order.cs");
            assert_eq!(within(file, Path::new(r"c:\GIT\plugins\shop\")), Some(4));
            assert_eq!(within(Path::new("C:/git/a.rs"), Path::new(r"C:\git")), Some(2));
        }
    }
}
