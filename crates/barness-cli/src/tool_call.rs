use std::time::{Duration, SystemTime};

use barness_server::{Ending, ToolOutput};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span, Text};

use crate::page::TAB;
use crate::transcript::{
    CallDescription, Mark, Piece, Tone, beside_rule, describe_call, describe_ending,
    describe_output, last_lines, style, without_last_line,
};
use crate::wrap::{cut, wrapped};

const STATUS_GAP: usize = 2;
const MIN_STEP_WIDTH: usize = 28;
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
    description: CallDescription,
    is_result_obvious: bool,
    started: Option<SystemTime>,
    took: Option<Duration>,
    state: State,
    output: Vec<Piece>,
    last_lines: Vec<String>,
}

impl ToolCall {
    pub fn new(id: &str, name: &str, arguments: &str, started: Option<SystemTime>) -> Self {
        Self {
            id: id.into(),
            description: describe_call(name, arguments),
            is_result_obvious: matches!(name, "read" | "edit"),
            started,
            took: None,
            state: State::Running,
            output: Vec::new(),
            last_lines: Vec::new(),
        }
    }

    pub fn finish(&mut self, output: &ToolOutput, background_command: Option<u64>) {
        let Some(number) = background_command else {
            self.state = State::Finished(output.ending);
            self.took = output.took;
            self.last_lines.clear();
            if !self.is_result_obvious || output.ending.is_error() {
                self.output = describe_output(output);
            }
            return;
        };
        self.state = State::InBackground(number);
        if self.last_lines.is_empty() {
            self.last_lines = last_lines(without_last_line(&output.content));
        }
    }

    pub fn show_last_lines(&mut self, output: &str) {
        self.last_lines = last_lines(output);
    }

    pub fn end_in_background(&mut self, ending: Ending, took: Option<Duration>) {
        if let State::InBackground(number) = self.state {
            self.state = State::EndedInBackground(number, ending);
            self.took = took;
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

    fn mark(&self) -> Mark {
        match self.state {
            State::Running => Mark::Active,
            State::InBackground(_) => Mark::InBackground,
            State::Finished(ending) | State::EndedInBackground(_, ending) => {
                Mark::ended(ending.is_error())
            }
            State::Stopped => Mark::Stopped,
        }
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
        let width = usize::from(width);
        let status = Span::raw(self.status(now)).dim();
        let beside_status = width.saturating_sub(status.width() + STATUS_GAP);
        let needed = self.first_step_width().min(MIN_STEP_WIDTH);
        let is_beside = status.width() > 0 && beside_status >= needed;
        let mut lines = self.step_lines(if is_beside { beside_status } else { width });
        let mut details = Vec::new();
        if is_beside && let Some(first) = lines.first_mut() {
            let gap = width.saturating_sub(first.width() + status.width());
            first.extend([Span::raw(" ".repeat(gap)), status]);
        } else if status.width() > 0 {
            details.push(Piece::new(Tone::Output, status.content));
        }
        let detail_width = width.saturating_sub(2);
        for Piece { tone, text } in self.description.changes.iter().chain(&self.output) {
            let rows = wrapped(&text.replace('\t', TAB), detail_width);
            details.extend(rows.into_iter().map(|row| Piece::new(*tone, row)));
        }
        details.extend(self.shown_lines().iter().map(|line| {
            let line = line.replace('\t', TAB);
            Piece::new(Tone::Output, cut(&line, detail_width))
        }));
        lines.extend(beside_rule(details).map(|row| Line::from_iter(row.map(span))));
        lines.into()
    }

    fn first_step_width(&self) -> usize {
        let lines = self.step_lines(usize::MAX);
        lines.first().map_or(0, Line::width)
    }

    fn step_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for (verb, subject) in &self.description.steps {
            let start = vec![span(self.mark().piece()), format!(" {verb} ").dim()];
            let indent = Line::from(start.clone()).width();
            let subject = subject.replace('\t', TAB);
            let rows = subject
                .split('\n')
                .flat_map(|line| wrapped(line, width.saturating_sub(indent)));
            for (index, row) in rows.enumerate() {
                let mut line = match index {
                    0 => Line::from(start.clone()),
                    _ => Line::from(" ".repeat(indent)),
                };
                line.push_span(row);
                lines.push(line);
            }
        }
        lines
    }

    fn status(&self, now: SystemTime) -> String {
        let background = |number| Some(format!("background {number}"));
        let (place, ending) = match self.state {
            State::Running => (None, None),
            State::InBackground(number) => (background(number), None),
            State::Finished(Ending::Succeeded) => (None, self.description.line_counts.clone()),
            State::Finished(ending) => (None, describe_ending(ending)),
            State::EndedInBackground(number, ending) => {
                let ending = describe_ending(ending).unwrap_or_else(|| "ended".into());
                (background(number), Some(ending))
            }
            State::Stopped => (None, Some("stopped".into())),
        };
        let time = self
            .time(now)
            .filter(|time| time.as_secs() > 0)
            .map(describe_elapsed);
        let parts: Vec<String> = [place, ending, time].into_iter().flatten().collect();
        parts.join(" · ")
    }

    fn time(&self, now: SystemTime) -> Option<Duration> {
        if self.can_change() {
            let started = self.started?;
            return Some(now.duration_since(started).unwrap_or_default());
        }
        self.took
    }
}

fn span(piece: Piece) -> Span<'static> {
    Span::styled(piece.text, style(piece.tone))
}

