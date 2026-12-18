mod completion;
mod conversation;
mod input;
mod markdown;
mod transcript;
mod tui;

use std::error::Error;
use std::io::{self, IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use barness_core::config::Config;
use barness_core::model::ModelClient;
use barness_core::runner::{AgentHandle, Command, Outcome, SessionUpdate, Update};
use barness_core::sandbox::{Sandbox, find_project};
use barness_core::tools::Tools;
use clap::{Parser, Subcommand};
use crossterm::style::Stylize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::UnboundedReceiver;

use conversation::{Choice, Conversations};
use transcript::{Piece, Tone, Transcript, describe_sessions};

const AGENT_GONE: &str = "the agent stopped unexpectedly";

#[derive(Parser)]
#[command(
    version,
    about = "An agent for coding and security research",
    after_help = "Without a command, barness starts a new session."
)]
struct Arguments {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, PartialEq, Subcommand)]
enum Action {
    #[command(about = "Answer one prompt and exit")]
    Run {
        #[arg(required = true, trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    #[command(about = "Open an earlier session, or answer one prompt in it and exit")]
    Resume {
        #[arg(help = "The session to open [default: the latest]")]
        number: Option<i64>,
        #[arg(trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    #[command(about = "List the sessions of this project")]
    Sessions,
}

fn is_exit_command(line: &str) -> bool {
    matches!(line.trim(), "quit" | "exit")
}

fn problem(outcome: Outcome) -> Option<String> {
    match outcome {
        Outcome::Finished => None,
        Outcome::ResponseTooLong => Some("stopped: the response was cut off".into()),
        Outcome::Cancelled => Some("cancelled".into()),
        Outcome::Failed(error) => Some(format!("error: {error}")),
    }
}

fn print_plain(pieces: Vec<Piece>, with_colors: bool) -> io::Result<()> {
    let mut output = stdout().lock();
    for Piece { tone, text } in pieces {
        if !with_colors {
            write!(output, "{text}")?;
            continue;
        }
        match tone {
            Tone::Prompt | Tone::Answer => write!(output, "{text}")?,
            Tone::Thinking | Tone::Output => write!(output, "{}", text.dim())?,
            Tone::Call => write!(output, "{}", text.cyan())?,
            Tone::Error | Tone::Removed => write!(output, "{}", text.red())?,
            Tone::Added => write!(output, "{}", text.green())?,
        }
    }
    output.flush()
}

async fn run_once(
    agent: &AgentHandle,
    updates: &mut UnboundedReceiver<SessionUpdate>,
    prompt: String,
) -> Result<bool, Box<dyn Error>> {
    let with_colors = stdout().is_terminal();
    let mut transcript = Transcript::new();
    let mut interrupts = signal(SignalKind::interrupt())?;
    agent.send(Command::Message(prompt));
    loop {
        let update = tokio::select! {
            update = updates.recv() => update.ok_or(AGENT_GONE)?.update,
            _ = interrupts.recv() => {
                agent.send(Command::Cancel);
                continue;
            }
        };
        match update {
            Update::Started(_) => {}
            Update::Progress(event) => print_plain(transcript.render(&event), with_colors)?,
            Update::Stopped { outcome, .. } => {
                print_plain(transcript.finish(), with_colors)?;
                let problem = problem(outcome);
                if let Some(problem) = &problem {
                    eprintln!("{problem}");
                }
                return Ok(problem.is_none());
            }
        }
    }
}

async fn run() -> Result<bool, Box<dyn Error>> {
    let arguments = Arguments::parse();
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let mut config = Config::load(&home)?;
    let start = std::env::current_dir()?.canonicalize()?;
    let project = find_project(&start, &home.canonicalize()?);
    if start != project {
        config.system_prompt.push_str(&format!(
            "\n\nThe user started you in {}, which is inside the project.\n",
            start.display()
        ));
    }
    let conversations = Conversations {
        database: home.join(".local/share/barness/barness.db"),
        start,
        model: ModelClient::new(config.model)?,
        tools: Tools::new(Sandbox::new(&project, &home, config.sandbox)?),
        system_prompt: config.system_prompt,
    };

    let (session, prompt) = match arguments.action {
        None => (Choice::New, Vec::new()),
        Some(Action::Run { prompt }) => (Choice::New, prompt),
        Some(Action::Resume { number, prompt }) => {
            (number.map_or(Choice::Latest, Choice::Number), prompt)
        }
        Some(Action::Sessions) => {
            writeln!(stdout(), "{}", describe_sessions(&conversations.list()?))?;
            return Ok(true);
        }
    };
    let interactive = prompt.is_empty();
    if interactive && !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err(
            "a conversation needs a terminal; to answer one prompt, use barness run".into(),
        );
    }
    let mut conversation = conversations.open(session)?;
    if interactive {
        tui::converse(&conversations, conversation).await?;
        Ok(true)
    } else {
        eprintln!("session {}", conversation.agent.session());
        run_once(
            &conversation.agent,
            &mut conversation.updates,
            prompt.join(" "),
        )
        .await
    }
}

fn is_closed_pipe(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

#[tokio::main]
async fn main() {
    let succeeded = run().await.unwrap_or_else(|error| {
        if !is_closed_pipe(error.as_ref()) {
            eprintln!("{error}");
        }
        false
    });
    std::process::exit(i32::from(!succeeded))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Option<Action>, clap::Error> {
        let words = std::iter::once("barness").chain(line.split_whitespace());
        Arguments::try_parse_from(words).map(|arguments| arguments.action)
    }

    #[test]
    fn subcommands_choose_the_session_and_prompt() {
        let words = |text: &str| text.split_whitespace().map(str::to_owned).collect();
        let resume = |number, prompt| {
            Some(Action::Resume {
                number,
                prompt: words(prompt),
            })
        };
        for (line, expected) in [
            ("", None),
            ("sessions", Some(Action::Sessions)),
            (
                "run explain ls -la",
                Some(Action::Run {
                    prompt: words("explain ls -la"),
                }),
            ),
            ("resume", resume(None, "")),
            ("resume 12", resume(Some(12), "")),
            ("resume 12 fix --this", resume(Some(12), "fix --this")),
        ] {
            assert_eq!(parsed(line).unwrap(), expected, "{line}");
        }
        for line in ["fix it", "run", "resume the work", "sessions 3"] {
            assert!(parsed(line).is_err(), "{line}");
        }
    }

    #[test]
    fn only_a_bare_quit_or_exit_leaves() {
        assert!(is_exit_command("quit"));
        assert!(is_exit_command(" exit "));
        assert!(!is_exit_command("exit code 1 means what?"));
    }
}
