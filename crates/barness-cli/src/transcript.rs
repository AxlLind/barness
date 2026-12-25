use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, SystemTime};

use barness_server::{
    BackgroundCommand, ContextUsage, Delta, Event, FoundSkills, ListedSession, Outcome, ToolOutput,
};
use ratatui::style::{Color, Style};
use serde_json::Value;

const SUCCESS: &str = "[exit code 0]";
const MAX_SHOWN_LINES: usize = 12;
const MAX_LISTED_SESSIONS: usize = 20;
const MAX_PROMPT_PREVIEW: usize = 60;
const MAX_REPLAYED_EVENTS: usize = 100;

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
    running: VecDeque<(Piece, bool)>,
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
                let call = describe_call(name, arguments);
                let is_shown = !starts_in_background(name, arguments);
                self.are_parallel = !self.running.is_empty();
                self.running
                    .extend(call.first().cloned().map(|piece| (piece, is_shown)));
                if !is_shown {
                    return Vec::new();
                }
                let mut pieces = vec![self.enter(Section::Tool)];
                pieces.extend(call);
                pieces
            }
            Event::ToolFinished(output) => {
                let mut pieces = Vec::new();
                if let Some((call, is_shown)) = self.running.pop_front()
                    && (self.are_parallel || !is_shown)
                {
                    pieces.push(self.enter(Section::Tool));
                    pieces.push(call);
                }
                pieces.push(describe_output(output));
                pieces
            }
            Event::ContextUsed(_)
            | Event::SubagentStarted { .. }
            | Event::CommandsRunning { .. } => Vec::new(),
            Event::CommandEnded { command, output } => vec![
                self.enter(Section::Tool),
                Piece::new(
                    Tone::Call,
                    format!("● background command {command} ended\n"),
                ),
                describe_output(output),
            ],
            Event::SubagentFinished {
                session,
                description,
                problem,
            } => {
                let (tone, outcome) = match problem {
                    Some(problem) => (Tone::Error, format!("failed: {problem}")),
                    None => (Tone::Call, "finished".into()),
                };
                let text = format!("● subagent {session} ({description}) {outcome}");
                vec![
                    self.enter(Section::Tool),
                    Piece::new(tone, printable(&text) + "\n"),
                ]
            }
            Event::SessionNeedsInput(needs_input) => {
                let (tone, outcome) = match &needs_input.outcome {
                    Outcome::Finished => (Tone::Call, "finished".into()),
                    Outcome::Failed(problem) => (Tone::Error, format!("failed: {problem}")),
                    Outcome::Cancelled => (Tone::Call, "was stopped".into()),
                };
                let text = format!(
                    "● session {} in {} needs input: it {outcome}",
                    needs_input.session,
                    needs_input.project.display()
                );
                vec![
                    self.enter(Section::Tool),
                    Piece::new(tone, printable(&text) + "\n"),
                ]
            }
            Event::UserMessage(text) => vec![
                self.enter(Section::Tool),
                Piece::new(Tone::Prompt, format!("> {}\n", printable(text))),
            ],
            Event::ModeChanged(mode) => vec![
                self.enter(Section::Tool),
                Piece::new(Tone::Call, format!("● now in {} mode\n", mode.name())),
            ],
            Event::SkillChosen {
                name,
                is_found: false,
            } => vec![
                self.enter(Section::Tool),
                Piece::new(
                    Tone::Error,
                    format!("the skill {} was not found\n", printable(name)),
                ),
            ],
            Event::SkillChosen {
                name,
                is_found: true,
            } => vec![
                self.enter(Section::Tool),
                Piece::new(
                    Tone::Call,
                    format!("● using the skill {}\n", printable(name)),
                ),
            ],
            Event::Retrying { problem, delay } => {
                let seconds = delay.as_secs();
                let text = format!("{}, retrying in {seconds}s\n", printable(problem));
                vec![self.enter(Section::Tool), Piece::new(Tone::Error, text)]
            }
            Event::CutOff => vec![
                self.enter(Section::Tool),
                Piece::new(Tone::Call, "the answer hit the output limit, continuing\n"),
            ],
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
            Event::Asked(_) | Event::Answered => Vec::new(),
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