pub fn describe_elapsed(elapsed: Duration) -> String {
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
            took: None,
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
        assert!(running[0].starts_with("● $ ls  ") && running[0].ends_with("  1m 5s"));
        assert_eq!(Line::from(running[0].as_str()).width(), usize::from(WIDTH));
        call.finish(
            &output("a.txt\nb.txt\n[exit code 0]", Ending::Exited(Exit::Code(0))),
            None,
        );
        assert_eq!(shown_after(&call, 70), ["✓ $ ls", "│ a.txt", "╰ b.txt"]);
        call.finish(
            &output("no\n[exit code 1]", Ending::Exited(Exit::Code(1))),
            None,
        );
        let failed = shown_after(&call, 70);
        assert!(failed[0].starts_with("✗ $ ls  ") && failed[0].ends_with("  exit 1"));
        assert_eq!(failed[1..], ["╰ no"]);
        call.finish(&output("error: no sandbox", Ending::Failed), None);
        let failed = ["✗ $ ls", "╰ error: no sandbox"];
        assert_eq!(shown_after(&call, 70), failed);
    }

    #[test]
    fn a_finished_command_keeps_showing_how_long_it_took() {
        for (code, millis, expected) in [
            (0, 42_900, "  42s"),
            (101, 8_000, "  exit 101 · 8s"),
            (0, 900, "✓ $ make"),
        ] {
            let mut call = shell("make");
            let finished = ToolOutput {
                took: Some(Duration::from_millis(millis)),
                ..output("", Ending::Exited(Exit::Code(code)))
            };
            call.finish(&finished, None);
            let shown = shown_after(&call, 500);
            assert!(shown[0].ends_with(expected), "{shown:?}");
        }
    }

    #[test]
    fn a_background_command_shows_its_number_until_it_ends() {
        let mut call = shell("serve");
        call.finish(
            &output("[running as background command 2]", Ending::Succeeded),
            Some(2),
        );
        let running = shown_after(&call, 5);
        assert!(running.len() == 1 && running[0].starts_with('◌'));
        assert!(running[0].ends_with("  background 2 · 5s"), "{running:?}");
        assert!(call.is_background_command(2) && call.can_change());
        call.finish(
            &output(
                "ready\n[running as background command 2]",
                Ending::Succeeded,
            ),
            Some(2),
        );
        assert_eq!(shown_after(&call, 5)[1..], ["╰ ready"]);
        call.end_in_background(Ending::Exited(Exit::Code(3)), Some(Duration::from_secs(65)));
        let ended = shown_after(&call, 9);
        assert!(ended.len() == 1 && ended[0].starts_with('✗'));
        assert!(ended[0].ends_with("  background 2 · exit 3 · 1m 5s"));
        assert!(!call.can_change());
    }

    #[test]
    fn an_edit_shows_and_counts_only_the_lines_that_changed() {
        for (old, new, counts, changes) in [
            (
                r"a\nb\nc",
                r"a\nx\ny\nc",
                "  +2 −1",
                ["│ − b", "│ + x", "╰ + y"].as_slice(),
            ),
            (r"a\na", r"a\na\na", "  +1", &["╰ + a"]),
            (r"a\nb\n", r"a\n", "  −1", &["╰ − b"]),
            ("", r"a\nb\n", "  +2", &["│ + a", "╰ + b"]),
            (r"a\n", "a", "a.rs", &[]),
        ] {
            let arguments = format!(r#"{{"path":"a.rs","old_text":"{old}","new_text":"{new}"}}"#);
            let mut call = ToolCall::new("a", "edit", &arguments, None);
            assert_eq!(shown_after(&call, 0)[0], "● edit a.rs");
            call.finish(&output("edited", Ending::Succeeded), None);
            let shown = shown_after(&call, 0);
            assert!(shown[0].ends_with(counts), "{shown:?}");
            assert_eq!(shown[1..], *changes);
        }
    }

    #[test]
    fn a_long_edit_is_counted_in_full() {
        let new = "x\\n".repeat(50);
        let arguments = format!(r#"{{"path":"a.rs","old_text":"","new_text":"{new}"}}"#);
        let mut call = ToolCall::new("a", "edit", &arguments, None);
        call.finish(&output("created", Ending::Succeeded), None);
        let shown = shown_after(&call, 0);
        assert!(shown[0].ends_with("  +50"), "{shown:?}");
        assert_eq!(shown.len(), 14);
        assert_eq!(shown[7], "│ + … 38 more lines");
    }

    #[test]
    fn reads_and_edits_show_their_errors_but_not_their_results() {
        let arguments = r#"{"path":"a.rs","old_text":"one\ntwo","new_text":"three"}"#;
        for (name, changes) in [
            ("read", [].as_slice()),
            ("edit", ["│ − one", "│ − two", "╰ + three"].as_slice()),
        ] {
            let mut call = ToolCall::new("a", name, arguments, None);
            call.finish(&output("the result", Ending::Succeeded), None);
            let shown = shown_after(&call, 0);
            assert!(shown[0].starts_with(&format!("✓ {name} a.rs")));
            assert_eq!(shown[1..], *changes);
            call.finish(&output("error: no such file", Ending::Failed), None);
            let shown = shown_after(&call, 0);
            assert_eq!(shown[0], format!("✗ {name} a.rs"));
            assert_eq!(shown.last().unwrap(), "╰ error: no such file");
        }
    }

    #[test]
    fn a_finished_command_is_shortened_in_the_middle_and_wrapped() {
        let mut call = shell("make");
        let long = "x".repeat(50);
        call.show_last_lines("5");
        let content = format!("1\n\n\t2\n3\n4\n5\n{long}\n[exit code 0]");
        call.finish(&output(&content, Ending::Exited(Exit::Code(0))), None);
        let wrapped = [38, 12].map(|count| "x".repeat(count));
        assert_eq!(
            shown_after(&call, 0)[1..],
            [
                "│ 1",
                "│     2",
                "│ … 2 more lines",
                "│ 5",
                &format!("│ {}", wrapped[0]),
                &format!("╰ {}", wrapped[1]),
            ]
        );
    }

    #[test]
    fn an_interrupted_command_shows_that_instead_of_its_last_lines() {
        let mut call = shell("make");
        call.show_last_lines("one");
        call.finish(&output("interrupted", Ending::Failed), None);
        assert_eq!(shown_after(&call, 0)[1..], ["╰ interrupted"]);
    }

    #[test]
    fn only_the_marker_of_a_failed_call_is_red() {
        let mut call = shell("ls");
        let failed = output("no\n[exit code 1]", Ending::Exited(Exit::Code(1)));
        call.finish(&failed, None);
        let text = call.text(WIDTH, SystemTime::UNIX_EPOCH);
        let red = Span::styled("✗", style(Tone::Error));
        let spans: Vec<&Span> = text.iter().flat_map(|line| &line.spans).collect();
        assert_eq!(*spans[0], red);
        assert!(spans[1..].iter().all(|span| span.style != red.style));
    }

    #[test]
    fn every_question_is_marked_but_not_every_line_of_a_command() {
        let arguments = r#"{"questions":[{"question":"A?"},{"question":"B?"}]}"#;
        let mut call = ToolCall::new("a", "question", arguments, None);
        assert_eq!(shown_after(&call, 0), ["● ask A?", "● ask B?"]);
        call.finish(&output("closed", Ending::Failed), None);
        let failed = ["✗ ask A?", "✗ ask B?", "╰ closed"];
        assert_eq!(shown_after(&call, 0), failed);
        let call = shell(r"cd a\nls");
        assert_eq!(shown_after(&call, 0), ["● $ cd a", "    ls"]);
    }

    #[test]
    fn the_last_lines_are_shown_until_the_call_ends() {
        let mut call = shell("make");
        let long = "日".repeat(30);
        let written = ["one", "\x1b[32mtwo\x1b[0m\r\x1b[K", "\x1b[0m", &long];
        call.show_last_lines(&written.join("\n"));
        let cut = format!("╰ {}", "日".repeat(19));
        assert_eq!(shown_after(&call, 0)[1..], ["│ one", "│ two", &cut]);
        call.finish(
            &output("one\n[running as background command 2]", Ending::Succeeded),
            Some(2),
        );
        assert_eq!(shown_after(&call, 0)[1..], [cut]);
        call.end_in_background(Ending::Exited(Exit::Code(0)), None);
        assert_eq!(shown_after(&call, 0).len(), 1);
    }

    #[test]
    fn a_stopped_call_is_neither_finished_nor_failed() {
        let mut call = shell("ls");
        call.stop();
        let shown = shown_after(&call, 1);
        assert!(shown[0].starts_with("■ $ ls ") && shown[0].ends_with(" stopped"));
    }

    #[test]
    fn long_commands_wrap_under_their_first_word_and_beside_the_status() {
        let call = shell("cargo test --workspace --all-targets --quiet");
        assert_eq!(
            shown_after(&call, 9),
            [
                "● $ cargo test --workspace            9s",
                "    --all-targets --quiet",
            ]
        );
    }

    #[test]
    fn a_status_without_room_beside_the_command_goes_below_it() {
        let mut call = shell("cargo watch -x check");
        call.finish(&output("[running]", Ending::Succeeded), Some(2));
        call.show_last_lines("ready");
        assert_eq!(
            shown_after(&call, 9),
            ["◌ $ cargo watch -x check", "│ background 2 · 9s", "╰ ready",]
        );
    }
}
