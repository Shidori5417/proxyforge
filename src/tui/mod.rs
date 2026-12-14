//! Interactive terminal dashboard.
//!
//! `--tui` opens a live view of a running batch: results stream in while the
//! user browses, filters and sorts them. `S` opens a settings panel whose
//! Enter restarts the batch with the edited options, and `R` re-runs every
//! dead endpoint with the current settings.

mod model;
pub mod settings;
pub mod ui;

use std::io::{IsTerminal, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::checker::{self, CheckSettings};
use crate::cli::Sort;
use crate::proxy::Proxy;
use crate::report::CheckResult;
use crate::tui::settings::{Panel, RunSettings};

pub use model::{Dashboard, Filter};
pub use settings::RunSettings as PublicRunSettings;
pub use ui::View;

/// Settings the dashboard needs beyond the check options.
#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub workers: usize,
    pub show_credentials: bool,
    pub sort: Sort,
    /// File the `e` key writes to; mirrors `--save` when given.
    pub export_path: String,
}

/// What the event handler wants the run loop to do.
#[derive(Debug, Clone, PartialEq)]
enum Action {
    Quit,
    Export,
    Recheck,
    /// Apply edited settings and restart the batch.
    Apply(RunSettings),
    /// Open the settings panel.
    OpenPanel,
    /// Re-check every dead endpoint.
    RerunDead,
    Browse,
}

/// Owns all background check workers for one settings generation.
///
/// The initial run, dead-proxy re-runs (`R`) and single re-checks (`r`) all
/// share this generation's cancel flag and result channel. Replacing the batch
/// on settings apply cancels and aborts every task from the previous
/// generation and drops its receiver so stale results never reach the new
/// [`Dashboard`].
struct Batch {
    cancel: Arc<AtomicBool>,
    sender: UnboundedSender<CheckResult>,
    receiver: UnboundedReceiver<CheckResult>,
    tasks: Vec<JoinHandle<()>>,
}

impl Batch {
    fn start(proxies: Vec<Proxy>, settings: &Arc<CheckSettings>, concurrency: usize) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = unbounded_channel();
        let tasks = checker::spawn_workers(
            proxies,
            Arc::clone(settings),
            concurrency.max(1),
            Arc::clone(&cancel),
            sender.clone(),
        );
        Self {
            cancel,
            sender,
            receiver,
            tasks,
        }
    }

    /// Spawns extra workers (used by `RerunDead`) tied to the same cancel
    /// handle and channel as the current batch.
    fn spawn_more(
        &mut self,
        proxies: Vec<Proxy>,
        settings: &Arc<CheckSettings>,
        concurrency: usize,
    ) {
        self.tasks.retain(|handle| !handle.is_finished());
        let extra = checker::spawn_workers(
            proxies,
            Arc::clone(settings),
            concurrency.max(1),
            Arc::clone(&self.cancel),
            self.sender.clone(),
        );
        self.tasks.extend(extra);
    }

    /// Re-checks a single endpoint (used by `Recheck`) under the current
    /// generation.
    fn spawn_single(&mut self, proxy: Proxy, settings: &Arc<CheckSettings>) {
        self.tasks.retain(|handle| !handle.is_finished());
        let cancel = Arc::clone(&self.cancel);
        let settings = Arc::clone(settings);
        let sender = self.sender.clone();
        self.tasks.push(tokio::spawn(async move {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let result = checker::check_proxy(&proxy, &settings).await;
            if !cancel.load(Ordering::Relaxed) {
                let _ = sender.send(result);
            }
        }));
    }

    async fn recv(&mut self) -> Option<CheckResult> {
        self.receiver.recv().await
    }

    fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        for handle in self.tasks.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Terminal-independent state of a running TUI session.
struct TuiState {
    app: Dashboard,
    view: View,
    panel: Option<Panel>,
    settings: Arc<CheckSettings>,
    current: RunSettings,
    all_proxies: Vec<Proxy>,
    sort: Sort,
    batch: Batch,
}

