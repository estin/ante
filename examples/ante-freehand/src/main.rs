//! Minimal Freehand-style coding agent TUI built on `ante-sdk` and `ratatui`.
//!
//! Features:
//! - Freehand-style minimal system prompt and single `Bash` tool by default
//! - LLM provider and model selection via CLI flags, `Alt+P`, `/provider`, and `/model`
//! - External editor prompt editing via `Ctrl+G`, `Ctrl+X Ctrl+E`, or `/editor`

mod catalog;
mod editor;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ante_sdk::{
    Client, ConnectOptions, Endpoint, connect,
    protocol::{
        ContextWindow, Effort, Evt, Id, ModelSpec, Op, PermissionMode, ReviewDecision,
        SessionRequest, SessionUpdate, ToolDecision, ToolUse, TurnEndStatus, TurnPauseReason,
    },
};
use catalog::ProviderEntry;
use clap::{Parser, ValueEnum};
use crossterm::{
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{Clear as TerminalClear, ClearType},
};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Text},
    widgets::{Block, Clear, Paragraph, Wrap},
};

const FREEHAND_SYSTEM_PROMPT: &str = "\
You are a coding agent working in the user's current directory. \
You have one tool: Bash. Use it to inspect files, search code, edit files, \
run builds and tests, and check git status. Prefer small, focused commands. \
Verify your changes before finishing and keep answers concise.";

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPermissionMode {
    Yolo,
    Auto,
    Strict,
}

impl From<CliPermissionMode> for PermissionMode {
    fn from(value: CliPermissionMode) -> Self {
        match value {
            CliPermissionMode::Yolo => PermissionMode::Yolo,
            CliPermissionMode::Auto => PermissionMode::Auto,
            CliPermissionMode::Strict => PermissionMode::Strict,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "ante-freehand", about = "Minimal Freehand-style coding agent TUI on ante-sdk")]
struct Cli {
    /// Catalog provider id (for example: openai, anthropic, openrouter, gemini)
    #[arg(long)]
    provider: Option<String>,

    /// Model id to use on the selected provider
    #[arg(short, long)]
    model: Option<String>,

    /// Reasoning effort level (min, low, medium, high, xhigh, max)
    #[arg(long)]
    effort: Option<String>,

    /// Permission mode (Freehand defaults to yolo)
    #[arg(long, value_enum, default_value_t = CliPermissionMode::Yolo)]
    permission_mode: CliPermissionMode,

    /// Ante host endpoint (`stdio`, `unix:///path`, or `ws://...`)
    #[arg(long, default_value = "stdio")]
    endpoint: String,

    /// Optional path to the `ante` binary
    #[arg(long)]
    ante_bin: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let effort = match &cli.effort {
        Some(raw) => Some(raw.parse::<Effort>().map_err(|e| format!("invalid --effort: {e}"))?),
        None => None,
    };

    let endpoint: Endpoint = cli.endpoint.parse()?;
    let options = ConnectOptions { executable: cli.ante_bin.clone(), ..Default::default() };
    let providers = catalog::load_providers(cli.ante_bin.as_deref());

    let session_request = SessionRequest {
        provider: cli.provider,
        model: cli.model,
        effort,
        permission_mode: Some(cli.permission_mode.into()),
        system_prompt: Some(FREEHAND_SYSTEM_PROMPT.to_string()),
        tools: Some(vec!["Bash".to_string()]),
        terminal: Some(true),
        ..Default::default()
    };

    let mut client = connect(endpoint, options).await?;
    client.send(Op::StartSession(session_request.clone())).await?;

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut client, session_request, providers).await;
    ratatui::restore();
    client.close().await;
    result
}

enum Action {
    None,
    Send(Box<Op>),
    OpenEditor,
    Quit,
}

impl Action {
    fn send(op: Op) -> Self {
        Self::Send(Box::new(op))
    }
}

/// Reads terminal events on a blocking thread and forwards them over an async
/// channel. Unlike `EventStream`, it can be stopped and drained before the
/// terminal is handed to an external editor, so no background reader races
/// the cursor-position probe that `Terminal::new` and `Terminal::clear` send.
struct KeyReader {
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Event>,
}

