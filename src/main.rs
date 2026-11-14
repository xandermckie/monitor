mod act;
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

use sample::{ProcView, View};

const BG: Color = Color::Rgb(0x1c, 0x1c, 0x1c);
const FG: Color = Color::Rgb(0xf4, 0xf4, 0xf4);
const DIM: Color = Color::Rgb(0x9a, 0x9a, 0x9a);
const RULE: Color = Color::Rgb(0x33, 0x33, 0x33);

const KEYS: &str = "j/k move   c sort   K term   X kill   n nice   p pin   g gov   s swap   q quit";
const CONFIRM_KEYS: &str = "y confirm   n cancel   esc cancel   q quit";
const INPUT_KEYS: &str = "enter continue   esc cancel   backspace   q quit";
const PICK_KEYS: &str = "j/k choose   enter continue   esc cancel   q quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    Cpu,
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Nice,
    Pin,
    Swappiness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Kill {
        pid: i32,
        comm: String,
        signal: i32,
    },
    Nice {
        pid: i32,
        comm: String,
        nice: i32,
    },
    Pin {
        pid: i32,
        comm: String,
        cpus: Vec<u32>,
    },
    Governor {
        current: String,
        name: String,
    },
    Swappiness {
        from: Option<u32>,
        value: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Browse,
    Input {
        kind: InputKind,
        buffer: String,
    },
    Pick {
        options: Vec<String>,
        index: usize,
        current: String,
    },
    Confirm(Pending),
}

