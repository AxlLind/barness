use std::collections::VecDeque;

use barness_core::agent::{ContextUsage, Event};
use barness_core::model::Delta;
use barness_core::tools::ToolOutput;
use serde_json::Value;

const MAX_SHOWN_LINES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tone {
    Prompt,
    Answer,
    Thinking,
    Call,
    Output,
    Error,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub tone: Tone,
    pub text: String,
}

impl Piece {
    pub fn new(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            tone,
            text: text.into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Start,
    Reasoning,
    Answer,
    Tool,
}

pub struct Transcript {
    section: Section,
    held_whitespace: String,
    running: VecDeque<Piece>,
    are_parallel: bool,
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            section: Section::Start,
            held_whitespace: String::new(),
            running: VecDeque::new(),
            are_parallel: false,
        }
    }

    pub fn render(&mut self, event: &Event) -> Vec<Piece> {
        match event {
            Event::Delta(Delta::Reasoning(text)) => {
                self.stream(Section::Reasoning, Tone::Thinking, text)
            }
            Event::Delta(Delta::Text(text)) => self.stream(Section::Answer, Tone::Answer, text),
            Event::ToolStarted { name, arguments } => {
                let mut pieces = vec![self.enter(Section::Tool)];
                let call = describe_call(name, arguments);
                self.are_parallel = !self.running.is_empty();
                self.running.extend(call.first().cloned());
                pieces.extend(call);
                pieces
            }
            Event::ToolFinished(output) => {
                let call = self.running.pop_front();
                let mut pieces = Vec::new();
                if self.are_parallel {
                    pieces.push(self.enter(Section::Tool));
                    pieces.extend(call);
                }
                pieces.push(describe_output(output));
                pieces
            }
            Event::ContextUsed(_) | Event::SubagentsRunning(_) => Vec::new(),
            Event::SubagentFinished {
                session,
                description,
                problem,
            } => {
                let (tone, outcome) = match problem {
                    Some(problem) => (Tone::Error, format!("failed: {problem}")),
                    None => (Tone::Call, "finished".into()),
                };
                let text = format!("subagent {session} ({description}) {outcome}");
                vec![
                    self.enter(Section::Tool),
                    Piece::new(tone, printable(&text) + "\n"),
                ]
            }
            Event::UserMessage(text) => vec![
                self.enter(Section::Tool),
                Piece::new(Tone::Prompt, format!("> {}\n", printable(text))),
            ],
            Event::Retrying { problem, delay } => {
                let seconds = delay.as_secs();
                let text = format!("{}, retrying in {seconds}s\n", printable(problem));
                vec![self.enter(Section::Tool), Piece::new(Tone::Error, text)]
            }
            Event::EmptyAnswer => vec![
                self.enter(Section::Tool),
                Piece::new(
                    Tone::Error,
                    "the model gave an empty answer, asking again\n",
                ),
            ],
            Event::Summarizing => vec![
                self.enter(Section::Tool),
                Piece::new(Tone::Call, "context is full, summarizing earlier work\n"),
            ],
            Event::Summarized(summary) => {
                vec![Piece::new(Tone::Output, printable(summary) + "\n")]
            }
        }
    }

    pub fn finish(&mut self) -> Vec<Piece> {
        match self.section {
            Section::Reasoning | Section::Answer => vec![Piece::new(Tone::Answer, "\n")],
            Section::Start | Section::Tool => Vec::new(),
        }
    }

    fn stream(&mut self, section: Section, tone: Tone, text: &str) -> Vec<Piece> {
        let text = printable(text);
        let mut pieces = Vec::new();
        let mut text = text.as_str();
        if self.section != section {
            text = text.trim_start();
            if text.is_empty() {
                return pieces;
            }
            pieces.push(self.enter(section));
        }
        let visible = text.trim_end();
        if !visible.is_empty() {
            let held = std::mem::take(&mut self.held_whitespace);
            pieces.push(Piece::new(tone, held + visible));
        }
        self.held_whitespace.push_str(&text[visible.len()..]);
        pieces
    }

    fn enter(&mut self, section: Section) -> Piece {
        self.held_whitespace.clear();
        let gap = match self.section {
            Section::Start => "",
            Section::Reasoning | Section::Answer => "\n\n",
            Section::Tool => "\n",
        };
        self.section = section;
        Piece::new(Tone::Answer, gap)
    }
}

pub fn describe_usage(usage: ContextUsage) -> String {
    let tokens = compact(usage.tokens);
    match usage.window {
        Some(window) if window > 0 => {
            let percent = 100.0 * f64::from(usage.tokens) / f64::from(window);
            format!("{tokens} / {} ({percent:.0}%)", compact(window))
        }
        _ => format!("{tokens} tokens"),
    }
}

fn compact(count: u32) -> String {
    let (divisor, unit) = match count {
        0..1_000 => return count.to_string(),
        1_000..999_950 => (1e3, "k"),
        _ => (1e6, "M"),
    };
    let number = format!("{:.1}", f64::from(count) / divisor);
    format!("{}{unit}", number.trim_end_matches(".0"))
}

