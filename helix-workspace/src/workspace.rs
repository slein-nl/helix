//! Tabs of split and stacked terminal panes, parked panes, the session
//! bar, pickers, key bindings and the control requests that drive them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui_cn::terminal::{
    Engine, EngineOptions, FrameHandle, FrameSink, FrameSource, LocalPty, LocalTerminalOptions,
    ShellIntegration, StartOptions, TerminalConfig, TerminalEvent, TerminalState, TerminalStatus,
    WorkingDirectory, frame::CursorShape,
};
use gpui_cn::{CommandDialog, CommandEvent, CommandItem, CommandState};
use gpui_kit::{prelude::*, *};
use hx_workspace::{
    Direction, Foreground, Listing, PANE_ENV, PaneId, PaneInfo, Placement, Request, Response,
    SOCKET_ENV, StackInfo, StackOp, TabInfo,
};
use serde_json::Value;

use crate::config::{Builtin, Config, KeyAction, Pick, PickSource, fill};
use crate::helix::{HelixLaunch, HelixPane};
use crate::layout::{Axis, Node};

pub type Ask = (Request, async_channel::Sender<Response>);

/// What a pane shows: a program in a terminal, or Helix drawn natively.
#[derive(Clone)]
enum PaneView {
    Terminal(Entity<TerminalState>),
    Helix(Entity<HelixPane>),
}

impl PaneView {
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

struct Pane {
    view: PaneView,
    /// What scripts said about the program in this pane. It belongs to the
    /// pane, not its tab, so it survives parking and moving the pane.
    session: Session,
    /// Closed along with this pane.
    owner: Option<PaneId>,
    label: String,
    meta: BTreeMap<String, String>,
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
    /// Focus the active pane at the next render, once a picker has gone.
    refocus: bool,
    /// A problem to show on the status line until the next one.
    notice: Option<String>,
    _requests: Task<()>,
}

/// What the first tab runs.
pub struct Startup {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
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
            refocus: false,
            notice,
            _requests,
        };
        let pane = this.spawn(startup.cwd, startup.argv, window, cx);
        this.add_tab(pane);
        this.changed(true, window, cx);
        this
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
            .with_cwd(WorkingDirectory::Path(cwd))
            .with_abnormal_exit_runtime(std::time::Duration::ZERO)
            .with_env(SOCKET_ENV, self.socket.to_string_lossy().into_owned())
            .with_env(PANE_ENV, id.to_string());
        if let Some(path) = path_with_exe_dir() {
            options = options.with_env("PATH", path);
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

        let config = self.terminal_config.clone();
        let engine = Engine::new(LocalPty::new(options), EngineOptions::default())
            .with_abnormal_exit_runtime(std::time::Duration::ZERO);
        let source = DefaultCursor(engine, CursorShape::Bar);
        let terminal = cx.new(|cx| TerminalState::new(source, config, window, cx));
        self.add_pane(id, PaneView::Terminal(terminal), window, cx);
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
        leading.extend(args);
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
        self.add_pane(id, PaneView::Helix(helix), window, cx);
        id
    }

    fn add_pane(
        &mut self,
        id: PaneId,
        view: PaneView,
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
                session: Session::default(),
                owner: None,
                label: String::new(),
                meta: BTreeMap::new(),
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

    /// Close `pane` and every pane it owns.
    fn close_pane(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        self.detach(pane);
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
        if focus
            && self.picker.is_none()
            && let Some(pane) = self.panes.get(&focused)
        {
            pane.view.focus(window, cx);
        }
        window.set_window_title(&format!("{title} - Helix Workspace"));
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
            _ => {}
        }
    }

