//! A light terminal monitor: processes, open ports, and lasting blocks.
//!
//! This file is the screen and the keyboard. Reading lives in `sample` and
//! `ports`, changing things lives in `act` and `block`. One thread, one loop:
//! take a sample each second, draw, wait for a key. Nothing on the system
//! changes until a question is answered with `y`.

mod act;
mod block;
mod ports;
mod sample;

use std::io;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};

use act::Target;
use block::Entry;
use ports::Port;
use sample::{ProcView, View};

/// Four greys, so the screen stays quiet.
const BG: Color = Color::Rgb(0x1c, 0x1c, 0x1c);
const FG: Color = Color::Rgb(0xf4, 0xf4, 0xf4);
const DIM: Color = Color::Rgb(0x9a, 0x9a, 0x9a);
const RULE: Color = Color::Rgb(0x33, 0x33, 0x33);

/// Key hints for each screen. All fit in 80 columns.
const KEYS: &str =
    "tab ports  c sort  b block  K term  X kill  n nice  p pin  g gov  s swap  q quit";
const PORT_KEYS: &str = "tab blocked  j/k move  b block port  K term owner  X kill owner  q quit";
const BLOCKED_KEYS: &str = "tab processes  j/k move  u unblock  q quit";
const CONFIRM_KEYS: &str = "y confirm   n cancel   esc cancel   q quit";
const INPUT_KEYS: &str = "enter continue   esc cancel   backspace   q quit";
const PICK_KEYS: &str = "j/k choose   enter continue   esc cancel   q quit";

/// Which list fills the screen. Tab moves through them in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Procs,
    Ports,
    Blocked,
}

/// Order of the process list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    Cpu,
    Memory,
}

/// Which value is being typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Nice,
    Pin,
    Swappiness,
}

/// An action waiting for `y`. Process actions carry a `Target`, so they can
/// only ever reach the process that was named in the question.
#[derive(Debug)]
enum Pending {
    Kill { target: Target, signal: i32 },
    Nice { target: Target, nice: i32 },
    Pin { target: Target, cpus: Vec<u32> },
    Governor { current: String, name: String },
    Swappiness { from: Option<u32>, value: u8 },
    Block(Entry),
    Unblock(Entry),
}

/// What the keyboard is currently doing. Each mode owns its own data, so half
/// typed input cannot leak from one action into another.
#[derive(Debug)]
enum Mode {
    /// Moving through a list.
    Browse,
    /// Typing a value. `target` is set when the value is for a process.
    Input {
        kind: InputKind,
        buffer: String,
        target: Option<Target>,
    },
    /// Choosing a governor.
    Pick {
        options: Vec<String>,
        index: usize,
        current: String,
    },
    /// Waiting for yes or no.
    Confirm(Pending),
}

/// Everything the program knows between two keypresses.
struct App {
    view: View,
    baseline: Option<sample::Baseline>,
    screen: Screen,
    /// Selected process. Kept by pid because rows move as the list re-sorts.
    selected: Option<i32>,
    ports: Vec<Port>,
    /// Blocks and whether each one is really in force.
    blocked: Vec<(Entry, &'static str)>,
    /// Selected row on the ports and blocked screens.
    cursor: usize,
    /// First visible row.
    offset: usize,
    sort: Sort,
    mode: Mode,
    status: String,
    sample_error: bool,
    self_pid: u32,
    page_size: u64,
}

impl App {
    fn new() -> Self {
        Self {
            view: View::default(),
            baseline: None,
            screen: Screen::Procs,
            selected: None,
            ports: Vec::new(),
            blocked: Vec::new(),
            cursor: 0,
            offset: 0,
            sort: Sort::Cpu,
            mode: Mode::Browse,
            status: String::new(),
            sample_error: false,
            self_pid: std::process::id(),
            page_size: sample::page_size(),
        }
    }