impl KeyReader {
    fn spawn() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let thread_stop = Arc::clone(&stop);
        let handle = tokio::task::spawn_blocking(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                // Short poll so the stop flag is noticed promptly.
                match event::poll(std::time::Duration::from_millis(50)) {
                    Ok(true) => {
                        if let Ok(ev) = event::read()
                            && sender.send(ev).is_err()
                        {
                            break;
                        }
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
        Self { stop, handle, receiver }
    }

    /// Stop the thread and drain the events it already queued, waiting until
    /// the poll loop exits so nothing reads the terminal afterwards.
    async fn shutdown(mut self) -> Vec<Event> {
        self.stop.store(true, Ordering::SeqCst);
        // One poll cycle is 50 ms; the thread joins soon after.
        let _ = self.handle.await;
        let mut drained = Vec::new();
        while let Ok(ev) = self.receiver.try_recv() {
            drained.push(ev);
        }
        drained
    }
}

async fn run(
    terminal: &mut DefaultTerminal,
    client: &mut Client,
    base_request: SessionRequest,
    providers: Vec<ProviderEntry>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new(base_request, providers);
    let mut keys = KeyReader::spawn();

    loop {
        terminal.draw(|frame| app.draw(frame))?;

        let action = tokio::select! {
            Some(msg) = client.next_event() => {
                app.on_event(msg.event);
                Action::None
            }
            Some(event) = keys.receiver.recv() => match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                _ => Action::None,
            },
            else => break,
        };

        match action {
            Action::None => {}
            Action::Quit => break,
            Action::Send(op) => {
                if client.send(*op).await.is_err() {
                    app.log.push(Entry::Error("connection to ante host closed".to_string()));
                }
            }
            Action::OpenEditor => {
                // Stop and drain the reader before handing the TTY to the
                // editor, so no background thread races the terminal or
                // swallows the cursor-position probes ratatui sends.
                drop(keys.shutdown().await);
                ratatui::restore();
                let edited = editor::edit_in_external_editor(&app.input);
                *terminal = ratatui::init();
                // `Terminal::clear()` asks the terminal for its cursor position.
                // Some terminals do not answer that query after an editor exits.
                // Clear directly instead, without a cursor-position probe.
                execute!(std::io::stdout(), TerminalClear(ClearType::All), MoveTo(0, 0))?;
                keys = KeyReader::spawn();

                match edited {
                    Ok(text) => app.set_input(text),
                    Err(err) => app.log.push(Entry::Error(err)),
                }
            }
        }
    }

    Ok(())
}

enum Entry {
    User(String),
    Agent(String),
    Tool { summary: String, detail: Option<String>, failed: bool },
    Info(String),
    Error(String),
}

enum Picker {
    Provider { selected: usize },
    Model { provider_idx: usize, selected: usize },
}

struct App {
    base_request: SessionRequest,
    providers: Vec<ProviderEntry>,
    provider_id: String,
    model_id: String,
    context: Option<ContextWindow>,
    log: Vec<Entry>,
    input: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    draft_before_history: String,
    scroll_offset: usize,
    show_tool_output: bool,
    busy: bool,
    streaming: bool,
    pending_approval: Option<(Id, Vec<ToolUse>)>,
    pending_ctrl_x: bool,
    picker: Option<Picker>,
}

impl App {
    fn new(base_request: SessionRequest, providers: Vec<ProviderEntry>) -> Self {
        let mut app = Self {
            base_request,
            providers,
            provider_id: String::new(),
            model_id: String::new(),
            context: None,
            log: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            draft_before_history: String::new(),
            scroll_offset: 0,
            show_tool_output: false,
            busy: false,
            streaming: false,
            pending_approval: None,
            pending_ctrl_x: false,
            picker: None,
        };
        app.log.push(Entry::Info(
            "ante-freehand ready. Enter sends, Ctrl+G or Ctrl+X Ctrl+E opens $EDITOR, Alt+P switches provider/model, /help lists commands."
                .to_string(),
        ));
        app
    }

