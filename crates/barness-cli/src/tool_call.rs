use std::time::{Duration, SystemTime};

use barness_server::{Ending, ToolOutput};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span, Text};

use crate::page::TAB;
use crate::transcript::{
    Piece, Tone, describe_call, describe_ending, describe_output, finished_lines, last_lines,
    marker, style, without_last_line,
};

const STATUS_GAP: usize = 2;
const MAX_BACKGROUND_LINES: usize = 1;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Running,
    InBackground(u64),
    Finished(Ending),
    EndedInBackground(u64, Ending),
    Stopped,
}

pub struct ToolCall {
    pub id: String,
    description: Vec<Piece>,
    is_read: bool,
    started: Option<SystemTime>,
    state: State,
    output: Option<Piece>,
    last_lines: Vec<String>,
}

impl ToolCall {
    pub fn new(id: &str, name: &str, arguments: &str, started: Option<SystemTime>) -> Self {
        Self {
            id: id.into(),
            description: describe_call(name, arguments),
            is_read: name == "read",
            started,
            state: State::Running,
            output: None,
            last_lines: Vec::new(),
        }
    }

    pub fn finish(&mut self, output: &ToolOutput, background_command: Option<u64>) {
        let Some(number) = background_command else {
            self.state = State::Finished(output.ending);
            let is_shown = !self.is_read || output.ending.is_error();
            self.last_lines = match output.ending {
                Ending::Exited(_) => finished_lines(output),
                Ending::Succeeded | Ending::Failed => Vec::new(),
            };
            self.output = is_shown.then(|| describe_output(output));
            return;
        };
        self.state = State::InBackground(number);
        if self.last_lines.is_empty() {
            self.last_lines = last_lines(without_last_line(&output.content));
        }
    }

    pub fn show_last_lines(&mut self, lines: &[String]) {
        self.last_lines = last_lines(&lines.join("\n"));
    }

    pub fn end_in_background(&mut self, ending: Ending) {
        if let State::InBackground(number) = self.state {
            self.state = State::EndedInBackground(number, ending);
        }
    }

    pub fn stop(&mut self) {
        self.state = State::Stopped;
    }

    pub fn is_running(&self) -> bool {
        self.state == State::Running
    }

    pub fn is_background_command(&self, number: u64) -> bool {
        self.state == State::InBackground(number)
    }

    pub fn can_change(&self) -> bool {
        matches!(self.state, State::Running | State::InBackground(_))
    }

    fn has_failed(&self) -> bool {
        matches!(self.state, State::Finished(ending) | State::EndedInBackground(_, ending)
            if ending.is_error())
    }

    fn shown_lines(&self) -> &[String] {
        let hidden = match self.state {
            State::Running | State::Finished(_) => 0,
            State::InBackground(_) => self.last_lines.len().saturating_sub(MAX_BACKGROUND_LINES),
            State::EndedInBackground(..) | State::Stopped => self.last_lines.len(),
        };
        &self.last_lines[hidden..]
    }