    /// Take a new sample. On failure the old numbers stay up beside an error.
    fn refresh(&mut self) {
        match sample::read_machine() {
            Ok(machine) => {
                self.view = sample::to_view(&machine, self.baseline.as_ref(), self.page_size);
                self.baseline = Some(sample::baseline(&machine));
                self.sort_procs();
                self.keep_selection();
                // Finding port owners means reading every process's open
                // files, so only do it while the result is on screen.
                if self.screen == Screen::Ports {
                    self.refresh_ports();
                }
                if self.sample_error {
                    self.status.clear();
                    self.sample_error = false;
                }
            }
            Err(err) => {
                self.status = format!("error: {err}");
                self.sample_error = true;
            }
        }
    }

    /// Reload the ports, keeping the same port selected if it is still open.
    fn refresh_ports(&mut self) {
        let keep = self.ports.get(self.cursor).cloned();
        match ports::read_ports(&self.pids()) {
            Ok(ports) => self.ports = ports,
            Err(err) => self.status = act::explain(&err),
        }
        self.cursor = keep
            .and_then(|old| self.ports.iter().position(|port| *port == old))
            .unwrap_or(self.cursor.min(self.ports.len().saturating_sub(1)));
    }

    /// Reload the block list and check each block against the system.
    fn refresh_blocked(&mut self) {
        match block::list() {
            Ok(blocked) => self.blocked = blocked,
            Err(err) => self.status = act::explain(&err),
        }
        self.cursor = self.cursor.min(self.blocked.len().saturating_sub(1));
    }

    /// Every known pid in ascending order.
    fn pids(&self) -> Vec<i32> {
        let mut pids: Vec<i32> = self.view.procs.iter().map(|proc| proc.pid).collect();
        pids.sort_unstable();
        pids
    }

    /// Move to the next screen and load it right away.
    fn next_screen(&mut self) {
        self.cursor = 0;
        self.offset = 0;
        self.status.clear();
        self.screen = match self.screen {
            Screen::Procs => {
                self.refresh_ports();
                Screen::Ports
            }
            Screen::Ports => {
                self.refresh_blocked();
                if self.blocked.is_empty() && self.status.is_empty() {
                    self.status = "nothing is blocked".to_string();
                }
                Screen::Blocked
            }
            Screen::Blocked => Screen::Procs,
        };
    }

    /// Highest first. Ties go by pid so rows do not jump around.
    fn sort_procs(&mut self) {
        match self.sort {
            Sort::Cpu => self.view.procs.sort_by(|a, b| {
                cmp_desc(
                    a.cpu_percent.unwrap_or(f64::NEG_INFINITY),
                    b.cpu_percent.unwrap_or(f64::NEG_INFINITY),
                )
                .then(a.pid.cmp(&b.pid))
            }),
            Sort::Memory => self
                .view
                .procs
                .sort_by(|a, b| cmp_desc(a.mem_percent, b.mem_percent).then(a.pid.cmp(&b.pid))),
        }
    }

    /// Stay on the same process, or go to the top if it has exited.
    fn keep_selection(&mut self) {
        if self.view.procs.is_empty() {
            self.selected = None;
            self.offset = 0;
            return;
        }
        if let Some(pid) = self.selected
            && self.view.procs.iter().any(|proc| proc.pid == pid)
        {
            return;
        }
        self.selected = Some(self.view.procs[0].pid);
        self.offset = 0;
    }

    /// Row number of the highlight on the current screen.
    fn selected_index(&self) -> Option<usize> {
        if self.screen != Screen::Procs {
            return (self.cursor < self.row_count()).then_some(self.cursor);
        }
        let pid = self.selected?;
        self.view.procs.iter().position(|proc| proc.pid == pid)
    }

    fn row_count(&self) -> usize {
        match self.screen {
            Screen::Procs => self.view.procs.len(),
            Screen::Ports => self.ports.len(),
            Screen::Blocked => self.blocked.len(),
        }
    }

    /// Handle one key. Returns true when it is time to quit.
    fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        // A held confirm or action key must not fire twice. Movement and
        // typing are the repeats worth keeping.
        if key.kind == KeyEventKind::Repeat && !key_repeats(key.code) {
            return false;
        }
        if is_quit(&key) {
            return true;
        }
        match &self.mode {
            Mode::Browse => self.on_browse(key),
            Mode::Input { .. } => self.on_input(key),
            Mode::Pick { .. } => self.on_pick(key),
            Mode::Confirm(_) => self.on_confirm(key),
        }
        false
    }