    fn set_input(&mut self, text: String) {
        self.cursor = text.len();
        self.input = text;
        self.history_idx = None;
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        if self.picker.is_some() {
            return self.on_picker_key(key);
        }

        if self.pending_ctrl_x {
            self.pending_ctrl_x = false;
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('e') {
                return Action::OpenEditor;
            }
        }

        match (key.modifiers, key.code) {
            (KeyModifiers::CONTROL, KeyCode::Char('c')) => {
                if self.busy {
                    return Action::send(Op::Interrupt);
                }
                return Action::Quit;
            }
            (KeyModifiers::CONTROL, KeyCode::Char('d')) if self.input.is_empty() => {
                return Action::Quit;
            }
            (_, KeyCode::Esc) => {
                if self.busy {
                    return Action::send(Op::Interrupt);
                }
                if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.history_idx = None;
                }
                return Action::None;
            }
            (KeyModifiers::CONTROL, KeyCode::Char('g')) => return Action::OpenEditor,
            (KeyModifiers::CONTROL, KeyCode::Char('x')) => {
                self.pending_ctrl_x = true;
                return Action::None;
            }
            (KeyModifiers::CONTROL, KeyCode::Char('o')) => {
                self.show_tool_output = !self.show_tool_output;
                return Action::None;
            }
            (KeyModifiers::ALT, KeyCode::Char('p')) => {
                self.open_provider_picker();
                return Action::None;
            }
            (_, KeyCode::PageUp) => {
                self.scroll_offset = self.scroll_offset.saturating_add(10);
                return Action::None;
            }
            (_, KeyCode::PageDown) => {
                self.scroll_offset = self.scroll_offset.saturating_sub(10);
                return Action::None;
            }
            _ => {}
        }

        if let Some((turn_id, tools)) = &self.pending_approval {
            let decision = match key.code {
                KeyCode::Char('y') => ReviewDecision::Accept,
                KeyCode::Char('n') => ReviewDecision::Deny,
                KeyCode::Char('a') => ReviewDecision::AcceptForSession,
                _ => return Action::None,
            };
            let responses = tools
                .iter()
                .map(|tool| ToolDecision {
                    tool_use_id: tool.id.clone(),
                    decision: decision.clone(),
                    message: None,
                })
                .collect();
            let op = Op::ApprovalResponse { turn_id: *turn_id, responses };
            self.pending_approval = None;
            return Action::send(op);
        }

