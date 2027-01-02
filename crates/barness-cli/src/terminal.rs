use std::io::{self, Write, stdout};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{panic, thread};

use ratatui::DefaultTerminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};

use crate::app::App;
use crate::status::{self, Status};

pub struct Terminal {
    screen: DefaultTerminal,
    background_crashes: Receiver<String>,
    reported: String,
}

impl Terminal {
    pub fn open() -> io::Result<Self> {
        let background_crashes = handle_crashes();
        enable_raw_mode()?;
        execute!(
            stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        Ok(Self {
            screen: ratatui::Terminal::new(CrosstermBackend::new(stdout()))?,
            background_crashes,
            reported: String::new(),
        })
    }

    pub fn show(&mut self, app: &mut App) -> io::Result<()> {
        let report = status::report(app.status());
        if report != self.reported {
            write(&report)?;
            self.reported = report;
        }
        self.screen.draw(|frame| app.draw(frame))?;
        Ok(())
    }

    pub fn copy(&self, text: &str) -> io::Result<()> {
        execute!(stdout(), CopyToClipboard::to_clipboard_from(text))
    }

    pub fn waiting_event(&self) -> io::Result<Option<Event>> {
        while event::poll(Duration::ZERO)? {
            let event = event::read()?;
            if !is_unused(&event) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if !thread::panicking() {
            restore();
        }
        for crash in self.background_crashes.try_iter() {
            eprintln!("{crash}");
        }
    }
}

fn is_unused(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse)
        if !matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown))
}

fn handle_crashes() -> Receiver<String> {
    let interface = thread::current().id();
    let (sender, background_crashes) = mpsc::channel();
    let print_message = panic::take_hook();
    panic::set_hook(Box::new(move |details| {
        if thread::current().id() == interface {
            restore();
            print_message(details);
        } else {
            let _ = sender.send(details.to_string());
        }
    }));
    background_crashes
}

fn write(sequence: &str) -> io::Result<()> {
    let mut out = stdout();
    out.write_all(sequence.as_bytes())?;
    out.flush()
}

fn restore() {
    let _ = write(&status::report(Status::Clear));
    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
}
