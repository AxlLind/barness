use std::error::Error;
use std::io::{self, stdout};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{panic, thread};

use barness_server::{
    Client, ClientError, Conversation, Delta, Event as AgentEvent, Mode, Outcome, Prompt, Update,
};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame, Terminal};
use tokio::time::MissedTickBehavior;

use crate::completion::Completer;
use crate::input::{Action, Input};
use crate::is_exit_command;
use crate::page::Page;
use crate::spinner;
use crate::subagents::Subagents;
use crate::transcript::{
    Piece, Tone, Transcript, describe_sessions, describe_skills, describe_usage, printable, replay,
};

const MAX_INPUT_HEIGHT: u16 = 10;
const MAX_SHOWN_SUGGESTIONS: usize = 10;
const WHEEL_ROWS: isize = 3;
const NOTICE_TIME: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(20);
const IDLE_STATUS: &str =
    "enter to send · shift-tab plan/build · / commands · @ files · ctrl-c to leave";
const MODE_HINT: &str = "the new mode applies from your next message";
const STOP_HINT: &str = "press esc again to stop the agent";
const NO_COMMANDS: &str = "no background commands are running";
const OUTDATED_SERVER: &str = "the server is from an older build and will be replaced \
                               once no agent or background command is running";
const INTERRUPTED: &str = "the last run was interrupted; tell the agent to continue";

pub async fn converse(
    client: &Client,
    mut conversation: Option<Conversation>,
) -> Result<(), Box<dyn Error>> {
    let project = client.project().await?;
    let mut completer = Completer::new(client, project.folder);
    let mut screen = Screen::open(Input::new(project.recent_prompts))?;
    screen.introduce(conversation.as_ref());
    for problem in &project.found.problems {
        screen.print_error(&printable(problem));
    }
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut is_changed = true;
    'open: loop {
        if is_changed || screen.run.is_some() {
            screen.draw()?;
        }
        is_changed = false;
        loop {
            tokio::select! {
                _ = clock.tick() => break,
                (current, update) = next_update(&mut conversation) => {
                    is_changed = true;
                    match update {
                        Ok(update) => screen.receive(update),
                        Err(ClientError::Closed | ClientError::Io(_)) => {
                            conversation = Some(client.resume(current).await?);
                            let mode = screen.mode;
                            screen.introduce(conversation.as_ref());
                            screen.mode = mode;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        is_changed |= screen.drop_old_notice();
        while let Some(event) = waiting_event()? {
            if is_unused_mouse_event(&event) {
                continue;
            }
            is_changed = true;
            if screen.scroll(&event) {
                continue;
            }
            let last_notice = screen.notice.take();
            let action = screen.input.handle(event);
            if matches!(action, Some(Action::Submit(_))) {
                screen.subagents.stop_watching();
                screen.page.scroll_to_end();
            }
            match action {
                Some(Action::Submit(text)) if is_exit_command(&text) => {
                    break 'open;
                }
                Some(Action::Leave) => break 'open,
                Some(Action::Submit(text)) => match SessionCommand::parse(&text) {
                    command @ (None | Some(SessionCommand::UseSkill(_))) => {
                        let skill = match command {
                            Some(SessionCommand::UseSkill(name)) => Some(name),
                            _ => None,
                        };
                        if let Some(name) = &skill
                            && !screen.can_use(client, name).await
                        {
                            screen.input.put_back(&text);
                            continue;
                        }
                        if let Some(run) = &mut screen.run {
                            run.queued = Some(text.clone());
                        }
                        if conversation.is_none() {
                            conversation = screen.start(client).await;
                        }
                        let prompt = Prompt {
                            text: text.clone(),
                            mode: screen.mode,
                            skill,
                        };
                        let is_sent = match &mut conversation {
                            Some(conversation) => conversation.send(prompt).await.is_ok(),
                            None => false,
                        };
                        if !is_sent {
                            screen.input.put_back(&text);
                        }
                    }
                    Some(SessionCommand::Copy) => screen.copy_answer()?,
                    Some(SessionCommand::List) => screen.list_sessions(client).await,
                    Some(SessionCommand::ListSkills) => screen.list_skills(client).await,
                    Some(SessionCommand::Stop) => match &mut conversation {
                        Some(conversation) if screen.commands > 0 => {
                            let _ = conversation.stop_commands().await;
                        }
                        _ => screen.notify(NO_COMMANDS),
                    },
                    Some(SessionCommand::New) => {
                        conversation = None;
                        screen.introduce(None);
                    }
                    Some(SessionCommand::Resume(number)) => match client.resume(number).await {
                        Ok(opened) => {
                            conversation = Some(opened);
                            screen.introduce(conversation.as_ref());
                        }
                        Err(error) => screen.print_error(&error.to_string()),
                    },
                },
                Some(Action::SwitchMode) => screen.switch_mode(),
                Some(Action::WatchNext) => screen.subagents.watch_next(),
                Some(Action::Stop) if screen.subagents.stop_watching() => {}
                Some(Action::Stop) if screen.run.is_none() => {}
                Some(Action::Stop) if last_notice.is_some_and(|(_, text)| text == STOP_HINT) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.cancel().await;
                    }
                }
                Some(Action::Stop) => screen.notify(STOP_HINT),
                None => {}
            }
            let typed = screen.input.typed();
            screen.input.offer(completer.suggest(&typed).await);
        }
    }
    let is_working = screen.run.is_some();
    let commands = screen.commands;
    drop(screen);
    if is_working {
        println!("the agent keeps working");
    }
    if commands > 0 {
        println!("{} still running", describe_commands(commands));
    }
    if let Some(conversation) = conversation {
        let session = conversation.joined.session;
        println!("to return to this session: barness resume {session}");
    }
    Ok(())
}

async fn next_update(
    conversation: &mut Option<Conversation>,
) -> (i64, Result<Update, ClientError>) {
    match conversation {
        Some(conversation) => (conversation.joined.session, conversation.next().await),
        None => std::future::pending().await,
    }
}

fn waiting_event() -> io::Result<Option<Event>> {
    if event::poll(Duration::ZERO)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

fn is_unused_mouse_event(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse)
        if !matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown))
}