        match (key.modifiers, key.code) {
            (KeyModifiers::SHIFT | KeyModifiers::ALT, KeyCode::Enter)
            | (KeyModifiers::CONTROL, KeyCode::Char('j')) => {
                self.insert_char('\n');
                Action::None
            }
            (_, KeyCode::Enter) => self.submit_input(),
            (_, KeyCode::Backspace) => {
                self.delete_before_cursor();
                Action::None
            }
            (_, KeyCode::Delete) => {
                self.delete_at_cursor();
                Action::None
            }
            (_, KeyCode::Left) => {
                self.move_cursor_left();
                Action::None
            }
            (_, KeyCode::Right) => {
                self.move_cursor_right();
                Action::None
            }
            (_, KeyCode::Home) | (KeyModifiers::CONTROL, KeyCode::Char('a')) => {
                self.cursor = 0;
                Action::None
            }
            (_, KeyCode::End) | (KeyModifiers::CONTROL, KeyCode::Char('e')) => {
                self.cursor = self.input.len();
                Action::None
            }
            (KeyModifiers::CONTROL, KeyCode::Char('u')) => {
                self.input.drain(..self.cursor);
                self.cursor = 0;
                Action::None
            }
            (_, KeyCode::Up) if !self.input.contains('\n') => {
                self.history_prev();
                Action::None
            }
            (_, KeyCode::Down) if !self.input.contains('\n') => {
                self.history_next();
                Action::None
            }
            (modifiers, KeyCode::Char(c))
                if !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT) =>
            {
                self.insert_char(c);
                Action::None
            }
            _ => Action::None,
        }
    }

    fn open_provider_picker(&mut self) {
        if self.providers.is_empty() {
            self.log.push(Entry::Info(
                "No providers loaded from `ante catalog`. Use `/provider <id>` or `/model <id>`."
                    .to_string(),
            ));
            return;
        }
        let selected = self.providers.iter().position(|p| p.id == self.provider_id).unwrap_or(0);
        self.picker = Some(Picker::Provider { selected });
    }

    fn open_model_picker(&mut self) {
        let Some(provider_idx) = self.providers.iter().position(|p| p.id == self.provider_id)
        else {
            self.open_provider_picker();
            return;
        };
        if self.providers[provider_idx].models.is_empty() {
            self.log.push(Entry::Info(format!(
                "Provider `{}` has no listed models. Use `/model <id>` to set one.",
                self.provider_id
            )));
            return;
        }
        let selected = self.providers[provider_idx]
            .models
            .iter()
            .position(|m| m == &self.model_id)
            .unwrap_or(0);
        self.picker = Some(Picker::Model { provider_idx, selected });
    }

    fn on_picker_key(&mut self, key: KeyEvent) -> Action {
        let Some(picker) = self.picker.take() else {
            return Action::None;
        };
        match picker {
            Picker::Provider { mut selected } => match key.code {
                KeyCode::Esc => Action::None,
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = selected.saturating_sub(1);
                    self.picker = Some(Picker::Provider { selected });
                    Action::None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if selected + 1 < self.providers.len() {
                        selected += 1;
                    }
                    self.picker = Some(Picker::Provider { selected });
                    Action::None
                }
                KeyCode::Enter => {
                    let provider = &self.providers[selected];
                    if provider.models.is_empty() {
                        let id = provider.id.clone();
                        Action::send(Op::UpdateSession(SessionUpdate {
                            provider: Some(id),
                            ..Default::default()
                        }))
                    } else {
                        let model_sel =
                            provider.models.iter().position(|m| m == &self.model_id).unwrap_or(0);
                        self.picker =
                            Some(Picker::Model { provider_idx: selected, selected: model_sel });
                        Action::None
                    }
                }
                _ => {
                    self.picker = Some(Picker::Provider { selected });
                    Action::None
                }
            },
            Picker::Model { provider_idx, mut selected } => {
                let models = &self.providers[provider_idx].models;
                match key.code {
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Left => {
                        self.picker = Some(Picker::Provider { selected: provider_idx });
                        Action::None
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = selected.saturating_sub(1);
                        self.picker = Some(Picker::Model { provider_idx, selected });
                        Action::None
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if selected + 1 < models.len() {
                            selected += 1;
                        }
                        self.picker = Some(Picker::Model { provider_idx, selected });
                        Action::None
                    }
                    KeyCode::Enter => {
                        let provider_id = self.providers[provider_idx].id.clone();
                        let model_id = models[selected].clone();
                        let provider =
                            if provider_id == self.provider_id { None } else { Some(provider_id) };
                        Action::send(Op::UpdateSession(SessionUpdate {
                            provider,
                            model: Some(ModelSpec { id: model_id, ..Default::default() }),
                            ..Default::default()
                        }))
                    }
                    _ => {
                        self.picker = Some(Picker::Model { provider_idx, selected });
                        Action::None
                    }
                }
            }
        }
    }

    fn submit_input(&mut self) -> Action {
        let raw = self.input.trim().to_string();
        if raw.is_empty() {
            return Action::None;
        }
        self.input.clear();
        self.cursor = 0;
        self.history_idx = None;
        self.scroll_offset = 0;

        if self.history.last().map(String::as_str) != Some(raw.as_str()) {
            self.history.push(raw.clone());
        }

        if let Some(cmd) = raw.strip_prefix('!') {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                self.log.push(Entry::User(format!("!{trimmed}")));
                return Action::send(Op::ShellInput(trimmed.to_string()));
            }
        }

        if let Some(slash) = raw.strip_prefix('/') {
            return self.handle_slash_command(slash);
        }

        self.log.push(Entry::User(raw.clone()));
        if self.busy {
            Action::send(Op::Steer(raw))
        } else {
            self.busy = true;
            Action::send(Op::UserInput(raw))
        }
    }

    fn handle_slash_command(&mut self, slash: &str) -> Action {
        let mut parts = slash.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim();
        let arg = parts.next().unwrap_or("").trim();

        match name {
            "quit" | "exit" => Action::Quit,
            "editor" | "edit" => Action::OpenEditor,
            "provider" => {
                if arg.is_empty() {
                    self.open_provider_picker();
                    Action::None
                } else {
                    Action::send(Op::UpdateSession(SessionUpdate {
                        provider: Some(arg.to_string()),
                        ..Default::default()
                    }))
                }
            }
            "model" => {
                if arg.is_empty() {
                    self.open_model_picker();
                    Action::None
                } else {
                    Action::send(Op::UpdateSession(SessionUpdate {
                        model: Some(ModelSpec { id: arg.to_string(), ..Default::default() }),
                        ..Default::default()
                    }))
                }
            }
            "clear" | "new" => {
                self.log.clear();
                self.context = None;
                self.busy = false;
                self.streaming = false;
                self.pending_approval = None;
                let mut req = self.base_request.clone();
                if !self.provider_id.is_empty() {
                    req.provider = Some(self.provider_id.clone());
                }
                if !self.model_id.is_empty() {
                    req.model = Some(self.model_id.clone());
                }
                Action::send(Op::StartSession(req))
            }
            "help" => {
                self.log.push(Entry::Info(
                    "Keys: Enter send, Shift/Alt+Enter or Ctrl+J newline, Ctrl+G or Ctrl+X Ctrl+E external editor, Alt+P provider/model picker, Ctrl+O toggle tool output, PgUp/PgDn scroll, Esc interrupt, Ctrl+C quit.\nCommands: /provider [id], /model [id], /editor, /clear, /quit, !cmd."
                        .to_string(),
                ));
                Action::None
            }
            other => {
                Action::send(Op::SlashCommand { name: other.to_string(), args: arg.to_string() })
            }
        }
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.history_idx = None;
    }

    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor].char_indices().last().map(|(idx, _)| idx).unwrap_or(0);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_idx = None;
    }

    fn delete_at_cursor(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = self.input[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
            .unwrap_or(self.input.len());
        self.input.drain(self.cursor..next);
        self.history_idx = None;
    }

    fn move_cursor_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor =
            self.input[..self.cursor].char_indices().last().map(|(idx, _)| idx).unwrap_or(0);
    }

    fn move_cursor_right(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => {
                self.draft_before_history = self.input.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next_idx);
        self.input = self.history[next_idx].clone();
        self.cursor = self.input.len();
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_idx = Some(next_idx);
            self.input = self.history[next_idx].clone();
        } else {
            self.history_idx = None;
            self.input = std::mem::take(&mut self.draft_before_history);
        }
        self.cursor = self.input.len();
    }

    fn on_event(&mut self, event: Evt) {
        match event {
            Evt::SessionStart(info) | Evt::SessionUpdated(info) => {
                self.provider_id = info.provider.id;
                self.model_id = info.model.id;
                self.log.push(Entry::Info(format!(
                    "session active: {} / {} ({:?})",
                    self.provider_id, self.model_id, info.permission_mode
                )));
            }
            Evt::MessageDelta(delta) => match self.log.last_mut() {
                Some(Entry::Agent(text)) if self.streaming => text.push_str(&delta),
                _ => {
                    self.log.push(Entry::Agent(delta));
                    self.streaming = true;
                }
            },
            Evt::AgentMessage(text) => {
                match self.log.last_mut() {
                    Some(Entry::Agent(last)) if self.streaming => *last = text,
                    _ => self.log.push(Entry::Agent(text)),
                }
                self.streaming = false;
            }
            Evt::ToolStart(tool) => {
                self.log.push(Entry::Tool {
                    summary: describe_tool(&tool),
                    detail: None,
                    failed: false,
                });
            }
            Evt::ToolEnd(end) => {
                let failed = end.status.is_error();
                let summary = format!("{} -> {:?}", end.tool_name, end.status);
                let detail = format_tool_result(&end.result_json);
                self.log.push(Entry::Tool { summary, detail, failed });
            }
            Evt::ShellOutput { command, stdout, stderr, exit_code } => {
                let mut detail = String::new();
                if !stdout.is_empty() {
                    detail.push_str(&stdout);
                }
                if !stderr.is_empty() {
                    if !detail.is_empty() {
                        detail.push('\n');
                    }
                    detail.push_str(&stderr);
                }
                let code = exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".to_string());
                self.log.push(Entry::Tool {
                    summary: format!("!{command} (exit {code})"),
                    detail: if detail.is_empty() { None } else { Some(detail) },
                    failed: exit_code != Some(0),
                });
            }
            Evt::TurnPause { turn_id, reason: TurnPauseReason::Approval { tools, .. } } => {
                self.pending_approval = Some((turn_id, tools));
            }
            Evt::TurnResume { .. } => {
                self.pending_approval = None;
            }
            Evt::TurnEnd { status, .. } => {
                if let TurnEndStatus::Error(notice) = status {
                    self.log.push(Entry::Error(notice.to_string()));
                }
                self.busy = false;
                self.streaming = false;
                self.pending_approval = None;
            }
            Evt::UsageUpdate { context, .. } => {
                if context.is_some() {
                    self.context = context;
                }
            }
            Evt::Info(notice) => self.log.push(Entry::Info(notice.to_string())),
            Evt::Error(notice) => self.log.push(Entry::Error(notice.to_string())),
            _ => {}
        }
    }

    fn draw(&self, frame: &mut Frame) {
        let input_lines = self.input.split('\n').count().clamp(1, 6) as u16;
        let [log_area, status_area, input_area] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(input_lines + 2),
        ])
        .areas(frame.area());

        self.draw_log(frame, log_area);
        self.draw_status(frame, status_area);
        self.draw_input(frame, input_area);

        if let Some(picker) = &self.picker {
            self.draw_picker(frame, picker);
        }
    }

    fn draw_log(&self, frame: &mut Frame, area: Rect) {
        let mut text = Text::default();
        for entry in &self.log {
            match entry {
                Entry::User(body) => push_prefixed(&mut text, "> ", body, Style::new().bold()),
                Entry::Agent(body) => push_prefixed(&mut text, "", body, Style::new()),
                Entry::Info(body) => push_prefixed(&mut text, "* ", body, Style::new().cyan()),
                Entry::Error(body) => push_prefixed(&mut text, "! ", body, Style::new().red()),
                Entry::Tool { summary, detail, failed } => {
                    let style = if *failed { Style::new().red() } else { Style::new().dim() };
                    text.push_line(Line::styled(format!("$ {summary}"), style));
                    if (*failed || self.show_tool_output)
                        && let Some(detail) = detail
                    {
                        for line in detail.lines().take(20) {
                            text.push_line(Line::styled(format!("  {line}"), Style::new().dim()));
                        }
                    }
                }
            }
            text.push_line("");
        }
        let log = Paragraph::new(text).wrap(Wrap { trim: false });
        let max_scroll = log.line_count(area.width).saturating_sub(area.height as usize);
        let scroll = max_scroll.saturating_sub(self.scroll_offset);
        frame.render_widget(log.scroll((scroll as u16, 0)), area);
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let model_tag = if self.provider_id.is_empty() && self.model_id.is_empty() {
            "connecting...".to_string()
        } else {
            format!("{}/{}", self.provider_id, self.model_id)
        };
        let ctx_tag = self
            .context
            .map(|c| format!(" · {}k/{}k", c.used_tokens / 1000, c.limit_tokens / 1000))
            .unwrap_or_default();

        let state = match &self.pending_approval {
            Some((_, tools)) => {
                let calls: Vec<String> = tools.iter().map(describe_tool).collect();
                format!("approve [y/n/a]: {}", calls.join(" · "))
            }
            None if self.pending_ctrl_x => {
                "Ctrl+X ... press Ctrl+E for external editor".to_string()
            }
            None if self.busy => "working... (Esc interrupt · Enter steers)".to_string(),
            None => "Ctrl+G editor · Alt+P provider/model · Ctrl+O tool output · /help".to_string(),
        };

        let line = format!("{model_tag}{ctx_tag} | {state}");
        frame.render_widget(Line::from(line).dim(), area);
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect) {
        let title = if self.pending_ctrl_x { " prompt (Ctrl+X) " } else { " prompt " };
        let paragraph = Paragraph::new(self.input.as_str())
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(title));
        frame.render_widget(paragraph, area);

        if self.picker.is_none() {
            let (row, col) = cursor_row_col(&self.input, self.cursor);
            let inner_h = area.height.saturating_sub(2);
            let inner_w = area.width.saturating_sub(2);
            if inner_h > 0 && inner_w > 0 {
                let y = area.y + 1 + row.min(inner_h - 1);
                let x = area.x + 1 + col.min(inner_w - 1);
                frame.set_cursor_position((x, y));
            }
        }
    }

    fn draw_picker(&self, frame: &mut Frame, picker: &Picker) {
        let area = centered_rect(frame.area(), 64, 16);
        frame.render_widget(Clear, area);

        let (title, items, selected) = match picker {
            Picker::Provider { selected } => (
                " Select Provider (Enter next, Esc cancel) ".to_string(),
                self.providers
                    .iter()
                    .map(|p| format!("{} ({})", p.display_name, p.id))
                    .collect::<Vec<_>>(),
                *selected,
            ),
            Picker::Model { provider_idx, selected } => {
                let provider = &self.providers[*provider_idx];
                (
                    format!(" {} Models (Enter select, Esc back) ", provider.display_name),
                    provider.models.clone(),
                    *selected,
                )
            }
        };

        let visible = area.height.saturating_sub(2) as usize;
        let start = selected.saturating_sub(visible.saturating_sub(1));
        let lines: Vec<Line> = items
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(i, label)| {
                if i == selected {
                    Line::styled(
                        format!("> {label}"),
                        Style::new().fg(Color::Black).bg(Color::Cyan).bold(),
                    )
                } else {
                    Line::from(format!("  {label}"))
                }
            })
            .collect();

        let widget = Paragraph::new(lines).block(Block::bordered().title(title));
        frame.render_widget(widget, area);
    }
}