    fn on_browse(&mut self, key: KeyEvent) {
        // These work on every screen.
        match key.code {
            KeyCode::Tab => return self.next_screen(),
            KeyCode::Char('j') | KeyCode::Down => return self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => return self.move_selection(-1),
            _ => {}
        }
        // The rest only work where the key line lists them, so no key can act
        // on a row that is not visible.
        match (self.screen, key.code) {
            (Screen::Procs | Screen::Ports, KeyCode::Char('K')) => self.arm_kill(libc::SIGTERM),
            (Screen::Procs | Screen::Ports, KeyCode::Char('X')) => self.arm_kill(libc::SIGKILL),
            (Screen::Procs | Screen::Ports, KeyCode::Char('b')) => self.arm_block(),
            (Screen::Blocked, KeyCode::Char('u')) => self.arm_unblock(),
            (Screen::Procs, KeyCode::Char('c')) => {
                self.sort = match self.sort {
                    Sort::Cpu => Sort::Memory,
                    Sort::Memory => Sort::Cpu,
                };
                self.sort_procs();
            }
            (Screen::Procs, KeyCode::Char('n')) => self.begin_input(InputKind::Nice),
            (Screen::Procs, KeyCode::Char('p')) => self.begin_input(InputKind::Pin),
            (Screen::Procs, KeyCode::Char('g')) => self.begin_governor(),
            (Screen::Procs, KeyCode::Char('s')) => self.begin_input(InputKind::Swappiness),
            _ => {}
        }
    }

    /// Move the highlight, stopping at both ends of the list.
    fn move_selection(&mut self, delta: isize) {
        let len = self.row_count();
        if len == 0 {
            return;
        }
        let current = self.selected_index().unwrap_or(0);
        let next = current.saturating_add_signed(delta).min(len - 1);
        if self.screen == Screen::Procs {
            self.selected = Some(self.view.procs[next].pid);
        } else {
            self.cursor = next;
        }
    }

    /// Ask before sending a signal to the selected process or port owner.
    fn arm_kill(&mut self, signal: i32) {
        if let Some(target) = self.target(true) {
            self.status.clear();
            self.mode = Mode::Confirm(Pending::Kill { target, signal });
        }
    }

    /// Ask before blocking the selected program or port.
    fn arm_block(&mut self) {
        let entry = if self.screen == Screen::Ports {
            self.ports
                .get(self.cursor)
                .map(|port| Entry::Port {
                    proto: port.proto,
                    port: port.port,
                })
                .ok_or_else(|| "no port selected".to_string())
        } else {
            self.selected
                .ok_or_else(|| "no process selected".to_string())
                .and_then(|pid| block::app_entry(pid, &self.pids()))
        };
        match entry {
            Ok(entry) => {
                self.status.clear();
                self.mode = Mode::Confirm(Pending::Block(entry));
            }
            Err(err) => self.status = format!("error: {err}"),
        }
    }

    /// Ask before lifting the selected block.
    fn arm_unblock(&mut self) {
        if let Some((entry, _)) = self.blocked.get(self.cursor) {
            self.status.clear();
            self.mode = Mode::Confirm(Pending::Unblock(entry.clone()));
        }
    }

    /// Start typing a value. The process is pinned down now, not when typing
    /// ends, so a list that changes underneath cannot redirect the action.
    fn begin_input(&mut self, kind: InputKind) {
        let target = if kind == InputKind::Swappiness {
            None
        } else {
            let Some(target) = self.target(false) else {
                return;
            };
            Some(target)
        };
        self.status.clear();
        self.mode = Mode::Input {
            kind,
            buffer: String::new(),
            target,
        };
    }

    /// Open the governor picker on the current choice.
    fn begin_governor(&mut self) {
        match act::read_governors() {
            Ok(info) => {
                let index = info
                    .available
                    .iter()
                    .position(|name| name == &info.current)
                    .unwrap_or(0);
                self.status.clear();
                self.mode = Mode::Pick {
                    options: info.available,
                    index,
                    current: info.current,
                };
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.status = "error: cpu governor unavailable".to_string();
            }
            Err(err) => self.status = act::explain(&err),
        }
    }