#[derive(Debug, PartialEq)]
enum SessionCommand {
    Copy,
    List,
    New,
    Stop,
    Resume(i64),
    ListSkills,
    UseSkill(String),
}

impl SessionCommand {
    fn parse(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["/sessions" | "/resume"] => Some(Self::List),
            ["/copy"] => Some(Self::Copy),
            ["/new"] => Some(Self::New),
            ["/skill"] => Some(Self::ListSkills),
            ["/skill", name, ..] => Some(Self::UseSkill((*name).into())),
            ["/stop"] => Some(Self::Stop),
            ["/resume", number] => Some(Self::Resume(number.parse().ok()?)),
            _ => None,
        }
    }
}

struct Run {
    started: SystemTime,
    transcript: Transcript,
    queued: Option<String>,
}

impl Run {
    fn status(&self, subagents: usize, commands: usize) -> Line<'static> {
        let elapsed = self.started.elapsed().unwrap_or_default();
        let mut details = format!(" {}s", elapsed.as_secs());
        match subagents {
            0 => {}
            1 => details.push_str(" · 1 subagent, tab to watch"),
            count => details.push_str(&format!(" · {count} subagents, tab to watch")),
        }
        if commands > 0 {
            details.push_str(&format!(" · {}", describe_commands(commands)));
        }
        match &self.queued {
            Some(message) => details.push_str(&format!(" · queued: {}", printable(message))),
            None => details.push_str(" · enter to steer · esc esc to stop"),
        }
        let mut status = spinner::working(elapsed);
        status.push(details.replace('\n', " ").into());
        status.into()
    }
}

fn describe_commands(count: usize) -> String {
    match count {
        1 => "1 background command".into(),
        _ => format!("{count} background commands"),
    }
}

#[derive(Default)]
struct LastAnswer {
    text: String,
    is_finished: bool,
}

impl LastAnswer {
    fn follow(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Delta(Delta::Text(text)) => {
                if self.is_finished && !text.trim().is_empty() {
                    *self = Self::default();
                }
                if !self.is_finished {
                    self.text.push_str(text);
                }
            }
            AgentEvent::Delta(Delta::Reasoning(_))
            | AgentEvent::ContextUsed(_)
            | AgentEvent::CommandsRunning { .. }
            | AgentEvent::SubagentStarted { .. } => {}
            _ => self.is_finished = true,
        }
    }
}

fn handle_crashes() -> Receiver<String> {
    let interface = thread::current().id();
    let (sender, background_crashes) = mpsc::channel();
    let print_message = panic::take_hook();
    panic::set_hook(Box::new(move |details| {
        if thread::current().id() == interface {
            restore_terminal();
            print_message(details);
        } else {
            let _ = sender.send(details.to_string());
        }
    }));
    background_crashes
}