impl TuiState {
    fn new(proxies: Vec<Proxy>, settings: Arc<CheckSettings>, config: &TuiConfig) -> Self {
        let total = proxies.len();
        let view = View {
            judge: judge_label(&settings),
            workers: config.workers,
            show_credentials: config.show_credentials,
            export_path: config.export_path.clone(),
        };
        let app = Dashboard::new(total, config.sort);
        let current = RunSettings::from_settings(&settings, config.workers);
        let all_proxies = proxies.clone();
        let batch = Batch::start(proxies, &settings, current.concurrency);
        Self {
            app,
            view,
            panel: None,
            settings,
            current,
            all_proxies,
            sort: config.sort,
            batch,
        }
    }

    /// Executes an action and returns `true` when the dashboard should exit.
    fn apply_action(&mut self, action: Action) -> bool {
        match action {
            Action::Quit => return true,
            Action::Export => export(&mut self.app, &self.view),
            Action::Recheck => {
                if let Some(selected) = self.app.selected().cloned() {
                    self.app
                        .notice(format!("re-checking {}", selected.proxy.redacted()));
                    self.batch.spawn_single(selected.proxy, &self.settings);
                }
            }
            Action::Apply(edited) => match edited.apply(&self.settings) {
                Ok(applied) => {
                    self.batch.cancel();
                    self.settings = Arc::new(applied);
                    self.current = edited;
                    self.app = Dashboard::new(self.all_proxies.len(), self.sort);
                    self.batch = Batch::start(
                        self.all_proxies.clone(),
                        &self.settings,
                        self.current.concurrency,
                    );
                    self.view.judge = judge_label(&self.settings);
                    self.view.workers = self.current.concurrency;
                    self.app.notice("restarted with the new settings");
                }
                Err(error) => {
                    self.app.notice(format!("cannot apply: {error}"));
                }
            },
            Action::OpenPanel => {
                self.panel = Some(self.current.clone().panel());
            }
            Action::RerunDead => {
                let dead = self.app.dead_proxies();
                if dead.is_empty() {
                    self.app.notice("no dead endpoint to re-check");
                } else {
                    let count = dead.len();
                    self.batch
                        .spawn_more(dead, &self.settings, self.current.concurrency);
                    self.app
                        .notice(format!("re-checking {count} dead endpoints"));
                }
            }
            Action::Browse => {}
        }
        false
    }
}

/// Owns the background event-reader thread and stops it on drop.
struct EventReader {
    cancel: Arc<AtomicBool>,
    receiver: UnboundedReceiver<Event>,
}

impl EventReader {
    fn start() -> Self {
        let (sender, receiver) = unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        spawn_event_reader(sender, Arc::clone(&cancel));
        Self { cancel, receiver }
    }

    async fn recv(&mut self) -> Option<Event> {
        self.receiver.recv().await
    }
}

impl Drop for EventReader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Runs the dashboard until the user quits.
///
/// The checks keep running in the background; leaving the dashboard cancels
/// the remaining work and restores the terminal.
pub async fn run(
    proxies: Vec<Proxy>,
    settings: Arc<CheckSettings>,
    config: TuiConfig,
) -> Result<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        bail!("--tui needs an interactive terminal; use --quiet or --format for piping");
    }

    let mut session = TerminalSession::start()?;
    let mut state = TuiState::new(proxies, settings, &config);
    let mut events = EventReader::start();

    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut results_open = true;
    let mut events_open = true;
    let mut quit = false;

    while !quit {
        tokio::select! {
            _ = ticker.tick() => {
                session.draw(&mut state.app, &state.view, state.panel.as_ref())?;
            }
            received = state.batch.recv(), if results_open => {
                match received {
                    Some(result) => state.app.push(result),
                    None => results_open = false,
                }
            }
            event = events.recv(), if events_open => {
                match event {
                    Some(event) => {
                        let action = handle_event(event, &mut state.app, &mut state.panel, &state.current);
                        if matches!(action, Action::Apply(_)) {
                            results_open = true;
                        }
                        quit = state.apply_action(action);
                        session.draw(&mut state.app, &state.view, state.panel.as_ref())?;
                    }
                    None => events_open = false,
                }
            }
        }
    }

    state.batch.cancel();
    Ok(())
}

/// Short label for the header, taken from the first judge.
fn judge_label(settings: &CheckSettings) -> String {
    settings
        .judges
        .first()
        .map(|target| target.host_header())
        .unwrap_or_else(|| "judge".into())
}

