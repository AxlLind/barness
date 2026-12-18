use std::io::{self, stdout};
use std::time::{Duration, Instant};

use barness_core::agent::Event as AgentEvent;
use barness_core::runner::{Command, SessionUpdate, Update};
use crossterm::cursor::{MoveTo, Show};
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use crossterm::execute;
use crossterm::terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use ratatui::{DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::MissedTickBehavior;

use crate::conversation::{Choice, Conversation, Conversations};
use crate::input::{Action, Input};
use crate::transcript::{
    Piece, Tone, Transcript, describe_sessions, describe_usage, printable, replay,
};
use crate::{AGENT_GONE, is_exit_command, problem};

const VIEWPORT_HEIGHT: u16 = 5;
const MAX_INPUT_HEIGHT: u16 = 3;
const TICK: Duration = Duration::from_millis(20);
const IDLE_STATUS: &str =
    "enter to send, alt-enter for a new line, /sessions, /new, ctrl-d to quit";
const TAB: &str = "    ";

pub async fn converse(
    conversations: &Conversations,
    mut conversation: Conversation,
) -> io::Result<()> {
    let prompts = std::mem::take(&mut conversation.prompts);
    let mut screen = Screen::open(Input::new(prompts))?;
    screen.introduce(&conversation)?;
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut is_quitting = false;
    let mut is_changed = true;
    loop {
        if is_changed || screen.run.is_some() {
            screen.draw()?;
        }
        is_changed = false;
        clock.tick().await;

        while let Some(event) = waiting_event()? {
            is_changed = true;
            let is_working = screen.run.is_some();
            match screen.input.handle(event) {
                Some(Action::Submit(text)) if is_exit_command(&text) => is_quitting = true,
                Some(Action::Submit(text)) => match SessionCommand::parse(&text) {
                    None => {
                        if let Some(run) = &mut screen.run {
                            run.queued = Some(text.clone());
                        }
                        conversation.agent.send(Command::Message(text));
                    }
                    Some(_) if is_working => {
                        screen.input.put_back(&text);
                        screen.print_error("press ctrl-c to cancel the run first")?;
                    }
                    Some(command) => {
                        if let Some(opened) =
                            screen.execute(command, conversations, &conversation)?
                        {
                            conversation = opened;
                            screen.introduce(&conversation)?;
                        }
                    }
                },
                Some(Action::Interrupt) if is_working => conversation.agent.send(Command::Cancel),
                Some(Action::Interrupt) if !screen.input.is_empty() => screen.input.clear(),
                Some(Action::Interrupt) => is_quitting = true,
                Some(Action::Quit) => is_quitting |= !is_working,
                None => {}
            }
            if is_quitting {
                conversation.agent.send(Command::Cancel);
                break;
            }
        }
        loop {
            match conversation.updates.try_recv() {
                Ok(SessionUpdate { update, .. }) => {
                    is_changed = true;
                    screen.show(update)?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(io::Error::other(AGENT_GONE)),
            }
        }
        if is_quitting && screen.run.is_none() {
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

#[derive(Debug, PartialEq)]
enum SessionCommand {
    List,
    Open(Choice),
}

impl SessionCommand {
    fn parse(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["/sessions" | "/resume"] => Some(Self::List),
            ["/new"] => Some(Self::Open(Choice::New)),
            ["/resume", number] => Some(Self::Open(Choice::Number(number.parse().ok()?))),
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
        let seconds = self.started.elapsed().as_secs();
        let working = match self.subagents {
            0 => format!("working {seconds}s"),
            1 => format!("working {seconds}s, 1 subagent"),
            count => format!("working {seconds}s, {count} subagents"),
        };
        match &self.queued {
            Some(message) => format!("{working}, queued: {}", printable(message)),
            None => format!("{working}, enter to steer, ctrl-c to cancel"),
        }
        .replace('\n', " ")
    }
}

struct Screen {
    terminal: DefaultTerminal,
    input: Input,
    unfinished_line: Line<'static>,
    usage: String,
    run: Option<Run>,
}

impl Screen {
    fn open(input: Input) -> io::Result<Self> {
        enable_raw_mode()?;
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(VIEWPORT_HEIGHT),
            },
        )
        .inspect_err(|_| {
            let _ = disable_raw_mode();
        })?;
        let screen = Self {
            terminal,
            input,
            unfinished_line: Line::default(),
            usage: String::new(),
            run: None,
        };
        execute!(stdout(), EnableBracketedPaste)?;
        Ok(screen)
    }

    fn introduce(&mut self, conversation: &Conversation) -> io::Result<()> {
        self.usage.clear();
        let title = format!("session {}\n", conversation.agent.session());
        self.print(vec![Piece::new(Tone::Output, title)])?;
        self.print(replay(&conversation.earlier))
    }

    fn execute(
        &mut self,
        command: SessionCommand,
        conversations: &Conversations,
        current: &Conversation,
    ) -> io::Result<Option<Conversation>> {
        let problem = match command {
            SessionCommand::List => match conversations.list() {
                Ok(sessions) => {
                    let list = describe_sessions(&sessions) + "\n/resume <number> opens one\n";
                    self.print(vec![Piece::new(Tone::Output, list)])?;
                    return Ok(None);
                }
                Err(error) => error.to_string(),
            },
            SessionCommand::Open(Choice::Number(id)) if id == current.agent.session() => {
                "you are already in this session".into()
            }
            SessionCommand::Open(choice) => match conversations.open(choice) {
                Ok(opened) => return Ok(Some(opened)),
                Err(error) => error.to_string(),
            },
        };
        self.print_error(&problem)?;
        Ok(None)
    }

    fn print_error(&mut self, problem: &str) -> io::Result<()> {
        self.print(vec![Piece::new(Tone::Error, format!("{problem}\n"))])
    }

    fn show(&mut self, update: Update) -> io::Result<()> {
        match update {
            Update::Started(prompt) => {
                self.run = Some(Run {
                    started: Instant::now(),
                    transcript: Transcript::new(),
                    queued: None,
                    subagents: 0,
                });
                let shown_prompt = format!("\n> {}\n\n", printable(&prompt));
                self.print(vec![Piece::new(Tone::Prompt, shown_prompt)])
            }
            Update::Progress(event) => {
                if let AgentEvent::ContextUsed(usage) = event {
                    self.usage = describe_usage(usage);
                }
                let Some(run) = &mut self.run else {
                    return Ok(());
                };
                if matches!(event, AgentEvent::UserMessage(_)) {
                    run.queued = None;
                }
                if let AgentEvent::SubagentsRunning(count) = event {
                    run.subagents = count;
                }
                let pieces = run.transcript.render(&event);
                self.print(pieces)
            }
            Update::Stopped { outcome, unread } => {
                if let Some(mut run) = self.run.take() {
                    self.print(run.transcript.finish())?;
                }
                if !unread.is_empty() {
                    self.input.put_back(&unread.join("\n"));
                }
                match problem(outcome) {
                    Some(problem) => self.print(vec![Piece::new(Tone::Error, problem + "\n")]),
                    None => Ok(()),
                }
            }
        }
    }

    fn print(&mut self, pieces: Vec<Piece>) -> io::Result<()> {
        for Piece { tone, text } in pieces {
            for (index, part) in text.replace('\t', TAB).split('\n').enumerate() {
                if index > 0 {
                    let line = std::mem::take(&mut self.unfinished_line);
                    self.print_line(line)?;
                }
                append(&mut self.unfinished_line, part, style(tone));
            }
        }
        Ok(())
    }

    fn print_line(&mut self, line: Line<'static>) -> io::Result<()> {
        let paragraph = wrapped(line);
        let height = paragraph.line_count(self.terminal.size()?.width).max(1);
        self.terminal
            .insert_before(u16::try_from(height).unwrap_or(u16::MAX), |buffer| {
                paragraph.render(buffer.area, buffer);
            })
    }

    fn draw(&mut self) -> io::Result<()> {
        let status = self.run.as_ref().map_or(IDLE_STATUS.into(), Run::status);
        let Self {
            terminal,
            input,
            unfinished_line,
            usage,
            ..
        } = self;
        terminal.draw(|frame| draw(frame, input, unfinished_line, &status, usage))?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let top = self.terminal.get_frame().area().y;
        let _ = execute!(
            stdout(),
            MoveTo(0, top),
            Clear(ClearType::FromCursorDown),
            DisableBracketedPaste,
            Show
        );
        let _ = disable_raw_mode();
    }
}

fn draw(
    frame: &mut Frame,
    input: &Input,
    unfinished_line: &Line<'static>,
    status: &str,
    usage: &str,
) {
    let input_height = (input.area.lines().len() as u16).clamp(1, MAX_INPUT_HEIGHT);
    let [streaming, status_row, input_row] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(input_height),
    ])
    .areas(frame.area());
    let [marker, text] =
        Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(input_row);

    let paragraph = wrapped(unfinished_line.clone());
    let hidden = paragraph
        .line_count(streaming.width)
        .saturating_sub(streaming.height.into());
    let offset = (u16::try_from(hidden).unwrap_or(u16::MAX), 0);
    frame.render_widget(paragraph.scroll(offset), streaming);
    let [status_area, _, usage_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(Line::from(usage).width() as u16),
    ])
    .areas(status_row);
    frame.render_widget(Line::from(status).dim(), status_area);
    frame.render_widget(Line::from(usage).dim(), usage_area);
    frame.render_widget(Line::from("> ").bold(), marker);
    frame.render_widget(&input.area, text);
}