    pub fn text(&self, width: u16, now: SystemTime) -> Text<'static> {
        let last_lines = self.shown_lines();
        let output = self.output.as_ref().filter(|_| last_lines.is_empty());
        let mut lines: Vec<Line> = self
            .description
            .iter()
            .chain(output)
            .flat_map(|Piece { tone, text }| {
                text.lines().enumerate().map(|(index, line)| {
                    let mut line = Line::styled(line.replace('\t', TAB), style(*tone));
                    if index == 0 && *tone == Tone::Call {
                        let Piece { tone, text } = marker(self.has_failed());
                        line.spans.insert(0, Span::styled(text, style(tone)));
                    }
                    line
                })
            })
            .collect();
        lines.extend(last_lines.iter().map(|line| {
            let line = cut(&format!("  {}", line.replace('\t', TAB)), width);
            Line::styled(line, style(Tone::Output))
        }));
        if let Some(first) = lines.first_mut() {
            let status = self.status(now);
            if !status.is_empty() {
                let status = Line::from(status);
                let taken = first.width() + status.width();
                let gap = usize::from(width).saturating_sub(taken).max(STATUS_GAP);
                first.push_span(" ".repeat(gap));
                first.push_span(status.to_string().reset().dim());
            }
        }
        lines.into()
    }

    fn status(&self, now: SystemTime) -> String {
        let elapsed = self
            .started
            .map(|started| now.duration_since(started).unwrap_or_default())
            .filter(|elapsed| elapsed.as_secs() > 0)
            .map(describe_elapsed);
        match (self.state, elapsed) {
            (State::Running, Some(elapsed)) => format!("running {elapsed}"),
            (State::Running, None) => String::new(),
            (State::Finished(ending), _) => describe_ending(ending).unwrap_or_default(),
            (State::InBackground(number), Some(elapsed)) => {
                format!("background {number} · {elapsed}")
            }
            (State::InBackground(number), None) => format!("background {number}"),
            (State::EndedInBackground(number, ending), _) => {
                let ending = describe_ending(ending).unwrap_or_else(|| "ended".into());
                format!("background {number} · {ending}")
            }
            (State::Stopped, _) => "stopped".into(),
        }
    }
}

fn cut(line: &str, width: u16) -> String {
    let mut free = usize::from(width);
    line.chars()
        .take_while(|character| {
            let taken = Span::raw(character.to_string()).width();
            let fits = taken <= free;
            free = free.saturating_sub(taken);
            fits
        })
        .collect()
}