/// Writes the visible alive endpoints to the configured export file.
fn export(app: &mut Dashboard, view: &View) {
    let path = &view.export_path;
    let text = app.export_endpoints(view.show_credentials);
    if text.is_empty() {
        app.notice("nothing to export: no alive endpoint is visible");
        return;
    }

    let count = text.lines().count();
    match crate::output::write_export(path, &text, false) {
        Ok(()) => app.notice(format!("exported {count} endpoints to {path}")),
        Err(error) => app.notice(format!("cannot write {path}: {error}")),
    }
}

/// Owns the terminal state and restores it on drop, including on panic.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalSession {
    fn start() -> Result<Self> {
        enable_raw_mode().context("cannot enable raw mode")?;

        let mut stdout = std::io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, Hide, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(error).context("cannot enter the alternate screen");
        }

        let terminal =
            Terminal::new(CrosstermBackend::new(stdout)).context("cannot create the terminal")?;

        install_panic_hook();
        Ok(Self { terminal })
    }

    fn draw(&mut self, app: &mut Dashboard, view: &View, panel: Option<&Panel>) -> Result<()> {
        self.terminal
            .draw(|frame| ui::draw(frame, app, view, panel))
            .context("cannot draw the dashboard")?;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            Show,
            DisableMouseCapture
        );
        let _ = self.terminal.show_cursor();
    }
}

/// Restores the terminal before a panic message is printed.
fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                std::io::stdout(),
                LeaveAlternateScreen,
                Show,
                DisableMouseCapture
            );
            previous(info);
        }));
    });
}

/// Reads terminal events on a blocking thread until the dashboard closes.
fn spawn_event_reader(sender: UnboundedSender<Event>, cancel: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !cancel.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(100)) {
                Ok(true) => match event::read() {
                    Ok(event) => {
                        if sender.send(event).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
}

/// Applies one terminal event to the dashboard and says what to do next.
fn handle_event(
    event: Event,
    app: &mut Dashboard,
    panel: &mut Option<Panel>,
    current: &RunSettings,
) -> Action {
    app.clear_notice();

    // While the settings panel is open, every key edits it. Enter and Esc
    // close the panel; everything else keeps it open.
    if panel.is_some() {
        let mut open = panel.take().expect("checked above");
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            return match key.code {
                // Applying closes the panel; a failed apply reports through
                // the notice and leaves the dashboard untouched.
                KeyCode::Enter => Action::Apply(open.snapshot()),
                KeyCode::Esc => Action::Browse,
                KeyCode::Up | KeyCode::BackTab => {
                    open.focus_prev();
                    *panel = Some(open);
                    Action::Browse
                }
                KeyCode::Down | KeyCode::Tab => {
                    open.focus_next();
                    *panel = Some(open);
                    Action::Browse
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    *panel = Some(open);
                    Action::Quit
                }
                _ => {
                    open.edit(key);
                    *panel = Some(open);
                    Action::Browse
                }
            };
        }
        *panel = Some(open);
        return Action::Browse;
    }

    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => handle_key(key, app, current),
        Event::Mouse(mouse) => {
            handle_mouse(mouse, app);
            Action::Browse
        }
        _ => Action::Browse,
    }
}