    /// Take hold of the selected process, or explain in the status row why not.
    fn target(&mut self, killing: bool) -> Option<Target> {
        let result = match self.selected_proc() {
            None if self.screen == Screen::Ports => {
                Err("error: owner unknown, run as root to see it".to_string())
            }
            None => Err("error: no process selected".to_string()),
            Some(proc) => act::check_pid(proc.pid, self.self_pid, killing)
                .map_err(|err| format!("error: {err}"))
                .and_then(|()| {
                    Target::open(proc.pid, &proc.comm, proc.start).map_err(|err| act::explain(&err))
                }),
        };
        result.map_err(|text| self.status = text).ok()
    }

    /// The process behind the highlighted row. On the ports screen that is the
    /// owner of the port.
    fn selected_proc(&self) -> Option<&ProcView> {
        let pid = match self.screen {
            Screen::Procs => self.selected?,
            Screen::Ports => self.ports.get(self.cursor)?.pid?,
            Screen::Blocked => return None,
        };
        self.view.procs.iter().find(|proc| proc.pid == pid)
    }

    /// Typing a value. Only characters that can be valid are accepted.
    fn on_input(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.status.clear();
            }
            KeyCode::Backspace => {
                if let Mode::Input { buffer, .. } = &mut self.mode {
                    buffer.pop();
                }
            }
            KeyCode::Char(ch) => {
                if let Mode::Input { kind, buffer, .. } = &mut self.mode
                    && accept_char(*kind, buffer, ch)
                    && buffer.len() < 32
                {
                    buffer.push(ch);
                }
            }
            KeyCode::Enter => {
                // Leave input mode first. Whatever happens next, the typed
                // text and the target are used at most once.
                if let Mode::Input {
                    kind,
                    buffer,
                    target,
                } = std::mem::replace(&mut self.mode, Mode::Browse)
                {
                    match check_input(kind, &buffer, target) {
                        Ok(pending) => self.mode = Mode::Confirm(pending),
                        Err(text) => self.status = text,
                    }
                }
            }
            _ => {}
        }
    }

    /// Choosing a governor.
    fn on_pick(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.status.clear();
            }
            KeyCode::Char('j') | KeyCode::Down => self.shift_pick(1),
            KeyCode::Char('k') | KeyCode::Up => self.shift_pick(-1),
            KeyCode::Enter => {
                let choice = match &self.mode {
                    Mode::Pick {
                        options,
                        index,
                        current,
                    } => options
                        .get(*index)
                        .map(|name| (current.clone(), name.clone())),
                    _ => None,
                };
                if let Some((current, name)) = choice {
                    self.status.clear();
                    self.mode = Mode::Confirm(Pending::Governor { current, name });
                }
            }
            _ => {}
        }
    }

    /// Move the governor choice, stopping at both ends.
    fn shift_pick(&mut self, delta: isize) {
        let Mode::Pick { options, index, .. } = &mut self.mode else {
            return;
        };
        if options.is_empty() {
            return;
        }
        let len = options.len() as isize;
        *index = (*index as isize + delta).clamp(0, len - 1) as usize;
    }

    /// Only `y` acts. Other keys are ignored rather than taken as a yes.
    fn on_confirm(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let pending = match std::mem::replace(&mut self.mode, Mode::Browse) {
                    Mode::Confirm(pending) => pending,
                    other => {
                        self.mode = other;
                        return;
                    }
                };
                self.execute(pending);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.mode = Mode::Browse;
                self.status.clear();
            }
            _ => {}
        }
    }

    /// Carry out a confirmed action and put the outcome in the status row.
    fn execute(&mut self, pending: Pending) {
        self.sample_error = false;
        self.status = match pending {
            Pending::Kill { target, signal } => {
                match act::send_signal(&target, self.self_pid, signal) {
                    Ok(()) => format!("sent {} to {}", act::signal_name(signal), target.pid),
                    Err(err) => act::explain(&err),
                }
            }
            Pending::Block(entry) => match block::block(&entry) {
                Ok(()) => format!("blocked {entry}. what is open now stays open, K closes it"),
                Err(err) => act::explain(&err),
            },
            Pending::Unblock(entry) => match block::unblock(&entry) {
                Ok(()) => format!("unblocked {entry}"),
                Err(err) => act::explain(&err),
            },
            Pending::Nice { target, nice } => match act::renice(&target, nice) {
                Ok(()) => format!("nice of {} set to {nice}", target.pid),
                Err(err) => act::explain(&err),
            },
            Pending::Pin { target, cpus } => match act::online_cpus() {
                Ok(online) => match act::set_affinity(&target, &cpus, &online) {
                    Ok(()) => format!("pinned {} to {}", target.pid, act::format_cpus(&cpus)),
                    Err(err) => act::explain(&err),
                },
                Err(err) => act::explain(&err),
            },
            Pending::Governor { name, .. } => match act::read_governors() {
                Ok(info) => match act::write_governor(&name, &info.online, &info.available) {
                    Ok(count) if count.failed == 0 => {
                        format!("governor set on {} cpus", count.wrote)
                    }
                    Ok(count) => {
                        format!(
                            "governor set on {} cpus, {} failed",
                            count.wrote, count.failed
                        )
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        "error: cpu governor unavailable".to_string()
                    }
                    Err(err) => act::explain(&err),
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    "error: cpu governor unavailable".to_string()
                }
                Err(err) => act::explain(&err),
            },
            Pending::Swappiness { value, .. } => match act::write_swappiness(value) {
                Ok(()) => format!("swappiness set to {value}"),
                Err(err) => act::explain(&err),
            },
        };
        // A block or unblock changes this list, so show the new truth.
        if self.screen == Screen::Blocked {
            self.refresh_blocked();
        }
    }
}

