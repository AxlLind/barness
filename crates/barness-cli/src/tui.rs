use std::cell::RefCell;
use std::io::{self, stdout};
use std::pin::pin;
use std::time::{Duration, Instant};

use barness_core::agent::{Agent, Event as AgentEvent};
use barness_core::model::Model;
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
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::MissedTickBehavior;

use crate::input::{Action, Input};
use crate::transcript::{Piece, Tone, Transcript, describe_usage, printable};
use crate::{is_exit_command, problem};

const VIEWPORT_HEIGHT: u16 = 5;
const MAX_INPUT_HEIGHT: u16 = 3;
const KEY_INTERVAL: Duration = Duration::from_millis(20);
const TAB: &str = "    ";

pub async fn converse<M: Model>(agent: &mut Agent<M>, history: Vec<String>) -> io::Result<()> {
    let mut screen = Screen::open(Input::new(history))?;
    loop {
        screen.draw("enter to send, alt-enter for a new line, ctrl-d to quit")?;
        match screen.input.handle(event::read()?) {
            Some(Action::Submit(prompt)) if is_exit_command(&prompt) => return Ok(()),
            Some(Action::Submit(prompt)) => {
                if screen.run(agent, &prompt).await? == AfterRun::Quit {
                    return Ok(());
                }
            }
            Some(Action::Interrupt) if !screen.input.is_empty() => screen.input.clear(),
            Some(Action::Interrupt | Action::Quit) => return Ok(()),
            None => {}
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

#[derive(PartialEq)]
enum AfterRun {
    Continue,
    Quit,
}

struct Screen {
    terminal: DefaultTerminal,
    input: Input,
    unfinished_line: Line<'static>,
    usage: String,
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
        };
        execute!(stdout(), EnableBracketedPaste)?;
        Ok(screen)
    }

    async fn run<M: Model>(&mut self, agent: &mut Agent<M>, prompt: &str) -> io::Result<AfterRun> {
        let shown_prompt = format!("\n> {}\n\n", printable(prompt));
        self.print(vec![Piece::new(Tone::Prompt, shown_prompt)])?;

        let started = Instant::now();
        let mut transcript = Transcript::new();
        let mut clock = tokio::time::interval(KEY_INTERVAL);
        clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (sender, mut progress) = unbounded_channel();
        let queued = RefCell::new(Vec::<String>::new());
        let mut after_run = AfterRun::Continue;
        let result = {
            let mut work = pin!(agent.send(
                prompt,
                |event| {
                    let _ = sender.send(event);
                },
                || {
                    let messages = queued.take();
                    (!messages.is_empty()).then(|| messages.join("\n\n"))
                },
            ));
            'working: loop {
                tokio::select! {
                    result = &mut work => break Some(result),
                    _ = clock.tick() => {}
                }
                while let Some(event) = waiting_event()? {
                    match self.input.handle(event) {
                        Some(Action::Submit(message)) if is_exit_command(&message) => {
                            after_run = AfterRun::Quit;
                            break 'working None;
                        }
                        Some(Action::Submit(message)) => queued.borrow_mut().push(message),
                        Some(Action::Interrupt) => break 'working None,
                        Some(Action::Quit) | None => {}
                    }
                }
                while let Ok(event) = progress.try_recv() {
                    self.show(&mut transcript, &event)?;
                }
                let seconds = started.elapsed().as_secs();
                let status = match queued.borrow().last() {
                    Some(message) => format!("working {seconds}s, queued: {}", printable(message)),
                    None => format!("working {seconds}s, enter to steer, ctrl-c to cancel"),
                };
                self.draw(&status.replace('\n', " "))?;
            }
        };
        while let Ok(event) = progress.try_recv() {
            self.show(&mut transcript, &event)?;
        }
        self.print(transcript.finish())?;
        if let Some(problem) = problem(result) {
            self.print(vec![Piece::new(Tone::Error, problem + "\n")])?;
        }
        let unread = queued.take();
        if !unread.is_empty() {
            self.input.put_back(&unread.join("\n"));
        }
        Ok(after_run)
    }

    fn show(&mut self, transcript: &mut Transcript, event: &AgentEvent) -> io::Result<()> {
        if let AgentEvent::ContextUsed(usage) = event {
            self.usage = describe_usage(*usage);
        }
        self.print(transcript.render(event))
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

    fn draw(&mut self, status: &str) -> io::Result<()> {
        let Self {
            terminal,
            input,
            unfinished_line,
            usage,
        } = self;
        terminal.draw(|frame| draw(frame, input, unfinished_line, status, usage))?;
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
