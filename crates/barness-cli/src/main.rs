mod completion;
mod conversation;
mod input;
mod markdown;
mod transcript;
mod tui;

use std::error::Error;
use std::io::{IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use barness_core::config::Config;
use barness_core::model::ModelClient;
use barness_core::runner::{AgentHandle, Command, Outcome, SessionUpdate, Update};
use barness_core::sandbox::{Sandbox, find_project};
use barness_core::tools::Tools;
use crossterm::style::Stylize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::UnboundedReceiver;

use conversation::{Choice, Conversations};
use transcript::{Piece, Tone, Transcript, describe_sessions};

const USAGE: &str = "\
usage:
  barness                            start a new session
  barness run <prompt>               answer one prompt and exit
  barness resume [number]            open the latest session, or a specific one
  barness resume <number> <prompt>   answer one prompt in that session and exit
  barness sessions                   list the sessions of this project";
const AGENT_GONE: &str = "the agent stopped unexpectedly";

#[derive(Debug, PartialEq)]
enum Request {
    ListSessions,
    Converse { session: Choice, prompt: String },
}

fn parse(arguments: &[String]) -> Result<Request, &'static str> {
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let (session, prompt) = match words.as_slice() {
        ["sessions"] => return Ok(Request::ListSessions),
        [] => (Choice::New, Vec::new()),
        ["run", prompt @ ..] if !prompt.is_empty() => (Choice::New, prompt.to_vec()),
        ["resume"] => (Choice::Latest, Vec::new()),
        ["resume", number, prompt @ ..] => {
            let number = number.parse().map_err(|_| USAGE)?;
            (Choice::Number(number), prompt.to_vec())
        }
        _ => return Err(USAGE),
    };
    Ok(Request::Converse {
        session,
        prompt: prompt.join(" "),
    })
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

fn print_plain(pieces: Vec<Piece>, with_colors: bool) {
    for Piece { tone, text } in pieces {
        if !with_colors {
            print!("{text}");
            continue;
        }
        match tone {
            Tone::Prompt | Tone::Answer => print!("{text}"),
            Tone::Thinking | Tone::Output => print!("{}", text.dim()),
            Tone::Call => print!("{}", text.cyan()),
            Tone::Error | Tone::Removed => print!("{}", text.red()),
            Tone::Added => print!("{}", text.green()),
        }
    }
    let _ = stdout().flush();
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
            Update::Progress(event) => print_plain(transcript.render(&event), with_colors),
            Update::Stopped { outcome, .. } => {
                print_plain(transcript.finish(), with_colors);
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
    let request = parse(&std::env::args().skip(1).collect::<Vec<_>>())?;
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

    let (session, prompt) = match request {
        Request::ListSessions => {
            println!("{}", describe_sessions(&conversations.list()?));
            return Ok(true);
        }
        Request::Converse { session, prompt } => (session, prompt),
    };
    let interactive = prompt.is_empty();
    if interactive && !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err(USAGE.into());
    }
    let mut conversation = conversations.open(session)?;
    if interactive {
        tui::converse(&conversations, conversation).await?;
        Ok(true)
    } else {
        eprintln!("session {}", conversation.agent.session());
        run_once(&conversation.agent, &mut conversation.updates, prompt).await
    }
}

#[tokio::main]
async fn main() {
    let succeeded = run().await.unwrap_or_else(|error| {
        eprintln!("{error}");
        false
    });
    std::process::exit(i32::from(!succeeded))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Request, &'static str> {
        parse(
            &line
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn subcommands_choose_the_session_and_prompt() {
        for (line, session, prompt) in [
            ("", Choice::New, ""),
            ("run resume the work", Choice::New, "resume the work"),
            ("resume", Choice::Latest, ""),
            ("resume 12", Choice::Number(12), ""),
            ("resume 12 fix it", Choice::Number(12), "fix it"),
        ] {
            let prompt = prompt.into();
            assert_eq!(parsed(line), Ok(Request::Converse { session, prompt }));
        }
        assert_eq!(parsed("sessions"), Ok(Request::ListSessions));
        for line in ["fix it", "run", "resume the work", "sessions 3", "--help"] {
            assert_eq!(parsed(line), Err(USAGE));
        }
    }

    #[test]
    fn only_a_bare_quit_or_exit_leaves() {
        assert!(is_exit_command("quit"));
        assert!(is_exit_command(" exit "));
        assert!(!is_exit_command("exit code 1 means what?"));
    }
}
