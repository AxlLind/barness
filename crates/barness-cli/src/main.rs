mod input;
mod transcript;
mod tui;

use std::error::Error;
use std::io::{IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use barness_core::agent::Agent;
use barness_core::config::Config;
use barness_core::model::ModelClient;
use barness_core::runner::{self, AgentHandle, Command, Outcome, SessionUpdate, Update};
use barness_core::sandbox::{Sandbox, find_project};
use barness_core::session::Session;
use barness_core::tools::Tools;
use crossterm::style::Stylize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use transcript::{Piece, Tone, Transcript};

const USAGE: &str = "usage: barness [--continue] [prompt]";
const AGENT_GONE: &str = "the agent stopped unexpectedly";

struct Options {
    resume: bool,
    prompt: String,
}

fn parse(arguments: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut resume = false;
    let mut words = Vec::new();
    for argument in arguments {
        match argument.as_str() {
            "--continue" if words.is_empty() => resume = true,
            flag if flag.starts_with('-') && words.is_empty() => return Err(USAGE.into()),
            _ => words.push(argument),
        }
    }
    Ok(Options {
        resume,
        prompt: words.join(" "),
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
    let options = parse(std::env::args().skip(1))?;
    let interactive = options.prompt.is_empty();
    if interactive && !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err(USAGE.into());
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let mut config = Config::load(&home)?;
    let model = ModelClient::new(config.model)?;
    let database = home.join(".local/share/barness/barness.db");
    let start = std::env::current_dir()?.canonicalize()?;
    let project = find_project(&start, &home.canonicalize()?);
    let tools = Tools::new(Sandbox::new(&project, &home, config.sandbox)?);
    let instructions = tools.project_instructions(&start)?;
    if start != project {
        config.system_prompt.push_str(&format!(
            "\n\nThe user started you in {}, which is inside the project.\n",
            start.display()
        ));
    }
    let session = if options.resume {
        Session::resume_latest(&database, tools.project())?
            .ok_or("there is no session to continue in this directory")?
    } else {
        Session::create(&database, tools.project(), None)?
    };
    eprintln!("session {}", session.id());
    let history = session.recent_prompts()?;
    let agent = Agent::new(model, tools, session, config.system_prompt, instructions);

    let (sender, mut updates) = unbounded_channel();
    let agent = runner::start(agent, sender);

    if interactive {
        tui::converse(&agent, updates, history).await?;
        Ok(true)
    } else {
        run_once(&agent, &mut updates, options.prompt).await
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

    fn parsed(arguments: &[&str]) -> Result<Options, String> {
        parse(arguments.iter().map(ToString::to_string))
    }

    #[test]
    fn flags_are_only_read_before_the_prompt() {
        let options = parsed(&["--continue", "explain", "--continue"]).unwrap();
        assert!(options.resume);
        assert_eq!(options.prompt, "explain --continue");
        assert!(parsed(&["--unknown"]).is_err());
    }

    #[test]
    fn only_a_bare_quit_or_exit_leaves() {
        assert!(is_exit_command("quit"));
        assert!(is_exit_command(" exit "));
        assert!(!is_exit_command("exit code 1 means what?"));
    }
}
