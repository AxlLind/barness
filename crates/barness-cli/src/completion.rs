use std::path::{Path, PathBuf};

use barness_server::{BackgroundCommand, Client, ListedSession, Skill};
use ignore::WalkBuilder;

use crate::transcript::{describe_background_command, describe_state, printable, prompt_preview};

const MAX_FILES: usize = 50_000;
const MAX_SUGGESTIONS: usize = 50;
pub const COMMANDS: [(&str, &str); 7] = [
    ("/copy", "copy the last answer"),
    ("/model", "switch to another model, or list them"),
    ("/new", "start a new session"),
    ("/resume", "open an earlier session"),
    ("/sessions", "list the sessions of this project"),
    ("/skill", "use a skill, or list them"),
    ("/stop", "list background commands, or stop one"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub text: String,
    pub note: String,
}

#[derive(Debug, PartialEq)]
enum Query<'a> {
    Command(&'a str),
    Session(&'a str),
    BackgroundCommand(&'a str),
    Skill(&'a str),
    Model(&'a str),
    File(&'a str),
}

impl<'a> Query<'a> {
    fn parse(typed: &'a str) -> Option<Self> {
        if let Some(number) = typed.strip_prefix("/resume ") {
            return Some(Self::Session(number.trim_start()));
        }
        if let Some(number) = typed.strip_prefix("/stop ") {
            return Some(Self::BackgroundCommand(number.trim_start()));
        }
        if let Some(name) = typed.strip_prefix("/skill ")
            && !name.contains(char::is_whitespace)
        {
            return Some(Self::Skill(name));
        }
        if let Some(name) = typed.strip_prefix("/model ") {
            return Some(Self::Model(name.trim_start()));
        }
        let word = last_word(typed);
        if word.starts_with('/') && word.len() == typed.len() {
            return Some(Self::Command(word));
        }
        word.strip_prefix('@').map(Self::File)
    }
}

pub fn last_word(typed: &str) -> &str {
    typed.rsplit(char::is_whitespace).next().unwrap_or_default()
}

pub struct Completer<'a> {
    client: &'a Client,
    project: PathBuf,
    files: Option<Vec<String>>,
    sessions: Option<Vec<ListedSession>>,
    skills: Option<Vec<Skill>>,
    models: Option<Vec<String>>,
}

impl<'a> Completer<'a> {
    pub fn new(client: &'a Client, project: PathBuf) -> Self {
        Self {
            client,
            project,
            files: None,
            sessions: None,
            skills: None,
            models: None,
        }
    }

    pub async fn suggest(
        &mut self,
        typed: &str,
        commands: &[BackgroundCommand],
    ) -> Vec<Suggestion> {
        let query = Query::parse(typed);
        if !matches!(query, Some(Query::File(_))) {
            self.files = None;
        }
        if !matches!(query, Some(Query::Session(_))) {
            self.sessions = None;
        }
        if !matches!(query, Some(Query::Skill(_))) {
            self.skills = None;
        }
        if !matches!(query, Some(Query::Model(_))) {
            self.models = None;
        }
        match query {
            None => Vec::new(),
            Some(Query::Command(typed)) => matching_commands(typed),
            Some(Query::BackgroundCommand(typed)) => matching_background_commands(commands, typed),
            Some(Query::Session(typed)) => {
                if self.sessions.is_none() {
                    self.sessions = self.client.sessions().await.ok();
                }
                matching_sessions(self.sessions.as_deref().unwrap_or_default(), typed)
            }
            Some(Query::Skill(typed)) => {
                if self.skills.is_none() {
                    let project = self.client.project().await.ok();
                    self.skills = project.map(|project| project.found.skills);
                }
                matching_skills(self.skills.as_deref().unwrap_or_default(), typed)
            }
            Some(Query::Model(typed)) => {
                if self.models.is_none() {
                    let project = self.client.project().await.ok();
                    self.models = project.map(|project| project.models);
                }
                matching_models(self.models.as_deref().unwrap_or_default(), typed)
            }
            Some(Query::File(typed)) => {
                let files = self.files.get_or_insert_with(|| list_files(&self.project));
                matching_files(files, typed)
            }
        }
    }
}

fn matching_commands(typed: &str) -> Vec<Suggestion> {
    COMMANDS
        .iter()
        .filter(|(command, _)| command.starts_with(typed))
        .map(|&(command, note)| Suggestion {
            text: command.into(),
            note: note.into(),
        })
        .collect()
}

fn matching_background_commands(commands: &[BackgroundCommand], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    commands
        .iter()
        .filter(|command| {
            command.number.to_string().starts_with(&typed)
                || command.script.to_lowercase().contains(&typed)
        })
        .take(MAX_SUGGESTIONS)
        .map(|command| Suggestion {
            text: command.number.to_string(),
            note: describe_background_command(command),
        })
        .collect()
}

fn matching_skills(skills: &[Skill], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    skills
        .iter()
        .filter(|skill| skill.name.to_lowercase().contains(&typed))
        .take(MAX_SUGGESTIONS)
        .map(|skill| Suggestion {
            text: printable(&skill.name),
            note: printable(&prompt_preview(&skill.description)),
        })
        .collect()
}

fn matching_models(models: &[String], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    models
        .iter()
        .filter(|model| model.to_lowercase().contains(&typed))
        .take(MAX_SUGGESTIONS)
        .map(|model| Suggestion {
            text: printable(model),
            note: String::new(),
        })
        .collect()
}

fn matching_sessions(sessions: &[ListedSession], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    sessions
        .iter()
        .filter(|session| {
            session.summary.id.to_string().starts_with(&typed)
                || session.summary.first_prompt.to_lowercase().contains(&typed)
        })
        .take(MAX_SUGGESTIONS)
        .map(|session| Suggestion {
            text: session.summary.id.to_string(),
            note: format!(
                "{:<11}  {}",
                describe_state(session),
                prompt_preview(&session.summary.first_prompt)
            ),
        })
        .collect()
}

fn list_files(project: &Path) -> Vec<String> {
    WalkBuilder::new(project)
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let path = entry.path().strip_prefix(project).ok()?.to_str()?;
            (!path.contains(char::is_control)).then(|| path.to_owned())
        })
        .take(MAX_FILES)
        .collect()
}

fn matching_files(files: &[String], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    let mut ranked: Vec<(usize, usize, &String)> = files
        .iter()
        .filter_map(|file| {
            let path = file.to_lowercase();
            let name = path.rsplit('/').next().unwrap_or_default();
            let rank = [
                name.starts_with(&typed),
                name.contains(&typed),
                path.contains(&typed),
            ]
            .iter()
            .position(|&matches| matches)?;
            Some((rank, file.len(), file))
        })
        .collect();
    ranked.sort_unstable();
    ranked
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, _, file)| Suggestion {
            text: file.clone(),
            note: String::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use barness_server::SessionSummary;
    use std::fs;
    use std::time::SystemTime;

    fn texts(suggestions: &[Suggestion]) -> Vec<&str> {
        suggestions
            .iter()
            .map(|suggestion| suggestion.text.as_str())
            .collect()
    }

    #[test]
    fn commands_complete_only_at_the_start_and_files_anywhere() {
        for (typed, expected) in [
            ("/", Some(Query::Command("/"))),
            ("/re", Some(Query::Command("/re"))),
            ("/resume 1", Some(Query::Session("1"))),
            ("/stop 2", Some(Query::BackgroundCommand("2"))),
            ("/stop", Some(Query::Command("/stop"))),
            ("/skill re", Some(Query::Skill("re"))),
            ("/skill review @src", Some(Query::File("src"))),
            ("/model", Some(Query::Command("/model"))),
            ("/model la", Some(Query::Model("la"))),
            ("look in /etc", None),
            ("check @src/pa", Some(Query::File("src/pa"))),
            ("@", Some(Query::File(""))),
            ("me@example.com", None),
            ("plain", None),
            ("", None),
        ] {
            assert_eq!(Query::parse(typed), expected, "{typed}");
        }
        assert_eq!(texts(&matching_commands("/se")), ["/sessions"]);
    }

    #[test]
    fn sessions_match_by_number_or_prompt() {
        let sessions =
            [(21, "Fix the parser"), (12, "explain\nthis")].map(|(id, prompt)| ListedSession {
                commands: 0,
                is_waiting: false,
                summary: SessionSummary {
                    id,
                    project: "/p".into(),
                    last_outcome: None,
                    last_used: SystemTime::UNIX_EPOCH,
                    first_prompt: prompt.into(),
                },
                is_working: true,
            });
        assert_eq!(texts(&matching_sessions(&sessions, "")), ["21", "12"]);
        assert_eq!(texts(&matching_sessions(&sessions, "1")), ["12"]);
        assert_eq!(texts(&matching_sessions(&sessions, "PARSER")), ["21"]);
        assert_eq!(
            matching_sessions(&sessions, "12")[0].note,
            "working      explain this"
        );
    }

    #[test]
    fn models_match_by_any_part_of_their_name() {
        let models = ["local-small", "Hosted-Large"].map(str::to_owned);
        assert_eq!(
            texts(&matching_models(&models, "")),
            ["local-small", "Hosted-Large"]
        );
        assert_eq!(texts(&matching_models(&models, "large")), ["Hosted-Large"]);
    }

    #[test]
    fn background_commands_match_by_number_or_script() {
        let commands = [(2, "npm run dev", false), (12, "cargo\ntest", true)].map(
            |(number, script, is_awaited)| BackgroundCommand {
                number,
                script: script.into(),
                is_awaited,
                ending: None,
                took: None,
            },
        );
        assert_eq!(
            texts(&matching_background_commands(&commands, "")),
            ["2", "12"]
        );
        assert_eq!(texts(&matching_background_commands(&commands, "1")), ["12"]);
        assert_eq!(
            texts(&matching_background_commands(&commands, "DEV")),
            ["2"]
        );
        assert_eq!(
            matching_background_commands(&commands, "12")[0].note,
            "cargo test  · the agent waits for it"
        );
    }

    #[test]
    fn files_matching_by_name_come_first() {
        let files = ["parser/a.rs", "src/my_parser.rs", "src/parser.rs", "b.rs"];
        let files = files.map(str::to_owned);
        assert_eq!(
            texts(&matching_files(&files, "Pars")),
            ["src/parser.rs", "src/my_parser.rs", "parser/a.rs"]
        );
    }

    #[test]
    fn ignored_files_are_not_listed() {
        let root = tempfile::tempdir().unwrap();
        for folder in [".git", "target", ".github"] {
            fs::create_dir(root.path().join(folder)).unwrap();
        }
        for file in [".git/config", "target/out", ".github/ci.yml", "a.rs"] {
            fs::write(root.path().join(file), "").unwrap();
        }
        fs::write(root.path().join(".gitignore"), "target\n").unwrap();
        let mut files = list_files(root.path());
        files.sort();
        assert_eq!(files, [".github/ci.yml", ".gitignore", "a.rs"]);
    }
}