fn wrapped(line: Line<'static>) -> Paragraph<'static> {
    Paragraph::new(line).wrap(Wrap { trim: false })
}

fn append(line: &mut Line<'static>, text: &str, style: Style) {
    match line.spans.last_mut() {
        _ if text.is_empty() => {}
        Some(last) if last.style == style => last.content.to_mut().push_str(text),
        _ => line.spans.push(Span::styled(text.to_owned(), style)),
    }
}

fn style(tone: Tone) -> Style {
    let plain = Style::default();
    match tone {
        Tone::Prompt => plain.bold(),
        Tone::Answer => plain,
        Tone::Thinking | Tone::Output => plain.dim(),
        Tone::Call => plain.fg(Color::Cyan),
        Tone::Error | Tone::Removed => plain.fg(Color::Red),
        Tone::Added => plain.fg(Color::Green),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn only_exact_commands_are_not_sent_to_the_model() {
        assert_eq!(
            SessionCommand::parse(" /sessions "),
            Some(SessionCommand::List)
        );
        assert_eq!(
            SessionCommand::parse("/resume 12"),
            Some(SessionCommand::Open(Choice::Number(12)))
        );
        for prompt in ["/etc/passwd", "/new idea: use threads", "/resume it", "new"] {
            assert_eq!(SessionCommand::parse(prompt), None);
        }
    }

    #[test]
    fn the_end_of_a_long_streaming_line_stays_visible_above_the_input() {
        let mut terminal = Terminal::new(TestBackend::new(20, VIEWPORT_HEIGHT)).unwrap();
        let mut line = Line::default();
        for word in 1..=60 {
            append(&mut line, &format!("w{word} "), style(Tone::Answer));
        }
        assert_eq!(line.spans.len(), 1);
        let input = Input::new(Vec::new());
        terminal
            .draw(|frame| draw(frame, &input, &line, "working a long time", "9k (3%)"))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..VIEWPORT_HEIGHT)
            .map(|y| (0..20).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        assert!(rows[..3].concat().contains("w60"), "{rows:?}");
        assert_eq!(rows[3], "working a lo 9k (3%)");
        assert!(rows[4].starts_with("> "));
    }
}
