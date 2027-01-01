mod completion;
mod control;
mod form;
mod header;
mod input;
mod last_answer;
mod markdown;
mod page;
mod place;
mod spinner;
mod start;
mod status;
mod subagents;
mod table;
mod theme;
mod tool_call;
mod transcript;
mod tui;
mod usage;
mod wrap;

use std::error::Error;
use std::io::{self, IsTerminal, Write, stdin, stdout};
use std::path::{Path, PathBuf};

use barness_server::{Client, Mode};
use clap::builder::styling::Ansi256Color;
use clap::{Parser, Subcommand};

use start::BANNER;
use transcript::describe_sessions;

#[derive(Parser)]
#[command(
    version,
    before_help = colored_banner(),
    about = "An agent for coding and security research",
    after_help = "Without a command, barness starts a new session."
)]
struct Arguments {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, PartialEq, Subcommand)]
enum Action {
    #[command(about = "Open an earlier session")]
    Resume {
        #[arg(help = "The session to open [default: the latest]")]
        number: Option<i64>,
    },
    #[command(about = "List the sessions of this project")]
    Sessions {
        #[arg(long, help = "List the sessions of every project")]
        all: bool,
    },
    #[command(about = "Start a session with a prompt and leave it working")]
    Start {
        #[arg(long, help = "Start it in plan mode")]
        plan: bool,
        #[arg(help = "Start it in this folder")]
        folder: PathBuf,
        prompt: String,
    },
    #[command(about = "Send a prompt to a session of any project")]
    Send { number: i64, prompt: String },
    #[command(about = "Show the state and latest answer of a session")]
    Read { number: i64 },
    #[command(about = "Stop the run of a session")]
    Stop { number: i64 },
    #[command(about = "Open the orchestrator, which drives sessions of every project")]
    Orchestrate {
        #[arg(long, help = "Start a new orchestrator session")]
        new: bool,
    },
    #[command(about = "Run the server that the agents work in; started automatically")]
    Serve,
}

fn colored_banner() -> String {
    BANNER
        .map(|(row, color)| {
            let style = Ansi256Color(color).on_default();
            format!("{style}{row}{style:#}")
        })
        .join("\n")
}

fn is_exit_command(line: &str) -> bool {
    matches!(line.trim(), "quit" | "exit")
}

async fn run() -> Result<(), Box<dyn Error>> {
    let arguments = Arguments::parse();
    let runtime = variable("XDG_RUNTIME_DIR")?;
    if arguments.action == Some(Action::Serve) {
        return Ok(barness_server::serve(&variable("HOME")?, &runtime).await?);
    }
    let home = variable("HOME")?;
    let client = Client::new(runtime, start_folder(arguments.action.as_ref())?)?;
    let action = match arguments.action {
        None => None,
        Some(Action::Serve) => unreachable!("the server was started above"),
        Some(action @ (Action::Resume { .. } | Action::Orchestrate { .. })) => Some(action),
        Some(action) => {
            return Ok(writeln!(
                stdout(),
                "{}",
                control(&client, action, &home).await?
            )?);
        }
    };
    if !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err("a conversation needs a terminal".into());
    }
    let mut orchestrator = None;
    let conversation = match action {
        Some(Action::Resume { number }) => Some(match number {
            Some(number) => client.resume(number).await?,
            None => client.resume(latest_session(&client).await?).await?,
        }),
        Some(Action::Orchestrate { new }) => {
            let conversation = client.orchestrate(new).await?;
            orchestrator = Some(conversation.joined.session);
            Some(conversation)
        }
        _ => None,
    };
    tui::converse(&client, &home, conversation, orchestrator).await
}

async fn control(client: &Client, action: Action, home: &Path) -> Result<String, Box<dyn Error>> {
    match action {
        Action::Sessions { all: false } => Ok(describe_sessions(&client.sessions().await?)),
        Action::Sessions { all: true } => control::all_sessions(client, home).await,
        Action::Start { plan, prompt, .. } => {
            let mode = if plan { Mode::Plan } else { Mode::Build };
            control::start(client, prompt, mode).await
        }
        Action::Send { number, prompt } => control::send(client, number, prompt).await,
        Action::Read { number } => control::read(client, number, home).await,
        Action::Stop { number } => control::stop(client, number).await,
        Action::Resume { .. } | Action::Orchestrate { .. } | Action::Serve => {
            unreachable!("not a control command")
        }
    }
}

fn start_folder(action: Option<&Action>) -> io::Result<PathBuf> {
    match action {
        Some(Action::Start { folder, .. }) => std::path::absolute(folder),
        _ => std::env::current_dir(),
    }
}

fn variable(name: &str) -> Result<PathBuf, String> {
    let value = std::env::var_os(name).ok_or(format!("{name} is not set"))?;
    Ok(value.into())
}

async fn latest_session(client: &Client) -> Result<i64, Box<dyn Error>> {
    let sessions = client.sessions().await?;
    let latest = sessions.first();
    Ok(latest
        .ok_or("there is no session to continue in this project")?
        .summary
        .id)
}

fn is_closed_pipe(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

#[tokio::main]
async fn main() {
    let Err(error) = run().await else {
        return;
    };
    if !is_closed_pipe(error.as_ref()) {
        eprintln!("{error}");
    }
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Option<Action>, clap::Error> {
        let words = std::iter::once("barness").chain(line.split_whitespace());
        Arguments::try_parse_from(words).map(|arguments| arguments.action)
    }

    #[test]
    fn subcommands_choose_the_session() {
        for (line, expected) in [
            ("", None),
            ("sessions", Some(Action::Sessions { all: false })),
            ("sessions --all", Some(Action::Sessions { all: true })),
            (
                "start --plan /p go",
                Some(Action::Start {
                    folder: "/p".into(),
                    plan: true,
                    prompt: "go".into(),
                }),
            ),
            (
                "send 4 more",
                Some(Action::Send {
                    number: 4,
                    prompt: "more".into(),
                }),
            ),
            ("read 4", Some(Action::Read { number: 4 })),
            ("orchestrate", Some(Action::Orchestrate { new: false })),
            ("orchestrate --new", Some(Action::Orchestrate { new: true })),
            ("stop 4", Some(Action::Stop { number: 4 })),
            ("resume", Some(Action::Resume { number: None })),
            ("resume 12", Some(Action::Resume { number: Some(12) })),
        ] {
            assert_eq!(parsed(line).unwrap(), expected, "{line}");
        }
        for line in [
            "fix it",
            "resume the work",
            "resume 12 more",
            "sessions 3",
            "start",
            "start go",
            "send 4",
            "send four more",
            "read",
        ] {
            assert!(parsed(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_relative_start_folder_is_made_absolute_here() {
        let start = parsed("start sub/dir go").unwrap();
        let folder = start_folder(start.as_ref()).unwrap();
        assert_eq!(folder, std::env::current_dir().unwrap().join("sub/dir"));
        assert_eq!(
            start_folder(None).unwrap(),
            std::env::current_dir().unwrap()
        );
    }

    #[test]
    fn help_starts_with_the_banner() {
        let Err(help) = Arguments::try_parse_from(["barness", "--help"]) else {
            panic!("--help did not show the help");
        };
        let help = help.render().to_string();
        let rows: Vec<&str> = help.lines().take(BANNER.len()).collect();
        assert_eq!(rows, BANNER.map(|(row, _)| row));
    }

    #[test]
    fn only_a_bare_quit_or_exit_leaves() {
        assert!(is_exit_command("quit"));
        assert!(is_exit_command(" exit "));
        assert!(!is_exit_command("exit code 1 means what?"));
    }
}
