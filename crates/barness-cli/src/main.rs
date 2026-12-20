mod completion;
mod input;
mod markdown;
mod page;
mod spinner;
mod subagents;
mod table;
mod transcript;
mod tui;

use std::error::Error;
use std::io::{self, IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use barness_server::Client;
use clap::builder::styling::Ansi256Color;
use clap::{Parser, Subcommand};

use page::BANNER;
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
    Sessions,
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
    let client = Client::new(runtime, std::env::current_dir()?)?;
    let session = match arguments.action {
        Some(Action::Sessions) => {
            let sessions = describe_sessions(&client.sessions().await?);
            return Ok(writeln!(stdout(), "{sessions}")?);
        }
        Some(Action::Resume { number }) => Some(match number {
            Some(number) => number,
            None => latest_session(&client).await?,
        }),
        _ => None,
    };
    if !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err("a conversation needs a terminal".into());
    }
    let conversation = match session {
        Some(number) => Some(client.resume(number).await?),
        None => None,
    };
    tui::converse(&client, conversation).await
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
            ("sessions", Some(Action::Sessions)),
            ("resume", Some(Action::Resume { number: None })),
            ("resume 12", Some(Action::Resume { number: Some(12) })),
        ] {
            assert_eq!(parsed(line).unwrap(), expected, "{line}");
        }
        for line in ["fix it", "resume the work", "resume 12 more", "sessions 3"] {
            assert!(parsed(line).is_err(), "{line}");
        }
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