fn restore_terminal() {
    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
}

struct Screen {
    background_crashes: Receiver<String>,
    terminal: DefaultTerminal,
    input: Input,
    page: Page,
    last_answer: LastAnswer,
    usage: String,
    notice: Option<(Instant, &'static str)>,
    run: Option<Run>,
    subagents: Subagents,
    commands: usize,
    mode: Mode,
}

impl Screen {
    fn open(input: Input) -> io::Result<Self> {
        let background_crashes = handle_crashes();
        enable_raw_mode()?;
        execute!(
            stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        Ok(Self {
            background_crashes,
            terminal: Terminal::new(CrosstermBackend::new(stdout()))?,
            input,
            page: Page::default(),
            last_answer: LastAnswer::default(),
            usage: String::new(),
            notice: None,
            run: None,
            subagents: Subagents::default(),
            commands: 0,
            mode: Mode::default(),
        })
    }

    fn introduce(&mut self, conversation: Option<&Conversation>) {
        self.usage.clear();
        self.page = Page::with_banner();
        self.last_answer = LastAnswer::default();
        self.run = None;
        self.subagents = Subagents::default();
        self.commands = 0;
        self.mode = conversation
            .map(|conversation| conversation.joined.mode())
            .unwrap_or_default();
        let Some(conversation) = conversation else {
            return;
        };
        self.announce(conversation);
        let joined = &conversation.joined;
        for event in &joined.history {
            self.last_answer.follow(event);
        }
        self.page.print(replay(&joined.history));
        match &joined.last_outcome {
            None if joined.history.is_empty() => {}
            None => self.print_error(INTERRUPTED),
            Some(outcome) => self.print_outcome(outcome),
        }
        for update in &joined.updates {
            self.show(update.clone());
        }
    }

    fn announce(&mut self, conversation: &Conversation) {
        if conversation.is_server_outdated() {
            self.print_note(OUTDATED_SERVER);
        }
        self.print_note(&format!("session {}", conversation.joined.session));
    }

    async fn start(&mut self, client: &Client) -> Option<Conversation> {
        match client.start().await {
            Ok(conversation) => {
                self.announce(&conversation);
                Some(conversation)
            }
            Err(error) => {
                self.print_error(&error.to_string());
                None
            }
        }
    }

    fn scroll(&mut self, event: &Event) -> bool {
        let page =
            isize::try_from(self.terminal.get_frame().area().height / 2).unwrap_or(isize::MAX);
        let rows = match event {
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => -WHEEL_ROWS,
                MouseEventKind::ScrollDown => WHEEL_ROWS,
                _ => return false,
            },
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::PageUp => -page,
                    KeyCode::PageDown => page,
                    KeyCode::Home if control => isize::MIN,
                    KeyCode::End if control => isize::MAX,
                    _ => return false,
                }
            }
            _ => return false,
        };
        self.subagents
            .watched_page()
            .unwrap_or(&mut self.page)
            .scroll(rows);
        true
    }

    fn copy_answer(&mut self) -> io::Result<()> {
        let answer = self.last_answer.text.trim();
        if answer.is_empty() {
            self.notify("there is no answer to copy yet");
            return Ok(());
        }
        execute!(stdout(), CopyToClipboard::to_clipboard_from(answer))?;
        self.notify("copied the last answer");
        Ok(())
    }

    async fn list_sessions(&mut self, client: &Client) {
        match client.sessions().await {
            Ok(sessions) => self.print_note(&format!(
                "{}\n/resume <number> opens one",
                describe_sessions(&sessions)
            )),
            Err(error) => self.print_error(&error.to_string()),
        }
    }

    async fn list_skills(&mut self, client: &Client) {
        match client.project().await {
            Ok(project) => {
                self.print_note(&describe_skills(&project.found));
                for problem in &project.found.problems {
                    self.print_error(&printable(problem));
                }
            }
            Err(error) => self.print_error(&error.to_string()),
        }
    }

    async fn can_use(&mut self, client: &Client, name: &str) -> bool {
        match client.project().await {
            Ok(project) if project.found.skills.iter().any(|skill| skill.name == name) => {
                return true;
            }
            Ok(_) => self.print_error(&format!("there is no skill {name}; /skill lists them")),
            Err(error) => self.print_error(&error.to_string()),
        }
        false
    }

    fn switch_mode(&mut self) {
        self.mode = self.mode.other();
        if self.run.is_some() {
            self.notify(MODE_HINT);
        }
    }

    fn notify(&mut self, notice: &'static str) {
        self.notice = Some((Instant::now(), notice));
    }

    fn drop_old_notice(&mut self) -> bool {
        self.notice
            .take_if(|(shown, _)| shown.elapsed() > NOTICE_TIME)
            .is_some()
    }

    fn print_note(&mut self, note: &str) {
        let note = Piece::new(Tone::Output, format!("{note}\n"));
        self.page.print_above_unfinished(note);
    }

    fn print_error(&mut self, problem: &str) {
        let problem = Piece::new(Tone::Error, format!("{problem}\n"));
        self.page.print_above_unfinished(problem);
    }

    fn print_outcome(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Finished => {}
            Outcome::Cancelled => self.print_error("stopped"),
            Outcome::Failed(problem) => self.print_error(&format!("error: {problem}")),
        }
    }

    fn receive(&mut self, mut update: Update) {
        if let Update::Stopped { unread, .. } = &mut update
            && !unread.is_empty()
        {
            self.input.put_back(&std::mem::take(unread).join("\n"));
        }
        self.show(update);
    }

    fn show(&mut self, update: Update) {
        match update {
            Update::Started { prompt, at } => {
                self.run = Some(Run {
                    started: at,
                    transcript: Transcript::new(),
                    queued: None,
                });
                self.subagents = Subagents::default();
                self.last_answer.is_finished = true;
                let opening = match prompt {
                    Some(prompt) => format!("\n> {}\n\n", printable(&prompt)),
                    None => "\n".into(),
                };
                self.page.print(vec![Piece::new(Tone::Prompt, opening)]);
            }
            Update::Progress(event) => {
                self.last_answer.follow(&event);
                if let AgentEvent::ContextUsed(usage) = event {
                    self.usage = describe_usage(usage);
                }
                if let AgentEvent::CommandsRunning { count, .. } = event {
                    self.commands = count;
                }
                let Some(run) = &mut self.run else {
                    self.page.print(replay(&[event]));
                    return;
                };
                if matches!(event, AgentEvent::UserMessage(_)) {
                    run.queued = None;
                }
                match &event {
                    AgentEvent::SubagentStarted {
                        session,
                        description,
                        prompt,
                    } => self.subagents.start(*session, description, prompt),
                    AgentEvent::SubagentFinished {
                        session, problem, ..
                    } => self.subagents.finish(*session, problem.as_deref()),
                    _ => {}
                }
                let pieces = run.transcript.render(&event);
                self.page.print(pieces);
            }
            Update::SubagentProgress { session, event } => self.subagents.show(session, &event),
            Update::Stopped { outcome, unread } => {
                self.subagents.finish_all("stopped");
                if let Some(mut run) = self.run.take() {
                    self.page.print(run.transcript.finish());
                }
                if !unread.is_empty() {
                    self.print_error(&format!(
                        "the agent did not read: {}",
                        printable(&unread.join("\n"))
                    ));
                }
                self.print_outcome(&outcome);
            }
        }
    }

    fn draw(&mut self) -> io::Result<()> {
        let status = match (self.notice, self.subagents.status(), &self.run) {
            (Some((_, notice)), _, _) => notice.into(),
            (None, Some(watching), _) => watching.into(),
            (None, None, Some(run)) => run.status(self.subagents.working(), self.commands),
            (None, None, None) if self.commands > 0 => {
                let commands = describe_commands(self.commands);
                format!("{commands} running, /stop to end · enter to send · ctrl-c to leave").into()
            }
            (None, None, None) => IDLE_STATUS.into(),
        };
        let Self {
            terminal,
            input,
            page,
            usage,
            subagents,
            mode,
            ..
        } = self;
        let page = subagents.watched_page().unwrap_or(page);
        terminal.draw(|frame| draw(frame, page, input, *mode, status, usage))?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if !thread::panicking() {
            restore_terminal();
        }
        for crash in self.background_crashes.try_iter() {
            eprintln!("{crash}");
        }
    }
}