fn describe_call(name: &str, arguments: &str) -> Vec<Piece> {
    let parsed: Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |key: &str| parsed[key].as_str().map(printable);
    let call = |text: String| Piece::new(Tone::Call, text + "\n");
    match (name, field("command"), field("path")) {
        ("shell", Some(command), _) => vec![call(format!("$ {}", shortened(&command)))],
        ("read", _, Some(path)) => match parsed["start_line"].as_u64() {
            Some(line) if line > 1 => vec![call(format!("read {path} from line {line}"))],
            _ => vec![call(format!("read {path}"))],
        },
        ("subagent", _, _) => {
            let [kind, description] =
                ["type", "description"].map(|key| field(key).unwrap_or_default());
            vec![call(format!("{kind} subagent: {description}"))]
        }
        ("edit", _, Some(path)) => {
            let marked = |tone, marker, key| {
                let lines = shortened(&field(key).unwrap_or_default())
                    .lines()
                    .map(|line| format!("{marker} {line}\n"))
                    .collect::<String>();
                Piece::new(tone, lines)
            };
            vec![
                call(format!("edit {path}")),
                marked(Tone::Removed, '-', "old_text"),
                marked(Tone::Added, '+', "new_text"),
            ]
        }
        _ => vec![call(format!(
            "{} {}",
            printable(name),
            printable(arguments)
        ))],
    }
}

fn describe_output(output: &ToolOutput) -> Piece {
    let tone = if output.is_error {
        Tone::Error
    } else {
        Tone::Output
    };
    Piece::new(tone, shortened(&printable(&output.content)) + "\n")
}

pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn shortened(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= MAX_SHOWN_LINES {
        return lines.join("\n");
    }
    let half = MAX_SHOWN_LINES / 2;
    format!(
        "{}\n... {} more lines ...\n{}",
        lines[..half].join("\n"),
        lines.len() - 2 * half,
        lines[lines.len() - half..].join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(pieces: &[Piece]) -> String {
        pieces.iter().map(|piece| piece.text.as_str()).collect()
    }

    fn reasoning(text: &str) -> Event {
        Event::Delta(Delta::Reasoning(text.into()))
    }

    fn answer(text: &str) -> Event {
        Event::Delta(Delta::Text(text.into()))
    }

    #[test]
    fn sections_are_separated_by_exactly_one_blank_line() {
        let mut transcript = Transcript::new();
        let mut pieces = Vec::new();
        for event in [
            reasoning("\nhm"),
            reasoning("m\n\n"),
            reasoning("ok\n"),
            answer("\n\n"),
            answer("Hi"),
            answer(" there\n\n"),
            Event::ToolStarted {
                name: "shell".into(),
                arguments: r#"{"command":"ls"}"#.into(),
            },
            Event::ToolFinished(ToolOutput {
                content: "a.txt\n[exit code 0]".into(),
                is_error: false,
            }),
            answer("\nDone.\n"),
        ] {
            pieces.extend(transcript.render(&event));
        }
        pieces.extend(transcript.finish());
        assert_eq!(
            joined(&pieces),
            "hmm\n\nok\n\nHi there\n\n$ ls\na.txt\n[exit code 0]\n\nDone.\n"
        );
    }

    #[test]
    fn tool_calls_are_shown_without_json() {
        let edit = r#"{"path":"a.rs","old_text":"one\ntwo","new_text":"three"}"#;
        for (name, arguments, expected) in [
            ("read", r#"{"path":"a.rs","start_line":1}"#, "read a.rs\n"),
            (
                "read",
                r#"{"path":"a.rs","start_line":9}"#,
                "read a.rs from line 9\n",
            ),
            ("edit", edit, "edit a.rs\n- one\n- two\n+ three\n"),
            ("shell", "{broken", "shell {broken\n"),
        ] {
            assert_eq!(joined(&describe_call(name, arguments)), expected);
        }
    }

    #[test]
    fn usage_shows_tokens_window_and_percentage() {
        for (tokens, window, expected) in [
            (950, Some(32_768), "950 / 32.8k (3%)"),
            (18_240, Some(32_768), "18.2k / 32.8k (56%)"),
            (100_000, Some(200_000), "100k / 200k (50%)"),
            (999_999, Some(1_000_000), "1M / 1M (100%)"),
            (1_234, None, "1.2k tokens"),
        ] {
            assert_eq!(describe_usage(ContextUsage { tokens, window }), expected);
        }
    }

    #[test]
    fn terminal_escape_sequences_are_removed() {
        assert_eq!(printable("a\x1b[2J\x07\n\tå"), "a[2J\n\tå");
        let call = describe_call("shell", r#"{"command":"echo \u001b[2J"}"#);
        assert_eq!(joined(&call), "$ echo [2J\n");
    }

    #[test]
    fn long_text_is_shortened_in_the_middle() {
        let text: Vec<String> = (1..=100).map(|line| line.to_string()).collect();
        let shown = shortened(&text.join("\n"));
        assert!(shown.starts_with("1\n"));
        assert!(shown.ends_with("\n100"));
        assert!(shown.contains("88 more lines"));
    }

    #[test]
    fn outputs_of_parallel_calls_are_labelled_with_their_call() {
        let mut transcript = Transcript::new();
        let start = |command: &str| Event::ToolStarted {
            name: "shell".into(),
            arguments: format!(r#"{{"command":"{command}"}}"#),
        };
        let finish = |content: &str| {
            Event::ToolFinished(ToolOutput {
                content: content.into(),
                is_error: false,
            })
        };
        let mut show = |events: &[Event]| -> String {
            events
                .iter()
                .flat_map(|event| transcript.render(event))
                .map(|piece| piece.text)
                .collect()
        };
        assert_eq!(
            show(&[start("a"), start("b"), finish("1"), finish("2")]),
            "$ a\n\n$ b\n\n$ a\n1\n\n$ b\n2\n"
        );
        assert_eq!(show(&[start("c"), finish("3")]), "\n$ c\n3\n");
    }
}
