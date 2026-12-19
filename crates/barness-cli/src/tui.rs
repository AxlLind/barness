use std::error::Error;
use std::io::{self, stdout};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{panic, thread};

use barness_core::{Conversation, Delta, Event as AgentEvent, Harness, Update};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame, Terminal};
use tokio::time::MissedTickBehavior;

use crate::completion::Completer;
use crate::input::{Action, Input};
use crate::page::Page;
use crate::transcript::{
    Piece, Tone, Transcript, describe_sessions, describe_usage, printable, replay,
};
use crate::{AGENT_GONE, is_exit_command, problem};

const MAX_INPUT_HEIGHT: u16 = 10;
const MAX_SHOWN_SUGGESTIONS: usize = 10;
const WHEEL_ROWS: isize = 3;
const NOTICE_TIME: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(20);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_STATUS: &str = "enter to send · / for commands · @ for files · ctrl-d to quit";

pub async fn converse(
    harness: &Harness,
    mut conversation: Conversation,
) -> Result<(), Box<dyn Error>> {
    let prompts = harness.recent_prompts()?;
    let mut screen = Screen::open(Input::new(prompts))?;
    let mut completer = Completer::new(harness);
    screen.introduce(&conversation);
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut is_quitting = false;
    let mut is_changed = true;
    loop {
        if is_changed || screen.run.is_some() {
            screen.draw()?;
        }
        is_changed = false;
        loop {
            tokio::select! {
                _ = clock.tick() => break,
                update = conversation.next() => {
                    is_changed = true;
                    screen.show(update.ok_or(AGENT_GONE)?);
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
            screen.notice = None;
            let is_working = screen.run.is_some();
            match screen.input.handle(event) {
                Some(Action::Submit(text)) if is_exit_command(&text) => is_quitting = true,
                Some(Action::Submit(text)) => match SessionCommand::parse(&text) {
                    None => {
                        if let Some(run) = &mut screen.run {
                            run.queued = Some(text.clone());
                        }
                        screen.page.scroll_to_end();
                        conversation.send(text);
                    }
                    Some(SessionCommand::Copy) => screen.copy_answer()?,
                    Some(_) if is_working => {
                        screen.input.put_back(&text);
                        screen.notify("press ctrl-c to cancel the run first");
                    }
                    Some(command) => {
                        if let Some(opened) = screen.execute(command, harness, &conversation) {
                            conversation = opened;
                            screen.introduce(&conversation);
                        }
                    }
                },
                Some(Action::Interrupt) if is_working => conversation.cancel(),
                Some(Action::Interrupt) if !screen.input.is_empty() => screen.input.clear(),
                Some(Action::Interrupt) => is_quitting = true,
                Some(Action::Quit) => is_quitting |= !is_working,
                None => {}
            }
            let typed = screen.input.typed();
            screen.input.offer(completer.suggest(&typed));
            if is_quitting {
                conversation.cancel();
                break;
            }
        }
        if is_quitting && screen.run.is_none() {
            drop(screen);
            let session = conversation.session();
            println!("to continue this session: barness resume {session}");
            return Ok(());
        }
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
    Resume(i64),
}

impl SessionCommand {
    fn parse(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["/sessions" | "/resume"] => Some(Self::List),
            ["/copy"] => Some(Self::Copy),
            ["/new"] => Some(Self::New),
            ["/resume", number] => Some(Self::Resume(number.parse().ok()?)),
            _ => None,
        }
    }
}

struct Run {
    started: Instant,
    transcript: Transcript,
    queued: Option<String>,
    subagents: usize,
}

impl Run {
    fn status(&self) -> String {
        let elapsed = self.started.elapsed();
        let seconds = elapsed.as_secs();
        let frame = elapsed.as_millis() / SPINNER_INTERVAL.as_millis();
        let spinner = SPINNER[frame as usize % SPINNER.len()];
        let working = match self.subagents {
            0 => format!("{spinner} working {seconds}s"),
            1 => format!("{spinner} working {seconds}s · 1 subagent"),
            count => format!("{spinner} working {seconds}s · {count} subagents"),
        };
        match &self.queued {
            Some(message) => format!("{working} · queued: {}", printable(message)),
            None => format!("{working} · enter to steer · ctrl-c to cancel"),
        }
        .replace('\n', " ")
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
            | AgentEvent::SubagentsRunning(_) => {}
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
        })
    }

    fn introduce(&mut self, conversation: &Conversation) {
        self.usage.clear();
        self.page = Page::default();
        self.last_answer = LastAnswer::default();
        for event in conversation.history() {
            self.last_answer.follow(event);
        }
        let title = format!("session {}\n", conversation.session());
        self.page.print(vec![Piece::new(Tone::Output, title)]);
        self.page.print(replay(conversation.history()));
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
        self.page.scroll(rows);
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

    fn execute(
        &mut self,
        command: SessionCommand,
        harness: &Harness,
        current: &Conversation,
    ) -> Option<Conversation> {
        let opened = match command {
            SessionCommand::Copy => return None,
            SessionCommand::List => {
                match harness.sessions() {
                    Ok(sessions) => self.print_note(&format!(
                        "{}\n/resume <number> opens one",
                        describe_sessions(&sessions)
                    )),
                    Err(error) => self.print_error(&error.to_string()),
                }
                return None;
            }
            SessionCommand::Resume(number) if number == current.session() => {
                self.print_error("you are already in this session");
                return None;
            }
            SessionCommand::Resume(number) => harness.resume(number),
            SessionCommand::New => harness.start(),
        };
        opened
            .inspect_err(|error| self.print_error(&error.to_string()))
            .ok()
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
        self.page
            .print(vec![Piece::new(Tone::Output, format!("{note}\n"))]);
        self.page.scroll_to_end();
    }

    fn print_error(&mut self, problem: &str) {
        self.page
            .print(vec![Piece::new(Tone::Error, format!("{problem}\n"))]);
        self.page.scroll_to_end();
    }

    fn show(&mut self, update: Update) {
        match update {
            Update::Started(prompt) => {
                self.run = Some(Run {
                    started: Instant::now(),
                    transcript: Transcript::new(),
                    queued: None,
                    subagents: 0,
                });
                let shown_prompt = format!("\n> {}\n\n", printable(&prompt));
                self.last_answer.is_finished = true;
                self.page
                    .print(vec![Piece::new(Tone::Prompt, shown_prompt)]);
            }
            Update::Progress(event) => {
                self.last_answer.follow(&event);
                if let AgentEvent::ContextUsed(usage) = event {
                    self.usage = describe_usage(usage);
                }
                let Some(run) = &mut self.run else {
                    return;
                };
                if matches!(event, AgentEvent::UserMessage(_)) {
                    run.queued = None;
                }
                if let AgentEvent::SubagentsRunning(count) = event {
                    run.subagents = count;
                }
                let pieces = run.transcript.render(&event);
                self.page.print(pieces);
            }
            Update::Stopped { outcome, unread } => {
                if let Some(mut run) = self.run.take() {
                    self.page.print(run.transcript.finish());
                }
                if !unread.is_empty() {
                    self.input.put_back(&unread.join("\n"));
                }
                if let Some(problem) = problem(outcome) {
                    let problem = Piece::new(Tone::Error, problem + "\n");
                    self.page.print(vec![problem]);
                }
            }
        }
    }

    fn draw(&mut self) -> io::Result<()> {
        let status = match (self.notice, &self.run) {
            (Some((_, notice)), _) => notice.into(),
            (None, Some(run)) => run.status(),
            (None, None) => IDLE_STATUS.into(),
        };
        let Self {
            terminal,
            input,
            page,
            usage,
            ..
        } = self;
        terminal.draw(|frame| draw(frame, page, input, &status, usage))?;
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

fn draw(frame: &mut Frame, page: &mut Page, input: &Input, status: &str, usage: &str) {
    let input_height = (input.area.lines().len() as u16).clamp(1, MAX_INPUT_HEIGHT);
    let [page_area, input_row, status_row] = Layout::vertical([
        Constraint::Fill(1),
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
    frame.render_widget(Line::from("> ").bold().cyan(), marker);
    frame.render_widget(&input.area, text);
    frame.render_widget(Line::from(status).dim(), status_area);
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
        for prompt in ["/etc/passwd", "/new idea: use threads", "/resume it", "new"] {
            assert_eq!(SessionCommand::parse(prompt), None);
        }
    }

    fn screen(page: &mut Page, input: &Input) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(20, 5)).unwrap();
        terminal
            .draw(|frame| draw(frame, page, input, "working a long time", "9k (3%)"))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..5)
            .map(|y| (0..20).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn the_end_of_a_long_streaming_line_stays_visible_above_the_input() {
        let mut page = Page::default();
        for word in 1..=60 {
            page.print(vec![Piece::new(Tone::Answer, format!("w{word} "))]);
        }
        let rows = screen(&mut page, &Input::new(Vec::new()));
        assert!(rows[..3].concat().contains("w60"), "{rows:?}");
        assert!(rows[3].starts_with("> "));
        assert_eq!(rows[4], "working a lo 9k (3%)");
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
        let shown = screen(&mut Page::default(), &input).concat();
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