/// Check typed text and build the question to ask, or an error to show.
fn check_input(kind: InputKind, text: &str, target: Option<Target>) -> Result<Pending, String> {
    let bad = |err: act::InputError| format!("error: {err}");
    match (kind, target) {
        (InputKind::Nice, Some(target)) => Ok(Pending::Nice {
            target,
            nice: act::parse_nice(text).map_err(bad)?,
        }),
        (InputKind::Pin, Some(target)) => {
            let cpus = act::parse_cpu_list(text).map_err(bad)?;
            let online = act::online_cpus().map_err(|err| act::explain(&err))?;
            act::require_online(&cpus, &online).map_err(bad)?;
            Ok(Pending::Pin { target, cpus })
        }
        (InputKind::Swappiness, _) => Ok(Pending::Swappiness {
            from: act::read_swappiness().ok(),
            value: act::parse_swappiness(text).map_err(bad)?,
        }),
        (_, None) => Err("error: no process selected".to_string()),
    }
}

/// `q` or Ctrl-C, in every mode.
fn is_quit(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') => !key.modifiers.contains(KeyModifiers::CONTROL),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
        _ => false,
    }
}

/// Could this character be part of a valid value?
fn accept_char(kind: InputKind, buffer: &str, ch: char) -> bool {
    match kind {
        InputKind::Nice => ch.is_ascii_digit() || (ch == '-' && buffer.is_empty()),
        InputKind::Swappiness => ch.is_ascii_digit(),
        InputKind::Pin => ch.is_ascii_digit() || ch == ',' || ch == '-',
    }
}

/// Keys that may repeat while held down.
fn key_repeats(code: KeyCode) -> bool {
    match code {
        KeyCode::Char('j' | 'k') | KeyCode::Up | KeyCode::Down | KeyCode::Backspace => true,
        KeyCode::Char(ch) => ch.is_ascii_digit() || ch == '-' || ch == ',',
        _ => false,
    }
}

/// Scroll just far enough to keep the selected row on screen.
fn visible_offset(selected: usize, offset: usize, rows: usize) -> usize {
    if rows == 0 {
        return 0;
    }
    if selected < offset {
        return selected;
    }
    let last = offset.saturating_add(rows);
    if selected >= last {
        selected + 1 - rows
    } else {
        offset
    }
}

