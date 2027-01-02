use std::path::Path;
use std::time::{Duration, SystemTime};

use barness_server::{
    BackgroundCommand, Delta, Ending, Event, Exit, FoundSkills, ListedSession, Outcome, ToolOutput,
};
use ratatui::style::Style;
use serde_json::Value;

use crate::theme;

const MAX_SHOWN_LINES: usize = 12;
const MAX_COMMAND_LINES: usize = 5;
const MAX_LISTED_SESSIONS: usize = 20;
const MAX_PROMPT_PREVIEW: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tone {
    Answer,
    Thinking,
    Call,
    Waiting,
    Rule,
    Output,
    Error,
    Added,
    Removed,
}

pub fn style(tone: Tone) -> Style {
    let plain = Style::default();
    match tone {
        Tone::Answer => plain,
        Tone::Thinking | Tone::Output => plain.dim(),
        Tone::Call => plain.fg(theme::ACCENT),
        Tone::Waiting => plain.fg(theme::WAITING),
        Tone::Rule => plain.fg(theme::LINE),
        Tone::Error | Tone::Removed => plain.fg(theme::BAD),
        Tone::Added => plain.fg(theme::GOOD),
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
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            section: Section::Start,
            held_whitespace: String::new(),
        }
    }

    pub fn render(&mut self, event: &Event) -> Vec<Piece> {
        match event {
            Event::Delta(Delta::Reasoning(text)) => {
                self.stream(Section::Reasoning, Tone::Thinking, text)
            }
            Event::Delta(Delta::Text(text)) => self.stream(Section::Answer, Tone::Answer, text),
            Event::ToolStarted { .. } | Event::UserMessage(_) => vec![self.enter(Section::Tool)],
            Event::ToolFinished { .. }
            | Event::OutputChanged { .. }
            | Event::ContextUsed(_)
            | Event::SubagentStarted { .. }
            | Event::CommandsRunning { .. } => Vec::new(),
            Event::CommandEnded { command, output } => {
                let text = describe_command_end(*command, output.ending);
                let mut pieces = self.step(Mark::ended(output.ending.is_error()), &text);
                for [rule, mut row] in beside_rule(describe_output(output)) {
                    row.text.push('\n');
                    pieces.extend([rule, row]);
                }
                pieces
            }
            Event::SubagentFinished {
                session,
                description,
                problem,
            } => {
                let outcome = match problem {
                    Some(problem) => format!("failed: {problem}"),
                    None => "finished".into(),
                };
                let text = format!("subagent {session} ({description}) {outcome}");
                self.step(Mark::ended(problem.is_some()), &text)
            }
            Event::SessionNeedsInput(needs_input) => {
                let outcome = match &needs_input.outcome {
                    Outcome::Finished => "finished".into(),
                    Outcome::Failed(problem) => format!("failed: {problem}"),
                    Outcome::Cancelled => "was stopped".into(),
                };
                let text = format!(
                    "session {} in {} needs input: it {outcome}",
                    needs_input.session,
                    needs_input.project.display()
                );
                let mark = match needs_input.outcome {
                    Outcome::Failed(_) => Mark::Failed,
                    Outcome::Finished | Outcome::Cancelled => Mark::Active,
                };
                self.step(mark, &text)
            }
            Event::ModeChanged(mode) => {
                self.step(Mark::Active, &format!("now in {} mode", mode.name()))
            }
            Event::SkillChosen {
                name,
                is_found: true,
            } => self.step(Mark::Active, &format!("using the skill {name}")),
            Event::SkillChosen {
                name,
                is_found: false,
            } => self.note(Tone::Error, &format!("the skill {name} was not found")),
            Event::Retrying { problem, delay } => {
                let text = format!("{problem}, retrying in {}s", delay.as_secs());
                self.note(Tone::Error, &text)
            }
            Event::CutOff => self.note(Tone::Call, "the answer hit the output limit, continuing"),
            Event::EmptyAnswer => {
                self.note(Tone::Error, "the model gave an empty answer, asking again")
            }
            Event::Summarizing => {
                self.note(Tone::Call, "context is full, summarizing earlier work")
            }
            Event::Summarized(summary) => {
                vec![Piece::new(Tone::Output, printable(summary) + "\n")]
            }
            Event::Asked(_) | Event::Answered | Event::ModelChanged(_) => Vec::new(),
        }
    }

    pub fn finish(&mut self) -> Vec<Piece> {
        match self.section {
            Section::Reasoning | Section::Answer => vec![Piece::new(Tone::Answer, "\n")],
            Section::Start | Section::Tool => Vec::new(),
        }
    }

    fn note(&mut self, tone: Tone, text: &str) -> Vec<Piece> {
        let text = printable(text) + "\n";
        vec![self.enter(Section::Tool), Piece::new(tone, text)]
    }

    fn step(&mut self, mark: Mark, text: &str) -> Vec<Piece> {
        let mut pieces = self.note(Tone::Answer, &format!(" {text}"));
        pieces.insert(1, mark.piece());
        pieces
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

pub fn describe_models(models: &[String], current: &str) -> String {
    let mut described = String::new();
    for model in models {
        let marker = if model == current { "●" } else { " " };
        described.push_str(&format!("{marker} {}\n", printable(model)));
    }
    described + "/model <name> switches to one"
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

pub fn describe_age(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}

pub struct CallDescription {
    pub steps: Vec<(String, String)>,
    pub changes: Vec<Piece>,
    pub line_counts: Option<String>,
}

pub fn describe_call(name: &str, arguments: &str) -> CallDescription {
    let parsed: Value = serde_json::from_str(arguments).unwrap_or_default();
    let field = |key: &str| parsed[key].as_str().map(printable);
    let one = |verb: &str, subject: String| vec![(verb.to_owned(), subject)];
    let mut changes = Vec::new();
    let mut line_counts = Vec::new();
    let steps = match (name, field("command"), field("path")) {
        ("shell", Some(command), _) => one("$", shortened(&command)),
        ("read", _, Some(path)) => match parsed["start_line"].as_u64() {
            Some(line) if line > 1 => one("read", format!("{path} from line {line}")),
            _ => one("read", path),
        },
        ("stop_command", _, _) => one("stop", format!("command {}", parsed["command"])),
        ("question", _, _) if parsed["questions"][0]["question"].is_string() => {
            let questions = parsed["questions"].as_array().into_iter().flatten();
            questions
                .filter_map(|question| question["question"].as_str())
                .map(|question| ("ask".into(), printable(question)))
                .collect()
        }
        ("subagent", _, _) => {
            let [kind, description] =
                ["type", "description"].map(|key| field(key).unwrap_or_default());
            one("agent", format!("{kind}: {description}"))
        }
        ("edit", _, Some(path)) => {
            let [old, new] =
                ["old_text", "new_text"].map(|key| parsed[key].as_str().unwrap_or_default());
            let (removed, added) = changed_lines(old, new);
            for (tone, sign, lines) in [(Tone::Removed, '−', &removed), (Tone::Added, '+', &added)]
            {
                let text = shortened(&printable(&lines.join("\n")));
                let lines = text.lines();
                changes.extend(lines.map(|line| Piece::new(tone, format!("{sign} {line}"))));
            }
            line_counts = [('+', added.len()), ('−', removed.len())]
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(sign, count)| format!("{sign}{count}"))
                .collect();
            one("edit", path)
        }
        _ => one(&printable(name), printable(arguments)),
    };
    CallDescription {
        steps,
        changes,
        line_counts: (!line_counts.is_empty()).then(|| line_counts.join(" ")),
    }
}

fn changed_lines<'a>(old: &'a str, new: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut old: Vec<&str> = old.lines().collect();
    let mut new: Vec<&str> = new.lines().collect();
    while !old.is_empty() && old.last() == new.last() {
        old.pop();
        new.pop();
    }
    let same = old.iter().zip(&new).take_while(|(old, new)| old == new);
    let same = same.count();
    (old.split_off(same), new.split_off(same))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mark {
    Active,
    InBackground,
    Succeeded,
    Failed,
    Stopped,
}

impl Mark {
    pub fn ended(has_failed: bool) -> Self {
        match has_failed {
            true => Self::Failed,
            false => Self::Succeeded,
        }
    }

    pub fn piece(self) -> Piece {
        let (tone, symbol) = match self {
            Self::Active => (Tone::Call, "●"),
            Self::InBackground => (Tone::Waiting, "◌"),
            Self::Succeeded => (Tone::Added, "✓"),
            Self::Failed => (Tone::Error, "✗"),
            Self::Stopped => (Tone::Output, "■"),
        };
        Piece::new(tone, symbol)
    }
}

pub fn beside_rule(rows: Vec<Piece>) -> impl Iterator<Item = [Piece; 2]> {
    let last = rows.len().saturating_sub(1);
    rows.into_iter().enumerate().map(move |(index, row)| {
        let rule = if index == last { "╰ " } else { "│ " };
        [Piece::new(Tone::Rule, rule), row]
    })
}

fn describe_command_end(command: u64, ending: Ending) -> String {
    let ending = describe_ending(ending)
        .map(|ending| format!(": {ending}"))
        .unwrap_or_default();
    format!("background command {command} ended{ending}")
}

pub fn describe_ending(ending: Ending) -> Option<String> {
    match ending {
        Ending::Exited(Exit::Code(0)) | Ending::Succeeded | Ending::Failed => None,
        Ending::Exited(Exit::Code(code)) => Some(format!("exit {code}")),
        Ending::Exited(Exit::Signal(signal)) => Some(format!("killed by signal {signal}")),
        Ending::Exited(Exit::Stopped) => Some("stopped".into()),
    }
}

pub fn without_last_line(text: &str) -> &str {
    text.rsplit_once('\n').map_or("", |(before, _)| before)
}

pub fn describe_output(output: &ToolOutput) -> Vec<Piece> {
    let lines = match output.ending {
        Ending::Exited(_) => finished_lines(output),
        Ending::Succeeded | Ending::Failed => {
            let lines = shortened(&printable_output(&output.content));
            lines.lines().map(str::to_owned).collect()
        }
    };
    let lines = lines.into_iter();
    lines.map(|line| Piece::new(Tone::Output, line)).collect()
}

pub fn last_lines(output: &str) -> Vec<String> {
    let mut lines = written_lines(output);
    lines.split_off(lines.len().saturating_sub(MAX_COMMAND_LINES))
}

pub fn finished_lines(output: &ToolOutput) -> Vec<String> {
    let lines = written_lines(without_last_line(&output.content));
    shortened_to(MAX_COMMAND_LINES, &lines.join("\n"))
        .lines()
        .map(str::to_owned)
        .collect()
}

fn written_lines(output: &str) -> Vec<String> {
    printable_output(output)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn printable_output(text: &str) -> String {
    let text = without_escape_sequences(text);
    let lines: Vec<&str> = text.split('\n').map(last_state).collect();
    printable(&lines.join("\n"))
}

fn last_state(line: &str) -> &str {
    line.rsplit('\r')
        .find(|state| !state.trim().is_empty())
        .unwrap_or_default()
}

fn without_escape_sequences(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text.chars().peekable();
    while let Some(character) = rest.next() {
        if character != '\x1b' {
            kept.push(character);
            continue;
        }
        match rest.next_if(|next| !next.is_control()) {
            Some('[') => {
                while rest.next_if(|next| matches!(next, ' '..='?')).is_some() {}
                rest.next_if(|next| matches!(next, '@'..='~'));
            }
            Some(']' | 'P' | 'X' | '^' | '_') => {
                while rest.next_if(|next| !next.is_control()).is_some() {}
            }
            Some(' '..='/') => {
                while rest.next_if(|next| matches!(next, ' '..='/')).is_some() {}
                rest.next_if(|next| matches!(next, '0'..='~'));
            }
            _ => {}
        }
    }
    kept
}

pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn shortened(text: &str) -> String {
    shortened_to(MAX_SHOWN_LINES, text)
}

fn shortened_to(max_lines: usize, text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return lines.join("\n");
    }
    let half = max_lines / 2;
    format!(
        "{}\n… {} more lines\n{}",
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
            Event::UserMessage("more".into()),
            answer("\nDone.\n"),
        ] {
            pieces.extend(transcript.render(&event));
        }
        pieces.extend(transcript.finish());
        assert_eq!(joined(&pieces), "hmm\n\nok\n\nHi there\n\n\nDone.\n");
    }

    #[test]
    fn tool_calls_are_shown_without_json() {
        for (name, arguments, expected) in [
            ("read", r#"{"path":"a.rs","start_line":1}"#, "read: a.rs"),
            (
                "read",
                r#"{"path":"a.rs","start_line":9}"#,
                "read: a.rs from line 9",
            ),
            ("shell", r#"{"command":"echo \u001b[2J"}"#, "$: echo [2J"),
            ("stop_command", r#"{"command":3}"#, "stop: command 3"),
            (
                "subagent",
                r#"{"type":"explore","description":"look"}"#,
                "agent: explore: look",
            ),
            ("shell", "{broken", "shell: {broken"),
            ("question", "{broken", "question: {broken"),
            (
                "question",
                r#"{"questions":[{"question":"A?"},{"question":"B?"}]}"#,
                "ask: A?\nask: B?",
            ),
        ] {
            let steps = describe_call(name, arguments).steps;
            let steps = steps
                .iter()
                .map(|(verb, subject)| format!("{verb}: {subject}"));
            assert_eq!(steps.collect::<Vec<_>>().join("\n"), expected);
        }
    }

    #[test]
    fn control_characters_are_removed() {
        assert_eq!(printable("a\x1b[2J\x07\n\tå"), "a[2J\n\tå");
    }

    #[test]
    fn only_the_marker_of_a_failed_background_command_is_red() {
        let ended = Event::CommandEnded {
            command: 3,
            output: ToolOutput {
                content: "no\n[exit code 1]".into(),
                ending: Ending::Exited(Exit::Code(1)),
                took: None,
            },
        };
        let pieces = Transcript::new().render(&ended);
        assert_eq!(
            pieces[1..],
            [
                Piece::new(Tone::Error, "✗"),
                Piece::new(Tone::Answer, " background command 3 ended: exit 1\n"),
                Piece::new(Tone::Rule, "╰ "),
                Piece::new(Tone::Output, "no\n"),
            ]
        );
    }

    #[test]
    fn only_the_marker_of_a_failed_subagent_is_red() {
        let ended = |problem: Option<&str>| {
            let event = Event::SubagentFinished {
                session: 3,
                description: "look".into(),
                problem: problem.map(String::from),
            };
            Transcript::new().render(&event).split_off(1)
        };
        assert_eq!(
            ended(Some("it crashed")),
            [
                Piece::new(Tone::Error, "✗"),
                Piece::new(Tone::Answer, " subagent 3 (look) failed: it crashed\n"),
            ]
        );
        assert_eq!(
            ended(None),
            [
                Piece::new(Tone::Added, "✓"),
                Piece::new(Tone::Answer, " subagent 3 (look) finished\n"),
            ]
        );
    }

    #[test]
    fn output_is_shown_without_colors_titles_and_links() {
        for (output, expected) in [
            ("\x1b[1;31merror\x1b[0m: [31m", "error: [31m"),
            ("\x1b]0;title\x07text", "text"),
            ("\x1b]8;;http://a.b\x1b\\link\x1b]8;;\x1b\\", "link"),
            ("\x1b(Bplain\x1b7\x1b[", "plain"),
            ("\x1b]never closed\nnext", "\nnext"),
        ] {
            assert_eq!(printable_output(output), expected);
        }
    }

    #[test]
    fn a_finished_command_shows_how_it_began_and_ended() {
        let output = ToolOutput {
            content: "1\n2\n3\n4\n\n5\n6\n[exit code 0]".into(),
            ending: Ending::Exited(Exit::Code(0)),
            took: None,
        };
        let shown = describe_output(&output);
        let shown: Vec<&str> = shown.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(shown, ["1", "2", "… 2 more lines", "5", "6"]);
    }

    #[test]
    fn output_shows_only_the_last_state_of_a_progress_bar() {
        for (output, expected) in [
            ("\r10%\r20%\r100%\n[exit code 0]", "100%\n[exit code 0]"),
            ("get\r\n\r\n50%\r\x1b[K\n", "get\n\n50%\n"),
            ("  indented\t\n", "  indented\t\n"),
        ] {
            assert_eq!(printable_output(output), expected);
        }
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
    fn the_current_model_is_marked_in_the_list() {
        let models = ["small", "large"].map(str::to_owned);
        assert_eq!(
            describe_models(&models, "large"),
            "  small\n● large\n/model <name> switches to one"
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
            Transcript::new().render(&event)
        };
        assert_eq!(
            joined(&needs_input(Outcome::Finished)),
            "● session 13 in /p needs input: it finished\n"
        );
        assert_eq!(
            needs_input(Outcome::Failed("x".into()))[1..],
            [
                Piece::new(Tone::Error, "✗"),
                Piece::new(
                    Tone::Answer,
                    " session 13 in /p needs input: it failed: x\n"
                ),
            ]
        );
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
            ending: None,
            took: None,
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
