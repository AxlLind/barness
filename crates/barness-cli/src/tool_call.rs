use std::time::{Duration, SystemTime};

use barness_server::{Ending, ToolOutput};
use ratatui::style::Stylize;
use ratatui::text::{Line, Text};

use crate::page::TAB;
use crate::transcript::{
    Piece, Tone, describe_call, describe_ending, describe_output, style, without_last_line,
};

const MARKER: &str = "●";
const FAILED_MARKER: &str = "✗";
const STATUS_GAP: usize = 2;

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
    started: Option<SystemTime>,
    state: State,
    output: Option<Piece>,
}

impl ToolCall {
    pub fn new(id: &str, name: &str, arguments: &str, started: Option<SystemTime>) -> Self {
        Self {
            id: id.into(),
            description: describe_call(name, arguments),
            started,
            state: State::Running,
            output: None,
        }
    }

    pub fn finish(&mut self, output: &ToolOutput, background_command: Option<u64>) {
        let Some(number) = background_command else {
            self.state = State::Finished(output.ending);
            self.output = Some(describe_output(output));
            return;
        };
        self.state = State::InBackground(number);
        let so_far = without_last_line(&output.content);
        self.output = (!so_far.is_empty()).then(|| {
            describe_output(&ToolOutput {
                content: so_far.into(),
                ending: output.ending,
            })
        });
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

    pub fn text(&self, width: u16, now: SystemTime) -> Text<'static> {
        let mut lines: Vec<Line> = self
            .description
            .iter()
            .chain(&self.output)
            .flat_map(|Piece { tone, text }| {
                text.lines()
                    .map(|line| Line::styled(line.replace('\t', TAB), style(*tone)))
            })
            .collect();
        if let Some(first) = lines.first_mut() {
            if self.has_failed() {
                let failed = first.to_string().replacen(MARKER, FAILED_MARKER, 1);
                *first = Line::styled(failed, style(Tone::Error));
            }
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
    fn a_status_that_does_not_fit_follows_the_call() {
        let mut call = shell(&"x".repeat(60));
        call.stop();
        assert!(shown_after(&call, 1)[0].ends_with("xx  stopped"));
    }
}