/// Compare for descending order. A NaN counts as equal instead of panicking.
fn cmp_desc(left: f64, right: f64) -> std::cmp::Ordering {
    right
        .partial_cmp(&left)
        .unwrap_or(std::cmp::Ordering::Equal)
}

fn main() -> ExitCode {
    // `--apply` is the only option. It restores saved blocks without opening
    // the screen, for use at boot and after package upgrades.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [arg] if arg == "--apply" => return apply_blocks(),
        _ => {
            eprintln!("usage: monitor [--apply]");
            return ExitCode::from(2);
        }
    }
    // If the program ever panics, hand back a usable terminal first.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), Show);
        previous(info);
    }));
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(err) => {
            eprintln!("error: {err}");
            ratatui::restore();
            return ExitCode::from(1);
        }
    };
    let _ = execute!(io::stdout(), Hide);
    let result = run(&mut terminal);
    let _ = execute!(io::stdout(), Show);
    ratatui::restore();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

/// Put saved blocks back in force and report anything that failed.
fn apply_blocks() -> ExitCode {
    let failed = match block::apply() {
        Ok(failed) => failed,
        Err(err) => vec![act::explain(&err)],
    };
    for text in &failed {
        eprintln!("monitor: {text}");
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// The main loop. It sleeps until a key arrives or the next second begins, so
/// it uses almost no CPU while idle.
fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut app = App::new();
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            app.refresh();
            next = Instant::now() + Duration::from_secs(1);
        }
        terminal.draw(|frame| draw(frame, &mut app))?;
        let wait = next.saturating_duration_since(Instant::now());
        if event::poll(wait)?
            && let Event::Key(key) = event::read()?
            && app.on_key(key)
        {
            break;
        }
    }
    Ok(())
}

/// Lay out the screen: numbers, a rule, the list, status, and key hints.
fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(Block::new().style(Style::new().bg(BG).fg(FG)), area);
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(area);

    frame.render_widget(header(&app.view), chunks[0]);
    let rule = "─".repeat(chunks[1].width as usize);
    frame.render_widget(
        Paragraph::new(rule).style(Style::new().fg(RULE).bg(BG)),
        chunks[1],
    );

    let body = chunks[2];
    let visible = body.height.saturating_sub(1) as usize;
    if let Some(selected) = app.selected_index() {
        app.offset = visible_offset(selected, app.offset, visible);
    }
    let mut state = TableState::default()
        .with_offset(app.offset)
        .with_selected(app.selected_index());
    let table = match app.screen {
        Screen::Procs => process_table(app),
        Screen::Ports => port_table(app),
        Screen::Blocked => blocked_table(app),
    };
    frame.render_stateful_widget(table, body, &mut state);

    frame.render_widget(status_line(app), chunks[3]);
    frame.render_widget(keys_line(app), chunks[4]);
}

/// The top row of whole machine figures.
fn header(view: &View) -> Paragraph<'_> {
    let cpu = match view.cpu_percent {
        Some(value) => format!("{value:.0}%"),
        None => "-".to_string(),
    };
    let swap = match view.swap_percent {
        Some(value) => format!("{value:.0}%"),
        None => "none".to_string(),
    };
    let load = format!(
        "{:.2} {:.2} {:.2}",
        view.load.one, view.load.five, view.load.fifteen
    );
    let mem = format!("{:.0}%", view.mem_percent);
    let line = Line::from(vec![
        Span::styled("load ", dim()),
        Span::styled(load, fg()),
        Span::styled("   cpu ", dim()),
        Span::styled(cpu, fg()),
        Span::styled("   mem ", dim()),
        Span::styled(mem, fg()),
        Span::styled("   swap ", dim()),
        Span::styled(swap, fg()),
    ]);
    Paragraph::new(line).style(Style::new().bg(BG).fg(FG))
}