fn draw(frame: &mut Frame, page: &mut Page, input: &Input, mode: Mode, status: Line, usage: &str) {
    let color = match mode {
        Mode::Build => Color::Cyan,
        Mode::Plan => Color::Yellow,
    };
    let input_height = (input.area.lines().len() as u16).clamp(1, MAX_INPUT_HEIGHT);
    let [page_area, line, input_row, status_row] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [marker, text] =
        Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(input_row);
    let [status_area, _, usage_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(Line::from(usage).width() as u16),
    ])
    .areas(status_row);

    page.draw(frame, page_area);
    if !input.suggestions.is_empty() {
        draw_suggestions(frame, input, page_area);
    }
    let border = Block::new()
        .borders(Borders::TOP)
        .border_style(Style::new().dim())
        .title(Line::from(vec![
            "─ ".dim(),
            mode.name().fg(color),
            " ".into(),
        ]));
    frame.render_widget(border, line);
    frame.render_widget(Line::from("> ").bold().fg(color), marker);
    frame.render_widget(&input.area, text);
    frame.render_widget(status.dim(), status_area);
    frame.render_widget(Line::from(usage).dim(), usage_area);
}

fn draw_suggestions(frame: &mut Frame, input: &Input, area: Rect) {
    let rows = input
        .suggestions
        .len()
        .min(MAX_SHOWN_SUGGESTIONS)
        .min(area.height.into());
    let first = (input.highlighted + 1).saturating_sub(rows);
    let lines = input
        .suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(index, suggestion)| {
            let text = format!("  {:<12}", suggestion.text);
            let text = match index == input.highlighted {
                true => text.cyan().bold(),
                false => text.into(),
            };
            Line::from(vec![text, format!("  {}", suggestion.note).dim()])
        })
        .collect::<Vec<_>>();
    let [_, list] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(rows as u16)]).areas(area);
    frame.render_widget(Clear, list);
    frame.render_widget(Paragraph::new(lines), list);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::Suggestion;
    use ratatui::backend::TestBackend;

    #[test]
    fn only_exact_commands_are_not_sent_to_the_model() {
        assert_eq!(
            SessionCommand::parse(" /sessions "),
            Some(SessionCommand::List)
        );
        assert_eq!(
            SessionCommand::parse("/resume 12"),
            Some(SessionCommand::Resume(12))
        );
        assert_eq!(
            SessionCommand::parse("/skill review the parser"),
            Some(SessionCommand::UseSkill("review".into()))
        );
        assert_eq!(
            SessionCommand::parse("/skill"),
            Some(SessionCommand::ListSkills)
        );
        for prompt in ["/etc/passwd", "/new idea: use threads", "/resume it", "new"] {
            assert_eq!(SessionCommand::parse(prompt), None);
        }
    }

    fn screen(page: &mut Page, input: &Input, mode: Mode) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    page,
                    input,
                    mode,
                    "working a long time".into(),
                    "9k (3%)",
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..6)
            .map(|y| (0..20).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn the_end_of_a_long_streaming_line_stays_visible_above_the_input() {
        let mut page = Page::default();
        for word in 1..=60 {
            page.print(vec![Piece::new(Tone::Answer, format!("w{word} "))]);
        }
        let rows = screen(&mut page, &Input::new(Vec::new()), Mode::Plan);
        assert!(rows[..3].concat().contains("w60"), "{rows:?}");
        assert_eq!(rows[3], format!("─ plan {}", "─".repeat(13)));
        assert!(rows[4].starts_with("> "));
        assert_eq!(rows[5], "working a lo 9k (3%)");
    }

    #[test]
    fn the_highlighted_suggestion_stays_visible() {
        let mut input = Input::new(Vec::new());
        input.suggestions = (0..9)
            .map(|number| Suggestion {
                text: format!("file{number}"),
                note: String::new(),
            })
            .collect();
        input.highlighted = 7;
        let shown = screen(&mut Page::default(), &input, Mode::Build).concat();
        assert!(
            shown.contains("file7") && shown.contains("file5"),
            "{shown}"
        );
        assert!(!shown.contains("file4") && !shown.contains("file8"));
    }

    #[test]
    fn the_last_answer_starts_again_after_a_tool_call_retry_or_prompt() {
        let text = |text: &str| AgentEvent::Delta(Delta::Text(text.into()));
        let call = || AgentEvent::ToolStarted {
            name: "shell".into(),
            arguments: "{}".into(),
        };
        let mut answer = LastAnswer::default();
        for event in [
            text("Let me look."),
            call(),
            text("All go"),
            AgentEvent::Retrying {
                problem: "connection lost".into(),
                delay: Duration::ZERO,
            },
            text("\n"),
            text("All "),
            text("good."),
        ] {
            answer.follow(&event);
        }
        assert_eq!(answer.text, "All good.");
        answer.follow(&AgentEvent::UserMessage("more".into()));
        answer.follow(&text("\n"));
        answer.follow(&call());
        assert_eq!(answer.text, "All good.");
    }
}
