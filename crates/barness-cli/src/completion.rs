use std::path::Path;

use barness_core::session::SessionSummary;
use ignore::WalkBuilder;

use crate::conversation::Conversations;
use crate::transcript::printable;

const MAX_FILES: usize = 50_000;
const MAX_SUGGESTIONS: usize = 50;
pub const COMMANDS: [(&str, &str); 3] = [
    ("/new", "start a new session"),
    ("/resume", "open an earlier session"),
    ("/sessions", "list the sessions of this project"),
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
    File(&'a str),
}

impl<'a> Query<'a> {
    fn parse(typed: &'a str) -> Option<Self> {
        if let Some(number) = typed.strip_prefix("/resume ") {
            return Some(Self::Session(number.trim_start()));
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
    conversations: &'a Conversations,
    files: Option<Vec<String>>,
}

impl<'a> Completer<'a> {
    pub fn new(conversations: &'a Conversations) -> Self {
        Self {
            conversations,
            files: None,
        }
    }

    pub fn suggest(&mut self, typed: &str) -> Vec<Suggestion> {
        let query = Query::parse(typed);
        if !matches!(query, Some(Query::File(_))) {
            self.files = None;
        }
        match query {
            None => Vec::new(),
            Some(Query::Command(typed)) => matching_commands(typed),
            Some(Query::Session(typed)) => {
                matching_sessions(&self.conversations.list().unwrap_or_default(), typed)
            }
            Some(Query::File(typed)) => {
                let project = self.conversations.tools.project();
                let files = self.files.get_or_insert_with(|| list_files(project));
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

fn matching_sessions(sessions: &[SessionSummary], typed: &str) -> Vec<Suggestion> {
    let typed = typed.to_lowercase();
    sessions
        .iter()
        .filter(|session| {
            session.id.to_string().starts_with(&typed)
                || session.first_prompt.to_lowercase().contains(&typed)
        })
        .take(MAX_SUGGESTIONS)
        .map(|session| Suggestion {
            text: session.id.to_string(),
            note: printable(&session.first_prompt).replace(['\n', '\t'], " "),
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
            ("look in /etc", None),
            ("check @src/pa", Some(Query::File("src/pa"))),
            ("@", Some(Query::File(""))),
            ("me@example.com", None),
            ("plain", None),
            ("", None),
        ] {
            assert_eq!(Query::parse(typed), expected, "{typed}");
        }
        assert_eq!(texts(&matching_commands("/s")), ["/sessions"]);
    }

    #[test]
    fn sessions_match_by_number_or_prompt() {
        let sessions =
            [(21, "Fix the parser"), (12, "explain\nthis")].map(|(id, prompt)| SessionSummary {
                id,
                last_used: SystemTime::UNIX_EPOCH,
                first_prompt: prompt.into(),
            });
        assert_eq!(texts(&matching_sessions(&sessions, "")), ["21", "12"]);
        assert_eq!(texts(&matching_sessions(&sessions, "1")), ["12"]);
        assert_eq!(texts(&matching_sessions(&sessions, "PARSER")), ["21"]);
        assert_eq!(matching_sessions(&sessions, "12")[0].note, "explain this");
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