/// The process list.
fn process_table(app: &App) -> Table<'_> {
    let rows = app.view.procs.iter().map(|proc| {
        Row::new([
            proc.pid.to_string(),
            match proc.cpu_percent {
                Some(value) => format!("{value:.1}"),
                None => String::new(),
            },
            format!("{:.1}", proc.mem_percent),
            proc.nice.to_string(),
            proc.comm.clone(),
        ])
    });
    let widths = [
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Min(4),
    ];
    styled(
        Table::new(rows, widths)
            .header(Row::new(["pid", "cpu", "mem", "nice", "name"]).style(dim())),
    )
}

/// Open ports with the program behind each one. A dash means the owner could
/// not be seen, which root fixes.
fn port_table(app: &App) -> Table<'_> {
    let rows = app.ports.iter().map(|port| {
        let owner = port
            .pid
            .and_then(|pid| app.view.procs.iter().find(|proc| proc.pid == pid));
        Row::new([
            port.proto.to_string(),
            port.port.to_string(),
            port.addr.to_string(),
            port.pid.map_or("-".to_string(), |pid| pid.to_string()),
            owner.map_or("-".to_string(), |proc| proc.comm.clone()),
        ])
    });
    let widths = [
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(26),
        Constraint::Length(7),
        Constraint::Min(4),
    ];
    styled(
        Table::new(rows, widths)
            .header(Row::new(["proto", "port", "address", "pid", "name"]).style(dim())),
    )
}

/// Everything on the block list and whether it is in force.
fn blocked_table(app: &App) -> Table<'_> {
    let rows = app
        .blocked
        .iter()
        .map(|(entry, state)| Row::new([state.to_string(), entry.to_string()]));
    let widths = [Constraint::Length(19), Constraint::Min(4)];
    styled(Table::new(rows, widths).header(Row::new(["state", "blocked"]).style(dim())))
}

/// The look shared by all three tables.
fn styled(table: Table<'_>) -> Table<'_> {
    table
        .column_spacing(2)
        .style(fg())
        .row_highlight_style(Style::new().fg(FG).bg(RULE))
}

/// The row for results, questions, and typing.
fn status_line(app: &App) -> Paragraph<'_> {
    if let Mode::Pick { options, index, .. } = &app.mode {
        return Paragraph::new(pick_line(options, *index)).style(fg());
    }
    let text = match &app.mode {
        Mode::Confirm(pending) => confirm_text(pending),
        Mode::Input { kind, buffer, .. } => input_prompt(*kind, buffer),
        Mode::Browse => app.status.clone(),
        Mode::Pick { .. } => String::new(),
    };
    Paragraph::new(text).style(fg())
}

/// The exact question asked before each action.
fn confirm_text(pending: &Pending) -> String {
    match pending {
        Pending::Kill { target, signal } => format!(
            "kill {} {} with {}? y/n",
            target.pid,
            target.comm,
            act::signal_name(*signal)
        ),
        Pending::Nice { target, nice } => {
            format!("renice {} {} to {nice}? y/n", target.pid, target.comm)
        }
        Pending::Pin { target, cpus } => format!(
            "pin {} {} to {}? y/n",
            target.pid,
            target.comm,
            act::format_cpus(cpus)
        ),
        // These ports carry remote login, name lookup, and address setup.
        Pending::Block(
            entry @ Entry::Port {
                port: 22 | 53 | 68 | 546,
                ..
            },
        ) => {
            format!("block {entry}? this can cut off ssh or your network. y/n")
        }
        Pending::Block(entry) => format!("block {entry} from now on? y/n"),
        Pending::Unblock(entry) => format!("unblock {entry}? y/n"),
        Pending::Governor { current, name } if current.is_empty() || current == name => {
            format!("set governor to {name}? y/n")
        }
        Pending::Governor { current, name } => {
            format!("set governor from {current} to {name}? y/n")
        }
        Pending::Swappiness {
            from: Some(from),
            value,
        } => format!("set swappiness from {from} to {value}? y/n"),
        Pending::Swappiness { from: None, value } => format!("set swappiness to {value}? y/n"),
    }
}