fn describe_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use barness_server::Exit;

    const WIDTH: u16 = 40;

    fn shell(command: &str) -> ToolCall {
        let arguments = format!(r#"{{"command":"{command}"}}"#);
        ToolCall::new("a", "shell", &arguments, Some(SystemTime::UNIX_EPOCH))
    }

    fn output(content: &str, ending: Ending) -> ToolOutput {
        ToolOutput {
            content: content.into(),
            ending,
        }
    }

    fn shown_after(call: &ToolCall, seconds: u64) -> Vec<String> {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let text = call.text(WIDTH, now);
        text.lines.iter().map(Line::to_string).collect()
    }

    #[test]
    fn a_call_shows_how_long_it_runs_and_then_its_output() {
        let mut call = shell("ls");
        assert_eq!(shown_after(&call, 0), ["● $ ls"]);
        let running = shown_after(&call, 65);
        assert!(running[0].starts_with("● $ ls  ") && running[0].ends_with("  running 1m 5s"));
        assert_eq!(Line::from(running[0].as_str()).width(), usize::from(WIDTH));
        call.finish(
            &output("a.txt\n[exit code 0]", Ending::Exited(Exit::Code(0))),
            None,
        );
        assert_eq!(shown_after(&call, 70), ["● $ ls", "  a.txt"]);
        call.finish(
            &output("no\n[exit code 1]", Ending::Exited(Exit::Code(1))),
            None,
        );
        let failed = shown_after(&call, 70);
        assert!(failed[0].starts_with("✗ $ ls  ") && failed[0].ends_with("  exit code 1"));
        assert_eq!(failed[1..], ["  no"]);
        call.finish(&output("error: no sandbox", Ending::Failed), None);
        assert_eq!(shown_after(&call, 70), ["✗ $ ls", "  error: no sandbox"]);
    }

    #[test]
    fn a_background_command_shows_its_number_until_it_ends() {
        let mut call = shell("serve");
        call.finish(
            &output("[running as background command 2]", Ending::Succeeded),
            Some(2),
        );
        let running = shown_after(&call, 5);
        assert!(running.len() == 1 && running[0].ends_with("  background 2 · 5s"));
        assert!(call.is_background_command(2) && call.can_change());
        call.finish(
            &output(
                "ready\n[running as background command 2]",
                Ending::Succeeded,
            ),
            Some(2),
        );
        assert_eq!(shown_after(&call, 5)[1..], ["  ready"]);
        call.end_in_background(Ending::Exited(Exit::Code(3)));
        let ended = &shown_after(&call, 9)[0];
        assert!(ended.starts_with('✗') && ended.ends_with("  background 2 · exit code 3"));
        assert!(!call.can_change());
    }

    #[test]
    fn a_read_shows_its_error_but_not_the_file() {
        let read = || ToolCall::new("a", "read", r#"{"path":"a.rs","start_line":1}"#, None);
        let mut call = read();
        call.finish(&output("fn main() {}", Ending::Succeeded), None);
        assert_eq!(shown_after(&call, 0), ["● read a.rs"]);
        let mut call = read();
        call.finish(&output("error: no such file", Ending::Failed), None);
        assert_eq!(
            shown_after(&call, 0),
            ["✗ read a.rs", "  error: no such file"]
        );
    }

    #[test]
    fn a_finished_command_is_shortened_in_the_middle_and_cut_to_the_width() {
        let mut call = shell("make");
        let long = "x".repeat(100);
        call.show_last_lines(&["5".into()]);
        let content = format!("1\n\n\t2\n3\n4\n5\n{long}\n[exit code 0]");
        call.finish(&output(&content, Ending::Exited(Exit::Code(0))), None);
        let cut = format!("  {}", "x".repeat(38));
        assert_eq!(
            shown_after(&call, 0)[1..],
            ["  1", "      2", "  ... 2 more lines ...", "  5", &cut]
        );
    }

    #[test]
    fn an_interrupted_command_shows_that_instead_of_its_last_lines() {
        let mut call = shell("make");
        call.show_last_lines(&["one".into()]);
        call.finish(&output("interrupted", Ending::Failed), None);
        assert_eq!(shown_after(&call, 0)[1..], ["  interrupted"]);
    }

    #[test]
    fn only_the_marker_of_a_failed_call_is_red() {
        let mut call = shell("ls");
        let failed = output("no\n[exit code 1]", Ending::Exited(Exit::Code(1)));
        call.finish(&failed, None);
        let text = call.text(WIDTH, SystemTime::UNIX_EPOCH);
        let [first, result] = text.lines.as_slice() else {
            panic!("unexpected lines {text:?}");
        };
        assert_eq!(first.spans[0], Span::styled("✗", style(Tone::Error)));
        assert_eq!(first.spans[1], Span::raw(" $ ls"));
        assert_eq!(first.style, style(Tone::Call));
        assert_eq!(result.style, style(Tone::Output));
    }

    #[test]
    fn every_question_is_marked_but_not_every_line_of_a_command() {
        let arguments = r#"{"questions":[{"question":"A?"},{"question":"B?"}]}"#;
        let mut call = ToolCall::new("a", "question", arguments, None);
        assert_eq!(shown_after(&call, 0), ["● asked: A?", "● asked: B?"]);
        call.finish(&output("closed", Ending::Failed), None);
        let failed = ["✗ asked: A?", "✗ asked: B?", "  closed"];
        assert_eq!(shown_after(&call, 0), failed);
        let call = shell(r"cd a\nls");
        assert_eq!(shown_after(&call, 0), ["● $ cd a", "ls"]);
    }

    #[test]
    fn the_last_lines_are_shown_until_the_call_ends() {
        let mut call = shell("make");
        let long = "日".repeat(30);
        let written = ["one", "\x1b[32mtwo\x1b[0m", "\x1b[0m", &long];
        call.show_last_lines(&written.map(String::from));
        let cut = format!("  {}", "日".repeat(19));
        assert_eq!(shown_after(&call, 0)[1..], ["  one", "  two", &cut]);
        call.finish(
            &output("one\n[running as background command 2]", Ending::Succeeded),
            Some(2),
        );
        assert_eq!(shown_after(&call, 0)[1..], [cut]);
        call.end_in_background(Ending::Exited(Exit::Code(0)));
        assert_eq!(shown_after(&call, 0).len(), 1);
    }

    #[test]
    fn a_status_that_does_not_fit_follows_the_call() {
        let mut call = shell(&"x".repeat(60));
        call.stop();
        assert!(shown_after(&call, 1)[0].ends_with("xx  stopped"));
    }
}