struct App {
    view: View,
    baseline: Option<sample::Baseline>,
    selected: Option<i32>,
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
            selected: None,
            offset: 0,
            sort: Sort::Cpu,
            mode: Mode::Browse,
            status: String::new(),
            sample_error: false,
            self_pid: std::process::id(),
            page_size: sample::page_size(),
        }
    }

    fn refresh(&mut self) {
        match sample::read_machine() {
            Ok(machine) => {
                self.view = sample::to_view(&machine, self.baseline.as_ref(), self.page_size);
                self.baseline = Some(sample::baseline(&machine));
                self.sort_procs();
                self.keep_selection();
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

    fn selected_index(&self) -> Option<usize> {
        let pid = self.selected?;
        self.view.procs.iter().position(|proc| proc.pid == pid)
    }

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
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('c') => {
                self.sort = match self.sort {
                    Sort::Cpu => Sort::Memory,
                    Sort::Memory => Sort::Cpu,
                };
                self.sort_procs();
            }
            KeyCode::Char('K') => self.arm_kill(libc::SIGTERM),
            KeyCode::Char('X') => self.arm_kill(libc::SIGKILL),
            KeyCode::Char('n') => self.begin_input(InputKind::Nice),
            KeyCode::Char('p') => self.begin_input(InputKind::Pin),
            KeyCode::Char('g') => self.begin_governor(),
            KeyCode::Char('s') => self.begin_input(InputKind::Swappiness),
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.view.procs.len();
        if len == 0 {
            return;
        }
        let current = self.selected_index().unwrap_or(0);
        let next = (current as isize + delta).clamp(0, len as isize - 1) as usize;
        self.selected = Some(self.view.procs[next].pid);
    }

    fn arm_kill(&mut self, signal: i32) {
        let Ok((pid, comm)) = self.guard_selected(true) else {
            return;
        };
        self.status.clear();
        self.mode = Mode::Confirm(Pending::Kill { pid, comm, signal });
    }

    fn begin_input(&mut self, kind: InputKind) {
        if matches!(kind, InputKind::Nice | InputKind::Pin) && self.guard_selected(false).is_err() {
            return;
        }
        self.status.clear();
        self.mode = Mode::Input {
            kind,
            buffer: String::new(),
        };
    }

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

    fn guard_selected(&mut self, killing: bool) -> Result<(i32, String), ()> {
        let Some(proc) = self.selected_proc() else {
            self.status = "error: no process selected".to_string();
            return Err(());
        };
        let pid = proc.pid;
        let comm = proc.comm.clone();
        if let Err(err) = act::check_pid(pid, self.self_pid, killing) {
            self.status = format!("error: {err}");
            return Err(());
        }
        Ok((pid, comm))
    }

    fn selected_proc(&self) -> Option<&ProcView> {
        let pid = self.selected?;
        self.view.procs.iter().find(|proc| proc.pid == pid)
    }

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
                if let Mode::Input { kind, buffer } = &mut self.mode
                    && accept_char(*kind, buffer, ch)
                    && buffer.len() < 32
                {
                    buffer.push(ch);
                }
            }
            KeyCode::Enter => {
                let (kind, text) = match &self.mode {
                    Mode::Input { kind, buffer } => (*kind, buffer.clone()),
                    _ => return,
                };
                self.submit_input(kind, &text);
            }
            _ => {}
        }
    }

    fn submit_input(&mut self, kind: InputKind, text: &str) {
        match kind {
            InputKind::Nice => match act::parse_nice(text) {
                Ok(nice) => match self.guard_selected(false) {
                    Ok((pid, comm)) => {
                        self.status.clear();
                        self.mode = Mode::Confirm(Pending::Nice { pid, comm, nice });
                    }
                    Err(()) => self.mode = Mode::Browse,
                },
                Err(err) => {
                    self.mode = Mode::Browse;
                    self.status = format!("error: {err}");
                }
            },
            InputKind::Pin => match act::parse_cpu_list(text) {
                Ok(cpus) => match act::online_cpus() {
                    Ok(online) => match act::require_online(&cpus, &online) {
                        Ok(()) => match self.guard_selected(false) {
                            Ok((pid, comm)) => {
                                self.status.clear();
                                self.mode = Mode::Confirm(Pending::Pin { pid, comm, cpus });
                            }
                            Err(()) => self.mode = Mode::Browse,
                        },
                        Err(err) => {
                            self.mode = Mode::Browse;
                            self.status = format!("error: {err}");
                        }
                    },
                    Err(err) => {
                        self.mode = Mode::Browse;
                        self.status = act::explain(&err);
                    }
                },
                Err(err) => {
                    self.mode = Mode::Browse;
                    self.status = format!("error: {err}");
                }
            },
            InputKind::Swappiness => match act::parse_swappiness(text) {
                Ok(value) => {
                    let from = act::read_swappiness().ok();
                    self.status.clear();
                    self.mode = Mode::Confirm(Pending::Swappiness { from, value });
                }
                Err(err) => {
                    self.mode = Mode::Browse;
                    self.status = format!("error: {err}");
                }
            },
        }
    }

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

    fn execute(&mut self, pending: Pending) {
        self.sample_error = false;
        self.status = match pending {
            Pending::Kill { pid, signal, .. } => match act::send_signal(pid, self.self_pid, signal)
            {
                Ok(()) => format!("sent {} to {pid}", act::signal_name(signal)),
                Err(err) => act::explain(&err),
            },
            Pending::Nice { pid, nice, .. } => match act::renice(pid, nice) {
                Ok(()) => format!("nice of {pid} set to {nice}"),
                Err(err) => act::explain(&err),
            },
            Pending::Pin { pid, cpus, .. } => match act::online_cpus() {
                Ok(online) => match act::set_affinity(pid, &cpus, &online) {
                    Ok(()) => format!("pinned {pid} to {}", act::format_cpus(&cpus)),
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
    }
}

fn is_quit(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') => !key.modifiers.contains(KeyModifiers::CONTROL),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
        _ => false,
    }
}

fn accept_char(kind: InputKind, buffer: &str, ch: char) -> bool {
    match kind {
        InputKind::Nice => ch.is_ascii_digit() || (ch == '-' && buffer.is_empty()),
        InputKind::Swappiness => ch.is_ascii_digit(),
        InputKind::Pin => ch.is_ascii_digit() || ch == ',' || ch == '-',
    }
}

fn key_repeats(code: KeyCode) -> bool {
    match code {
        KeyCode::Char('j' | 'k') | KeyCode::Up | KeyCode::Down | KeyCode::Backspace => true,
        KeyCode::Char(ch) => ch.is_ascii_digit() || ch == '-' || ch == ',',
        _ => false,
    }
}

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

fn cmp_desc(left: f64, right: f64) -> std::cmp::Ordering {
    right
        .partial_cmp(&left)
        .unwrap_or(std::cmp::Ordering::Equal)
}

fn main() -> ExitCode {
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
    frame.render_stateful_widget(process_table(app), body, &mut state);

    frame.render_widget(status_line(app), chunks[3]);
    frame.render_widget(keys_line(&app.mode), chunks[4]);
}

fn header(view: &View) -> Paragraph<'_> {
    let cpu = match view.cpu_percent {
        Some(value) => format!("{value:.0}%"),
        None => "—".to_string(),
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
    let header = Row::new(["pid", "cpu", "mem", "nice", "name"]).style(dim());
    Table::new(
        rows,
        [
            Constraint::Length(7),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Min(4),
        ],
    )
    .header(header)
    .column_spacing(2)
    .style(fg())
    .row_highlight_style(Style::new().fg(FG).bg(RULE))
}

fn status_line(app: &App) -> Paragraph<'_> {
    if let Mode::Pick { options, index, .. } = &app.mode {
        return Paragraph::new(pick_line(options, *index)).style(fg());
    }
    let text = match &app.mode {
        Mode::Confirm(pending) => confirm_text(pending),
        Mode::Input { kind, buffer } => input_prompt(*kind, buffer),
        Mode::Browse => app.status.clone(),
        Mode::Pick { .. } => String::new(),
    };
    Paragraph::new(text).style(fg())
}

fn confirm_text(pending: &Pending) -> String {
    match pending {
        Pending::Kill { pid, comm, signal } => {
            format!("kill {pid} {comm} with {}? y/n", act::signal_name(*signal))
        }
        Pending::Nice { pid, comm, nice } => format!("renice {pid} {comm} to {nice}? y/n"),
        Pending::Pin { pid, comm, cpus } => {
            format!("pin {pid} {comm} to {}? y/n", act::format_cpus(cpus))
        }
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

fn input_prompt(kind: InputKind, buffer: &str) -> String {
    match kind {
        InputKind::Nice => format!("nice -20..19: {buffer}_"),
        InputKind::Pin => format!("cpus (0,2 or 0-3): {buffer}_"),
        InputKind::Swappiness => format!("swappiness 0..100: {buffer}_"),
    }
}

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

fn keys_line(mode: &Mode) -> Paragraph<'static> {
    let text = match mode {
        Mode::Confirm(_) => CONFIRM_KEYS,
        Mode::Input { .. } => INPUT_KEYS,
        Mode::Pick { .. } => PICK_KEYS,
        Mode::Browse => KEYS,
    };
    Paragraph::new(text).style(dim())
}

fn fg() -> Style {
    Style::new().fg(FG).bg(BG)
}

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
}