/// Prompt with the allowed range and the text typed so far.
fn input_prompt(kind: InputKind, buffer: &str) -> String {
    match kind {
        InputKind::Nice => format!("nice -20..19: {buffer}_"),
        InputKind::Pin => format!("cpus (0,2 or 0-3): {buffer}_"),
        InputKind::Swappiness => format!("swappiness 0..100: {buffer}_"),
    }
}

/// The governors in a row with the current choice highlighted.
fn pick_line(options: &[String], index: usize) -> Line<'_> {
    let mut spans = vec![Span::styled("governor ", dim())];
    for (i, name) in options.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", dim()));
        }
        let style = if i == index {
            Style::new().fg(FG).bg(RULE)
        } else {
            dim()
        };
        spans.push(Span::styled(name.as_str(), style));
    }
    Line::from(spans)
}

/// Key hints for the current mode and screen.
fn keys_line(app: &App) -> Paragraph<'static> {
    let text = match &app.mode {
        Mode::Confirm(_) => CONFIRM_KEYS,
        Mode::Input { .. } => INPUT_KEYS,
        Mode::Pick { .. } => PICK_KEYS,
        Mode::Browse => match app.screen {
            Screen::Procs => KEYS,
            Screen::Ports => PORT_KEYS,
            Screen::Blocked => BLOCKED_KEYS,
        },
    };
    Paragraph::new(text).style(dim())
}

/// Normal text.
fn fg() -> Style {
    Style::new().fg(FG).bg(BG)
}

/// Labels and hints.
fn dim() -> Style {
    Style::new().fg(DIM).bg(BG)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_stays_on_screen() {
        assert_eq!(visible_offset(0, 0, 5), 0);
        assert_eq!(visible_offset(4, 0, 5), 0);
        assert_eq!(visible_offset(5, 0, 5), 1);
        assert_eq!(visible_offset(2, 4, 5), 2);
        assert_eq!(visible_offset(3, 0, 0), 0);
    }

    #[test]
    fn input_chars_match_the_field() {
        assert!(accept_char(InputKind::Nice, "", '-'));
        assert!(!accept_char(InputKind::Nice, "-", '-'));
        assert!(accept_char(InputKind::Nice, "-", '5'));
        assert!(!accept_char(InputKind::Nice, "", 'a'));
        assert!(accept_char(InputKind::Swappiness, "", '1'));
        assert!(!accept_char(InputKind::Swappiness, "", '-'));
        assert!(accept_char(InputKind::Pin, "", ','));
        assert!(accept_char(InputKind::Pin, "0", '-'));
        assert!(!accept_char(InputKind::Pin, "", ' '));
    }

    #[test]
    fn held_keys_repeat_only_for_movement_and_typing() {
        assert!(key_repeats(KeyCode::Char('j')));
        assert!(key_repeats(KeyCode::Backspace));
        assert!(key_repeats(KeyCode::Char('4')));
        assert!(!key_repeats(KeyCode::Char('y')));
        assert!(!key_repeats(KeyCode::Char('K')));
        assert!(!key_repeats(KeyCode::Char('q')));
    }

    #[test]
    fn key_lines_fit_80_columns() {
        for line in [
            KEYS,
            PORT_KEYS,
            BLOCKED_KEYS,
            CONFIRM_KEYS,
            INPUT_KEYS,
            PICK_KEYS,
        ] {
            assert!(line.len() <= 80, "{line}");
        }
    }

    /// Press every key on every screen, at sizes down to a single cell, using
    /// this machine's real data. `y` and Enter are left out so that nothing on
    /// the machine is changed.
    #[test]
    fn no_key_or_window_size_panics() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new();
        app.refresh();
        for _ in 0..3 {
            for (width, height) in [(1, 1), (5, 3), (80, 24), (300, 90)] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                for ch in "jkcbKXnpgsu019,-z".chars() {
                    app.on_key(KeyEvent::from(KeyCode::Char(ch)));
                    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                    app.on_key(KeyEvent::from(KeyCode::Esc));
                    app.refresh();
                }
            }
            app.on_key(KeyEvent::from(KeyCode::Tab));
        }
        assert_eq!(app.screen, Screen::Procs);
    }
}
