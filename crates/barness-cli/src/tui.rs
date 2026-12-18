use std::io::{self, stdout};
use std::time::{Duration, Instant};
use std::{panic, thread};

use barness_core::agent::Event as AgentEvent;
use barness_core::runner::{Command, Update};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{MoveTo, MoveToColumn, Show};
use ratatui::crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use ratatui::{DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::MissedTickBehavior;

use crate::completion::Completer;
use crate::conversation::{Choice, Conversation, Conversations};
use crate::input::{Action, Input};
use crate::markdown::Markdown;
use crate::transcript::{
    Piece, Tone, Transcript, describe_sessions, describe_usage, printable, replay,
};
use crate::{AGENT_GONE, is_exit_command, problem};

const VIEWPORT_HEIGHT: u16 = 5;
const MAX_INPUT_HEIGHT: u16 = 3;
const TICK: Duration = Duration::from_millis(20);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_STATUS: &str = "enter to send · / for commands · @ for files · ctrl-d to quit";
const TAB: &str = "    ";

pub async fn converse(
    conversations: &Conversations,
    mut conversation: Conversation,
) -> io::Result<()> {
    let prompts = std::mem::take(&mut conversation.prompts);
    leave_raw_mode_before_panic_message();
    let mut screen = Screen::open(Input::new(prompts))?;
    let mut completer = Completer::new(conversations);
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
            let typed = screen.input.typed();
            screen.input.offer(completer.suggest(&typed));
            if is_quitting {
                conversation.agent.send(Command::Cancel);
                break;
            }
        }
        loop {
            match conversation.updates.try_recv() {
                Ok(update) => {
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

fn leave_raw_mode_before_panic_message() {
    let interface = thread::current().id();
    let print_message = panic::take_hook();
    panic::set_hook(Box::new(move |details| {
        if thread::current().id() == interface {
            let _ = disable_raw_mode();
            let _ = execute!(stdout(), MoveToColumn(0), Clear(ClearType::FromCursorDown));
        }
        print_message(details);
    }));
}

struct Screen {
    terminal: DefaultTerminal,
    input: Input,
    unfinished_line: Line<'static>,
    markdown: Markdown,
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
            markdown: Markdown::default(),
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
        let line = match line.spans.as_slice() {
            [] => line,
            [answer] if answer.style == style(Tone::Answer) => self.markdown.style(&answer.content),
            _ => {
                self.markdown.leave_code();
                line
            }
        };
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
        if !thread::panicking() {
            let _ = execute!(stdout(), MoveTo(0, top), Clear(ClearType::FromCursorDown));
        }
        let _ = execute!(stdout(), DisableBracketedPaste, Show);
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
    let [streaming, input_row, status_row] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [marker, text] =
        Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)]).areas(input_row);

    let paragraph = wrapped(unfinished_line.clone());
    let hidden = paragraph
        .line_count(streaming.width)
        .saturating_sub(streaming.height.into());
    let offset = (u16::try_from(hidden).unwrap_or(u16::MAX), 0);
    if input.suggestions.is_empty() {
        frame.render_widget(paragraph.scroll(offset), streaming);
    } else {
        draw_suggestions(frame, input, streaming);
    }
    let [status_area, _, usage_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(Line::from(usage).width() as u16),
    ])
    .areas(status_row);
    frame.render_widget(Line::from(status).dim(), status_area);
    frame.render_widget(Line::from(usage).dim(), usage_area);
    frame.render_widget(Line::from("> ").bold().cyan(), marker);
    frame.render_widget(&input.area, text);
}

fn draw_suggestions(frame: &mut Frame, input: &Input, area: Rect) {
    let rows = usize::from(area.height).min(input.suggestions.len());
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
    frame.render_widget(Paragraph::new(lines), list);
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

pub fn style(tone: Tone) -> Style {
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
        assert!(rows[3].starts_with("> "));
        assert_eq!(rows[4], "working a lo 9k (3%)");
    }

    #[test]
    fn the_highlighted_suggestion_stays_visible() {
        let mut terminal = Terminal::new(TestBackend::new(20, VIEWPORT_HEIGHT)).unwrap();
        let mut input = Input::new(Vec::new());
        input.suggestions = (0..9)
            .map(|number| Suggestion {
                text: format!("file{number}"),
                note: String::new(),
            })
            .collect();
        input.highlighted = 7;
        terminal
            .draw(|frame| draw(frame, &input, &Line::default(), "", ""))
            .unwrap();
        let shown = terminal.backend().to_string();
        assert!(
            shown.contains("file7") && shown.contains("file5"),
            "{shown}"
        );
        assert!(!shown.contains("file4") && !shown.contains("file8"));
    }
}