fn handle_key(key: KeyEvent, app: &mut Dashboard, current: &RunSettings) -> Action {
    match key.code {
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Esc => {
            if app.help {
                app.toggle_help();
                Action::Browse
            } else {
                Action::Quit
            }
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::Quit,
        KeyCode::Char('?') => {
            app.toggle_help();
            Action::Browse
        }
        KeyCode::Char('S') => {
            let _ = current;
            Action::OpenPanel
        }
        KeyCode::Char('e') => Action::Export,
        KeyCode::Char('r') => Action::Recheck,
        KeyCode::Char('R') => Action::RerunDead,
        KeyCode::Char('f') => {
            app.cycle_filter();
            Action::Browse
        }
        KeyCode::Char('s') => {
            app.cycle_sort();
            Action::Browse
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.select_prev();
            Action::Browse
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.select_next();
            Action::Browse
        }
        KeyCode::PageUp => {
            app.select_page(-10);
            Action::Browse
        }
        KeyCode::PageDown => {
            app.select_page(10);
            Action::Browse
        }
        KeyCode::Home | KeyCode::Char('g') => {
            app.select_first();
            Action::Browse
        }
        KeyCode::End | KeyCode::Char('G') => {
            app.select_last();
            Action::Browse
        }
        _ => Action::Browse,
    }
}

fn handle_mouse(mouse: MouseEvent, app: &mut Dashboard) {
    match mouse.kind {
        MouseEventKind::ScrollDown => app.select_next(),
        MouseEventKind::ScrollUp => app.select_prev(),
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(index) = app.row_at(mouse.row) {
                app.select_visible_index(index);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{Protocol, Proxy};
    use crate::transport::Target;
    use model::Geometry;
    use std::time::Duration;

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn current() -> RunSettings {
        RunSettings {
            judges: "https://httpbin.org/get".into(),
            timeout: 8,
            concurrency: 100,
            retries: 0,
            detect: false,
        }
    }

    fn dashboard_with(rows: usize) -> Dashboard {
        let mut app = Dashboard::new(rows, Sort::Latency);
        for port in 1..=rows as u16 {
            app.push(CheckResult::alive(
                Proxy::new(Protocol::Http, "10.0.0.1", port),
                Duration::from_millis(10),
                Some(200),
            ));
        }
        app
    }

    #[test]
    fn q_quits() {
        let mut app = dashboard_with(0);
        assert_eq!(
            handle_event(press(KeyCode::Char('q')), &mut app, &mut None, &current()),
            Action::Quit
        );
    }

    #[test]
    fn escape_closes_help_before_quitting() {
        let mut app = dashboard_with(0);
        app.toggle_help();
        assert_eq!(
            handle_event(press(KeyCode::Esc), &mut app, &mut None, &current()),
            Action::Browse
        );
        assert!(!app.help);
        assert_eq!(
            handle_event(press(KeyCode::Esc), &mut app, &mut None, &current()),
            Action::Quit
        );
    }

    #[test]
    fn f_and_s_change_the_view() {
        let mut app = dashboard_with(0);
        assert_eq!(
            handle_event(press(KeyCode::Char('f')), &mut app, &mut None, &current()),
            Action::Browse
        );
        assert_eq!(app.filter(), Filter::Alive);
        assert_eq!(
            handle_event(press(KeyCode::Char('s')), &mut app, &mut None, &current()),
            Action::Browse
        );
        assert_eq!(app.sort(), Sort::Proxy);
    }

    #[test]
    fn export_recheck_rerun_request_side_effects() {
        let mut app = dashboard_with(0);
        assert_eq!(
            handle_event(press(KeyCode::Char('e')), &mut app, &mut None, &current()),
            Action::Export
        );
        assert_eq!(
            handle_event(press(KeyCode::Char('r')), &mut app, &mut None, &current()),
            Action::Recheck
        );
        assert_eq!(
            handle_event(press(KeyCode::Char('R')), &mut app, &mut None, &current()),
            Action::RerunDead
        );
    }

    #[test]
    fn shift_s_opens_the_settings_panel() {
        let mut app = dashboard_with(0);
        assert_eq!(
            handle_event(press(KeyCode::Char('S')), &mut app, &mut None, &current()),
            Action::OpenPanel
        );
    }

    #[test]
    fn panel_keys_edit_fields_instead_of_the_dashboard() {
        let mut app = dashboard_with(0);
        let mut panel = Some(current().panel());

        // Moving between fields does not touch the dashboard.
        assert_eq!(
            handle_event(press(KeyCode::Down), &mut app, &mut panel, &current()),
            Action::Browse
        );
        let open = panel.as_ref().unwrap();
        assert_eq!(open.field, 1);

        // ◀ ▶ adjust the focused number.
        handle_event(press(KeyCode::Right), &mut app, &mut panel, &current());
        assert_eq!(panel.as_ref().unwrap().settings.timeout, 9);

        // Typing goes into the field, not the proxy list.
        handle_event(press(KeyCode::Char('5')), &mut app, &mut panel, &current());

        // Enter applies the edited settings.
        let action = handle_event(press(KeyCode::Enter), &mut app, &mut panel, &current());
        let Action::Apply(edited) = action else {
            panic!("expected Apply, got {action:?}");
        };
        assert_eq!(edited.timeout, 5);
    }

    #[test]
    fn escape_closes_the_panel_without_applying() {
        let mut app = dashboard_with(0);
        let mut panel = Some(current().panel());
        assert_eq!(
            handle_event(press(KeyCode::Esc), &mut app, &mut panel, &current()),
            Action::Browse
        );
        assert!(panel.is_none());
    }

    #[test]
    fn navigation_keys_move_the_cursor() {
        let mut app = dashboard_with(2);
        assert_eq!(
            handle_event(press(KeyCode::Down), &mut app, &mut None, &current()),
            Action::Browse
        );
        assert_eq!(app.selected_index(), 1);
        assert_eq!(
            handle_event(press(KeyCode::Char('k')), &mut app, &mut None, &current()),
            Action::Browse
        );
        assert_eq!(app.selected_index(), 0);
    }

    #[test]
    fn mouse_wheel_scrolls_and_click_selects() {
        let mut app = dashboard_with(2);
        app.set_table_geometry(
            0,
            Geometry {
                x: 0,
                y: 5,
                width: 100,
                height: 20,
            },
        );

        let scroll_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            handle_event(scroll_down, &mut app, &mut None, &current()),
            Action::Browse
        );
        assert_eq!(app.selected_index(), 1);

        let click_first = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 7,
            modifiers: KeyModifiers::NONE,
        });
        handle_event(click_first, &mut app, &mut None, &current());
        assert_eq!(app.selected_index(), 0);
    }

    #[test]
    fn non_key_and_release_events_are_ignored() {
        let mut app = dashboard_with(0);
        assert_eq!(
            handle_event(Event::Resize(80, 24), &mut app, &mut None, &current()),
            Action::Browse
        );

        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(
            handle_event(release, &mut app, &mut None, &current()),
            Action::Browse
        );
    }

    #[test]
    fn any_event_clears_the_notice() {
        let mut app = dashboard_with(0);
        app.notice("exported");
        handle_event(press(KeyCode::Char('j')), &mut app, &mut None, &current());
        assert_eq!(app.current_notice(), None);
    }

    #[test]
    fn dead_proxies_feed_the_rerun_action() {
        let mut app = Dashboard::new(2, Sort::Latency);
        app.push(CheckResult::alive(
            Proxy::new(Protocol::Http, "10.0.0.1", 1),
            Duration::from_millis(10),
            Some(200),
        ));
        app.push(CheckResult::dead(
            Proxy::new(Protocol::Http, "10.0.0.2", 2),
            Duration::from_millis(10),
            "refused",
        ));
        let dead = app.dead_proxies();
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0].port, 2);
        let _ = Target::parse("http://example.com/");
    }

    async fn spawn_mock_http_proxy() -> std::net::SocketAddr {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut headers = Vec::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        headers.push(line);
                    }
                    let mut parts = request_line.trim_end().split(' ');
                    let method = parts.next().unwrap_or("GET");
                    let uri = parts.next().unwrap_or_default();
                    let version = parts.next().unwrap_or("HTTP/1.1");
                    let Ok(url) = url::Url::parse(uri) else {
                        return;
                    };
                    let host = url.host_str().unwrap_or("127.0.0.1");
                    let port = url.port_or_known_default().unwrap_or(80);
                    let path = url.path();

                    let client = reader.into_inner();
                    if let Ok(mut upstream) = TcpStream::connect((host, port)).await {
                        let mut forwarded = format!("{method} {path} {version}\r\n");
                        for header in headers {
                            forwarded.push_str(&header);
                        }
                        forwarded.push_str("Connection: close\r\n\r\n");
                        let _ = upstream.write_all(forwarded.as_bytes()).await;
                        let (mut cr, mut cw) = client.into_split();
                        let (mut ur, mut uw) = upstream.into_split();
                        let _ = tokio::join!(
                            tokio::io::copy(&mut cr, &mut uw),
                            tokio::io::copy(&mut ur, &mut cw),
                        );
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn rerun_dead_is_cancelled_and_isolated_when_settings_are_applied() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let proxy_addr = spawn_mock_http_proxy().await;

        // Old judge: 1st request fails immediately (503) so the initial batch
        // marks the proxy dead; 2nd request (from RerunDead) blocks until
        // released so Apply definitely happens while RerunDead is in flight.
        let old_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_judge_addr = old_listener.local_addr().unwrap();
        let old_hits = Arc::new(AtomicUsize::new(0));
        let rerun_in_flight = Arc::new(Notify::new());
        let release_old = Arc::new(Notify::new());
        {
            let old_hits = Arc::clone(&old_hits);
            let rerun_in_flight = Arc::clone(&rerun_in_flight);
            let release_old = Arc::clone(&release_old);
            tokio::spawn(async move {
                while let Ok((stream, _)) = old_listener.accept().await {
                    let old_hits = Arc::clone(&old_hits);
                    let rerun_in_flight = Arc::clone(&rerun_in_flight);
                    let release_old = Arc::clone(&release_old);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stream);
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n"
                            {
                                break;
                            }
                        }
                        let hit = old_hits.fetch_add(1, Ordering::SeqCst);
                        if hit >= 1 {
                            rerun_in_flight.notify_one();
                            release_old.notified().await;
                        }
                        let mut stream = reader.into_inner();
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    });
                }
            });
        }

        // New judge: always responds 200 with a distinct exit IP.
        let new_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_judge_addr = new_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = new_listener.accept().await {
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let body = r#"{"origin":"203.0.113.99","headers":{}}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let mut stream = reader.into_inner();
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let proxy = Proxy::new(Protocol::Http, "127.0.0.1", proxy_addr.port());
        let initial_settings = Arc::new(CheckSettings {
            judges: vec![Target::parse(&format!("http://{old_judge_addr}/get")).unwrap()],
            timeout: Duration::from_secs(3),
            retries: 0,
            expect: None,
            detect: false,
            geo: None,
            anonymity: true,
            local_ip: Some("198.51.100.1".into()),
        });
        let config = TuiConfig {
            workers: 2,
            show_credentials: false,
            sort: Sort::Latency,
            export_path: "proxyforge-export.txt".into(),
        };

        let mut state = TuiState::new(vec![proxy.clone()], initial_settings, &config);

        // Wait for the initial batch to mark the proxy dead.
        let initial = tokio::time::timeout(Duration::from_secs(3), state.batch.recv())
            .await
            .expect("initial result timed out")
            .expect("channel open");
        assert!(!initial.alive);
        state.app.push(initial);
        assert_eq!(state.app.dead(), 1);

        // Start RerunDead (R) and wait until its worker is actively talking to old_judge.
        let old_cancel = Arc::clone(&state.batch.cancel);
        let old_sender = state.batch.sender.clone();
        assert!(!old_cancel.load(Ordering::Relaxed));

        state.apply_action(Action::RerunDead);
        tokio::time::timeout(Duration::from_secs(3), rerun_in_flight.notified())
            .await
            .expect("RerunDead worker should hit old judge");

        // Also queue an unread stale result on the old channel to ensure it is dropped.
        old_sender
            .send(CheckResult::dead(
                proxy.clone(),
                Duration::from_millis(1),
                "stale buffered result",
            ))
            .unwrap();

        // Apply new settings pointing to new_judge (S + Enter).
        let mut edited = state.current.clone();
        edited.judges = format!("http://{new_judge_addr}/get");
        state.apply_action(Action::Apply(edited));

        // The shared cancel handle used by RerunDead must now be set.
        assert!(old_cancel.load(Ordering::Relaxed));
        // Old senders can no longer deliver anything because the old receiver was dropped.
        assert!(
            old_sender
                .send(CheckResult::dead(
                    proxy,
                    Duration::from_millis(1),
                    "late stale result",
                ))
                .is_err()
        );

        // Release the blocked old judge handler so any leaked worker would try to report.
        release_old.notify_waiters();

        // The new Dashboard receives only the fresh alive result from new_judge.
        let fresh = tokio::time::timeout(Duration::from_secs(3), state.batch.recv())
            .await
            .expect("new batch result timed out")
            .expect("new channel open");
        state.app.push(fresh);

        assert_eq!(state.app.checked(), 1);
        assert_eq!(state.app.alive(), 1);
        assert_eq!(state.app.dead(), 0);
        assert_eq!(
            state.app.visible()[0].exit_ip.as_deref(),
            Some("203.0.113.99")
        );

        // Confirm no late stale result arrives on the new batch channel.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), state.batch.recv())
                .await
                .is_err()
        );
    }

    #[test]
    fn event_reader_drop_sets_cancel_flag() {
        let (_sender, receiver) = unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let reader = EventReader {
            cancel: Arc::clone(&cancel),
            receiver,
        };
        assert!(!cancel.load(Ordering::Relaxed));
        drop(reader);
        assert!(cancel.load(Ordering::Relaxed));
    }
}