fn push_prefixed(text: &mut Text<'static>, prefix: &str, body: &str, style: Style) {
    for (i, line) in body.lines().enumerate() {
        let lead = if i == 0 { prefix } else { "" };
        text.push_line(Line::styled(format!("{lead}{line}"), style));
    }
}

fn describe_tool(tool: &ToolUse) -> String {
    if let Some(cmd) = tool.args.get("command").and_then(|v| v.as_str()) {
        let short: String = cmd.chars().take(80).collect();
        return format!("{} {short}", tool.name);
    }
    let args: String = tool.args.to_string().chars().take(80).collect();
    format!("{} {args}", tool.name)
}

fn format_tool_result(val: &serde_json::Value) -> Option<String> {
    if val.is_null() {
        return None;
    }
    if let Some(s) = val.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_string());
    }
    Some(val.to_string())
}

fn cursor_row_col(input: &str, byte_idx: usize) -> (u16, u16) {
    let prefix = &input[..byte_idx.min(input.len())];
    let mut row = 0u16;
    let mut col = 0u16;
    for ch in prefix.chars() {
        if ch == '\n' {
            row = row.saturating_add(1);
            col = 0;
        } else {
            col = col.saturating_add(1);
        }
    }
    (row, col)
}

fn centered_rect(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let width = max_width.min(area.width.saturating_sub(2)).max(20.min(area.width));
    let height = max_height.min(area.height.saturating_sub(2)).max(6.min(area.height));
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_row_col_tracks_multiline_input() {
        assert_eq!(cursor_row_col("hello", 5), (0, 5));
        assert_eq!(cursor_row_col("ab\ncd", 4), (1, 1));
        assert_eq!(cursor_row_col("a\nb\nc", 5), (2, 1));
    }

    #[test]
    fn ctrl_x_then_ctrl_e_opens_external_editor() {
        let mut app = App::new(SessionRequest::default(), Vec::new());
        let first = app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(matches!(first, Action::None));
        assert!(app.pending_ctrl_x);

        let second = app.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(matches!(second, Action::OpenEditor));
        assert!(!app.pending_ctrl_x);
    }

    #[test]
    fn ctrl_g_opens_external_editor() {
        let mut app = App::new(SessionRequest::default(), Vec::new());
        let action = app.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::OpenEditor));
    }

    #[test]
    fn provider_and_model_picker_emits_session_update() {
        let providers = vec![ProviderEntry {
            id: "openai".to_string(),
            display_name: "OpenAI".to_string(),
            models: vec!["gpt-6.3-astra".to_string(), "gpt-6.2-sol".to_string()],
        }];
        let mut app = App::new(SessionRequest::default(), providers);
        app.on_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT));
        assert!(matches!(app.picker, Some(Picker::Provider { selected: 0 })));

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.picker, Some(Picker::Model { provider_idx: 0, selected: 0 })));

        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let action = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match action {
            Action::Send(op) => match *op {
                Op::UpdateSession(update) => {
                    assert_eq!(update.provider.as_deref(), Some("openai"));
                    assert_eq!(update.model.as_ref().map(|m| m.id.as_str()), Some("gpt-6.2-sol"));
                }
                _ => panic!("expected UpdateSession op"),
            },
            _ => panic!("expected Action::Send"),
        }
    }
}