    // ---------- keys ----------

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() {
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
            KeyAction::Run(argv) => self.run(argv),
            KeyAction::Pick(pick) => self.open_picker(pick, window, cx),
        }
    }

    fn builtin(&mut self, builtin: Builtin, window: &mut Window, cx: &mut Context<Self>) {
        match builtin {
            Builtin::NewTab => self.new_tab(window, cx),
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
    fn run(&mut self, argv: Vec<String>) {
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
            Err(e) => self.notice = Some(format!("{program}: {e}")),
        }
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
                        for member in members {
                            items.push(self.member_label(member, cx));
                            picker.choices.push(Choice::Member(member[0]));
                        }
                    }
                }
            }
            PickSource::Command(argv) => {
                let (program, args) = argv.split_first().expect("checked when loading");
                let mut command = self.command(program, args);
                let label = pick.label.clone();
                let template = pick.run.clone();
                let output = cx.background_spawn(async move { command.output() });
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
        output: std::io::Result<std::process::Output>,
        label: &str,
        template: &[String],
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        picker.loading = None;
        let parsed = output
            .map_err(|e| e.to_string())
            .and_then(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                let text = text.trim().trim_start_matches('\u{feff}');
                if text.is_empty() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    return Err(format!("no output{}", if err.is_empty() { String::new() } else { format!(": {}", err.trim()) }));
                }
                serde_json::from_str::<Value>(text).map_err(|e| format!("bad JSON: {e}"))
            });
        let items = match parsed {
            Ok(Value::Array(items)) => items,
            // A single object is a list of one: ConvertTo-Json unwraps arrays of one.
            Ok(item @ Value::Object(_)) => vec![item],
            Ok(_) => Vec::new(),
            Err(e) => {
                self.notice = Some(format!("picker: {e}"));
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
                self.run(argv);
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
        match self.apply(request, window, cx) {
            Ok(response) => response,
            Err(message) => Response::error(message),
        }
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
            Request::GetText { pane } => {
                self.known(pane)?;
                Ok(Response {
                    text: Some(self.panes[&pane].view.text(cx)),
                    ..Response::ok()
                })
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
                    alive: !matches!(
                        v.status(cx),
                        TerminalStatus::Exited(_) | TerminalStatus::Failed(_)
                    ) && !v.is_closed(cx),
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
        let mut bar = div()
            .id("session-bar")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .gap(px(4.))
            .px(px(6.))
            .py(px(5.))
            .bg(rgb(BAR))
            .overflow_x_scroll();
        for (position, index) in self.bar_order().into_iter().enumerate() {
            let tab = &self.tabs[index];
            let active = Some(tab.id) == self.active;
            let (heading, detail) = self.card_text(tab, cx);
            let status = self.status(tab, cx);
            let id = tab.id;
            let hint = if position < 9 {
                format!("{}", position + 1)
            } else {
                String::new()
            };
            let border = if tab.attention {
                rgb(ATTENTION)
            } else if active {
                rgb(ACCENT)
            } else {
                rgb(CARD)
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
                    .bg(rgb(if active { CARD_ACTIVE } else { CARD }))
                    .font_family("Segoe UI")
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(index) = this.tabs.iter().position(|t| t.id == id) {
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
                                    .bg(rgb(status_color(&status))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(if active { TEXT_ACTIVE } else { TEXT }))
                                    .child(heading),
                            )
                            .child(div().text_size(px(11.)).text_color(rgb(DIM)).child(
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
                                    .text_color(rgb(TEXT))
                                    .child(detail),
                            )
                            .child(div().text_color(rgb(status_color(&status))).child(status)),
                    ),
            );
        }
        bar
    }

    /// The active tab's stacks, the shown member in brackets, and any notice.
    fn render_status(&self, cx: &App) -> Option<impl IntoElement> {
        let stacks: Vec<String> = self
            .active_index()
            .map(|i| {
                self.tabs[i]
                    .root
                    .stacks()
                    .into_iter()
                    .filter(|(_, members, _)| members.len() > 1)
                    .map(|(_, members, current)| {
                        members
                            .iter()
                            .enumerate()
                            .map(|(i, m)| {
                                let label = self.member_label(m, cx);
                                if i == current { format!("[{label}]") } else { label }
                            })
                            .collect::<Vec<_>>()
                            .join("  ")
                    })
                    .collect()
            })
            .unwrap_or_default();
        if stacks.is_empty() && self.notice.is_none() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .px(px(8.))
                .py(px(2.))
                .gap(px(12.))
                .bg(rgb(BAR))
                .font_family("Segoe UI")
                .text_size(px(12.))
                .child(
                    div()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(rgb(0xE74856))
                        .child(self.notice.clone().unwrap_or_default()),
                )
                .child(
                    div()
                        .text_color(rgb(TEXT))
                        .whitespace_nowrap()
                        .child(stacks.join("   |   ")),
                ),
        )
    }

    fn render_node(&self, node: &Node, focused: PaneId, single: bool) -> AnyElement {
        match node {
            Node::Leaf(id) => {
                let Some(pane) = self.panes.get(id) else {
                    return div().into_any_element();
                };
                let border = if *id == focused && !single {
                    ACCENT
                } else {
                    BACKGROUND
                };
                div()
                    .size_full()
                    .overflow_hidden()
                    .border_1()
                    .border_color(rgb(border))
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
                Some(member) => self.render_node(member, focused, single),
                None => div().into_any_element(),
            },
            Node::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first = self.render_node(first, focused, single);
                let second = self.render_node(second, focused, single);
                let container = div().flex().size_full().overflow_hidden();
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
                        .child(div().h_full().w(px(1.)).flex_shrink_0().bg(rgb(DIVIDER)))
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
                        .child(div().w_full().h(px(1.)).flex_shrink_0().bg(rgb(DIVIDER)))
                        .child(div().w_full().flex_1().overflow_hidden().child(second)),
                }
                .into_any_element()
            }
        }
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

const BACKGROUND: u32 = 0x0C0C0C;
const BAR: u32 = 0x202020;
const CARD: u32 = 0x2A2A2A;
const CARD_ACTIVE: u32 = 0x3A3A3A;
const ACCENT: u32 = 0x3A96DD;
const ATTENTION: u32 = 0xF9A825;
const DIVIDER: u32 = 0x333333;
const TEXT: u32 = 0xB0B0B0;
const TEXT_ACTIVE: u32 = 0xF2F2F2;
const DIM: u32 = 0x767676;

fn status_color(status: &str) -> u32 {
    match status {
        "working" | "running" | "busy" => 0x3B78FF,
        "waiting" | "input" | "permission" => ATTENTION,
        "idle" | "done" | "ready" => 0x16C60C,
        s if s.starts_with("exited") || s == "failed" || s == "error" => 0xE74856,
        _ => 0x555555,
    }
}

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
        if self.refocus && self.picker.is_none() {
            self.refocus = false;
            if let Some(pane) = self.focused_pane().and_then(|id| self.panes.get(&id)) {
                pane.view.focus(window, cx);
            }
        }
        let body = match self.active_index() {
            Some(index) => {
                let tab = &self.tabs[index];
                match tab.zoomed {
                    Some(pane) => self.render_node(&Node::Leaf(pane), pane, true),
                    None => {
                        let single = tab.root.visible_panes().len() == 1;
                        self.render_node(&tab.root, tab.focused, single)
                    }
                }
            }
            None => div().into_any_element(),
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
            .bg(rgb(BACKGROUND))
            .capture_key_down(cx.listener(Self::key_down))
            .child(self.render_bar(cx))
            .child(div().flex_1().overflow_hidden().child(body))
            .children(self.render_status(cx))
            .children(picker)
    }
}