pub fn describe_sessions(sessions: &[ListedSession]) -> String {
    if sessions.is_empty() {
        return "no sessions in this project yet".into();
    }
    let now = SystemTime::now();
    let lines = sessions.iter().take(MAX_LISTED_SESSIONS);
    let lines = lines.map(|listed| describe_listed(listed, now, None));
    lines.collect::<Vec<_>>().join("\n")
}

pub fn describe_all_sessions(sessions: &[ListedSession], home: &Path) -> String {
    if sessions.is_empty() {
        return "no sessions yet".into();
    }
    let now = SystemTime::now();
    let sessions = &sessions[..sessions.len().min(MAX_LISTED_SESSIONS)];
    let projects: Vec<String> = sessions
        .iter()
        .map(|listed| project_name(&listed.summary.project, home))
        .collect();
    let width = projects.iter().map(|project| project.chars().count()).max();
    let width = width.unwrap_or_default();
    sessions
        .iter()
        .zip(projects)
        .map(|(listed, project)| {
            let project = format!("{project:<width$}");
            describe_listed(listed, now, Some(&project))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn project_name(project: &Path, home: &Path) -> String {
    let shortened = match project.strip_prefix(home) {
        Ok(inside) if inside.as_os_str().is_empty() => "~".into(),
        Ok(inside) => format!("~/{}", inside.display()),
        Err(_) => project.display().to_string(),
    };
    printable(&shortened)
}

fn describe_listed(listed: &ListedSession, now: SystemTime, project: Option<&str>) -> String {
    let session = &listed.summary;
    let age = now.duration_since(session.last_used).unwrap_or_default();
    let project = project
        .map(|project| format!("{project}  "))
        .unwrap_or_default();
    let mut line = format!(
        "{:>5}  {:<11}  {:>8}  {project}{}",
        session.id,
        describe_state(listed),
        describe_age(age),
        prompt_preview(&session.first_prompt)
    );
    if listed.commands > 0 && !listed.is_working && !listed.is_waiting {
        let commands = match listed.commands {
            1 => "1 command running".into(),
            count => format!("{count} commands running"),
        };
        line.push_str(&format!("  · {commands}"));
    }
    line
}

pub fn describe_skills(found: &FoundSkills) -> String {
    if found.skills.is_empty() {
        return "there are no skills; add them in .agents/skills, \
                ~/.config/barness/skills, or ~/.agents/skills"
            .into();
    }
    let mut described = String::new();
    for skill in &found.skills {
        let description = prompt_preview(&skill.description);
        let file = skill.file.display();
        described.push_str(&printable(&format!(
            "{}: {description}\n  {file}\n",
            skill.name
        )));
    }
    described + "/skill <name> uses one"
}

pub fn describe_background_commands(commands: &[BackgroundCommand]) -> String {
    let mut described = String::new();
    for command in commands {
        let command_line = describe_background_command(command);
        described.push_str(&format!("{:>5}  {command_line}\n", command.number));
    }
    described + "/stop <number> stops one"
}

pub fn describe_background_command(command: &BackgroundCommand) -> String {
    let waiting = if command.is_awaited {
        "  · the agent waits for it"
    } else {
        ""
    };
    format!("{}{waiting}", prompt_preview(&command.script))
}

pub fn describe_state(session: &ListedSession) -> &'static str {
    match &session.summary.last_outcome {
        _ if session.is_working => "working",
        _ if session.is_waiting => "waiting",
        None => "interrupted",
        Some(Outcome::Finished) => "finished",
        Some(Outcome::Cancelled) => "stopped",
        Some(Outcome::Failed(_)) => "failed",
    }
}

pub fn prompt_preview(prompt: &str) -> String {
    printable(prompt)
        .replace(['\n', '\t'], " ")
        .chars()
        .take(MAX_PROMPT_PREVIEW)
        .collect()
}

fn describe_age(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}

pub fn replay(events: &[Event]) -> Vec<Piece> {
    let shown = last_events(events, MAX_REPLAYED_EVENTS);
    let mut transcript = Transcript::new();
    let mut pieces = Vec::new();
    if shown.len() < events.len() {
        let note = "earlier messages are not shown\n";
        pieces.push(Piece::new(Tone::Output, note));
    }
    for event in shown {
        pieces.extend(transcript.render(event));
    }
    pieces.extend(transcript.finish());
    pieces
}

fn last_events(events: &[Event], count: usize) -> &[Event] {
    let is_started = |index: usize| matches!(events[index], Event::ToolStarted { .. });
    let separates_calls_from_results = |index: usize| {
        matches!(events[index], Event::ToolFinished(_))
            || (index > 0 && is_started(index) && is_started(index - 1))
    };
    let start = (events.len().saturating_sub(count)..events.len())
        .find(|&index| !separates_calls_from_results(index))
        .unwrap_or(events.len());
    &events[start..]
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

fn starts_in_background(name: &str, arguments: &str) -> bool {
    let parsed: Value = serde_json::from_str(arguments).unwrap_or_default();
    name == "shell" && parsed["background"] == true
}

fn describe_call(name: &str, arguments: &str) -> Vec<Piece> {
    let parsed: Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |key: &str| parsed[key].as_str().map(printable);
    let call = |text: String| Piece::new(Tone::Call, format!("● {text}\n"));
    match (name, field("command"), field("path")) {
        ("shell", Some(command), _) => vec![call(format!("$ {}", shortened(&command)))],
        ("read", _, Some(path)) => match parsed["start_line"].as_u64() {
            Some(line) if line > 1 => vec![call(format!("read {path} from line {line}"))],
            _ => vec![call(format!("read {path}"))],
        },
        ("stop_command", _, _) => vec![call(format!("stop command {}", parsed["command"]))],
        ("question", _, _) => {
            let questions = parsed["questions"].as_array().cloned().unwrap_or_default();
            let asked = questions
                .iter()
                .filter_map(|question| question["question"].as_str())
                .map(|question| format!("asked: {}", printable(question)));
            asked.map(call).collect()
        }
        ("subagent", _, _) => {
            let [kind, description] =
                ["type", "description"].map(|key| field(key).unwrap_or_default());
            vec![call(format!("{kind} subagent: {description}"))]
        }
        ("edit", _, Some(path)) => {
            let marked = |tone, marker, key| {
                let lines = shortened(&field(key).unwrap_or_default())
                    .lines()
                    .map(|line| format!("  {marker} {line}\n"))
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
    let content = printable(&output.content);
    let visible = match content.strip_suffix(SUCCESS).unwrap_or(&content) {
        "" => "done",
        visible => visible,
    };
    let indented = shortened(visible)
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<String>();
    Piece::new(tone, indented)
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
    use barness_server::{SessionSummary, Skill};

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
            "hmm\n\nok\n\nHi there\n\n● $ ls\n  a.txt\n\nDone.\n"
        );
    }

    #[test]
    fn tool_calls_are_shown_without_json() {
        let edit = r#"{"path":"a.rs","old_text":"one\ntwo","new_text":"three"}"#;
        for (name, arguments, expected) in [
            ("read", r#"{"path":"a.rs","start_line":1}"#, "● read a.rs\n"),
            (
                "read",
                r#"{"path":"a.rs","start_line":9}"#,
                "● read a.rs from line 9\n",
            ),
            ("edit", edit, "● edit a.rs\n  - one\n  - two\n  + three\n"),
            ("shell", "{broken", "● shell {broken\n"),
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
        assert_eq!(joined(&call), "● $ echo [2J\n");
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
            "● $ a\n\n● $ b\n\n● $ a\n  1\n\n● $ b\n  2\n"
        );
        assert_eq!(show(&[start("c"), finish("3")]), "\n● $ c\n  3\n");
    }

    #[test]
    fn background_commands_are_shown_once_with_their_number() {
        let mut transcript = Transcript::new();
        let start = |command: &str| Event::ToolStarted {
            name: "shell".into(),
            arguments: format!(r#"{{"command":"{command}","background":true}}"#),
        };
        let finish = |content: &str| {
            Event::ToolFinished(ToolOutput {
                content: content.into(),
                is_error: false,
            })
        };
        let shown: String = [start("a"), start("b"), finish("1"), finish("2")]
            .iter()
            .flat_map(|event| transcript.render(event))
            .map(|piece| piece.text)
            .collect();
        assert_eq!(shown, "● $ a\n  1\n\n● $ b\n  2\n");
    }

    #[test]
    fn a_long_conversation_is_shown_again_without_its_oldest_events() {
        let events: Vec<Event> = (0..=MAX_REPLAYED_EVENTS)
            .map(|number| Event::UserMessage(format!("prompt {number}")))
            .collect();
        let text = joined(&replay(&events));
        assert!(text.starts_with("earlier messages are not shown"));
        assert!(!text.contains("> prompt 0\n") && text.contains("> prompt 1\n"));
        assert!(!joined(&replay(&events[1..])).contains("not shown"));
    }

    #[test]
    fn replaying_never_starts_between_calls_and_their_results() {
        let started = || Event::ToolStarted {
            name: "shell".into(),
            arguments: "{}".into(),
        };
        let finished = || {
            Event::ToolFinished(ToolOutput {
                content: "x".into(),
                is_error: false,
            })
        };
        let events = [
            started(),
            started(),
            finished(),
            finished(),
            started(),
            finished(),
        ];
        for (count, expected) in [(6, 6), (5, 2), (4, 2), (3, 2), (2, 2), (1, 0)] {
            assert_eq!(last_events(&events, count).len(), expected, "{count}");
        }
    }

    #[test]
    fn skills_are_listed_with_their_files() {
        let mut found = FoundSkills::default();
        assert!(describe_skills(&found).contains(".agents/skills"));
        found.skills.push(Skill {
            name: "review".into(),
            description: "reviews code".into(),
            file: "/p/.agents/skills/review/SKILL.md".into(),
            is_manual: false,
        });
        assert_eq!(
            describe_skills(&found),
            "review: reviews code\n  /p/.agents/skills/review/SKILL.md\n/skill <name> uses one"
        );
    }

    #[test]
    fn a_session_needing_input_is_shown_as_its_own_line() {
        let needs_input = |outcome| {
            let event = Event::SessionNeedsInput(barness_server::NeedsInput {
                session: 13,
                project: "/p".into(),
                outcome,
            });
            joined(&Transcript::new().render(&event))
        };
        assert_eq!(
            needs_input(Outcome::Finished),
            "● session 13 in /p needs input: it finished\n"
        );
        assert!(needs_input(Outcome::Failed("x".into())).contains("it failed: x"));
    }

    #[test]
    fn sessions_of_every_project_show_their_folder() {
        let session = |id, project: &str| ListedSession {
            commands: 0,
            is_waiting: false,
            is_working: false,
            summary: SessionSummary {
                id,
                project: project.into(),
                last_outcome: Some(Outcome::Finished),
                last_used: SystemTime::now() - Duration::from_secs(2 * 3600 + 5),
                first_prompt: "fix".into(),
            },
        };
        let sessions = [
            session(3, "/home/me/app"),
            session(2, "/srv/x"),
            session(1, "/home/me"),
        ];
        assert_eq!(
            describe_all_sessions(&sessions, Path::new("/home/me")),
            "    3  finished       2h ago  ~/app   fix\n    \
             2  finished       2h ago  /srv/x  fix\n    \
             1  finished       2h ago  ~       fix"
        );
        assert_eq!(
            describe_all_sessions(&[], Path::new("/")),
            "no sessions yet"
        );
    }

    #[test]
    fn background_commands_are_listed_with_their_numbers() {
        let command = |number, script: &str, is_awaited| BackgroundCommand {
            number,
            script: script.into(),
            is_awaited,
        };
        let commands = [
            command(2, "npm run\ndev", false),
            command(5, "cargo test", true),
        ];
        assert_eq!(
            describe_background_commands(&commands),
            "    2  npm run dev\n    5  cargo test  · the agent waits for it\n\
             /stop <number> stops one"
        );
    }

    #[test]
    fn sessions_are_listed_on_one_line_each() {
        let session = |id, last_outcome, is_working| ListedSession {
            commands: 0,
            is_waiting: false,
            summary: SessionSummary {
                id,
                project: "/home/me/app".into(),
                last_outcome,
                last_used: SystemTime::now() - Duration::from_secs(2 * 3600 + 5),
                first_prompt: "fix\nthis".into(),
            },
            is_working,
        };
        let sessions = [
            session(12, Some(Outcome::Finished), false),
            session(11, None, true),
            session(9, None, false),
            ListedSession {
                is_waiting: true,
                commands: 1,
                ..session(8, Some(Outcome::Finished), false)
            },
            ListedSession {
                commands: 2,
                ..session(7, Some(Outcome::Finished), false)
            },
        ];
        assert_eq!(
            describe_sessions(&sessions),
            "   12  finished       2h ago  fix this\n   \
             11  working        2h ago  fix this\n    \
             9  interrupted    2h ago  fix this\n    \
             8  waiting        2h ago  fix this\n    \
             7  finished       2h ago  fix this  · 2 commands running"
        );
    }
}
