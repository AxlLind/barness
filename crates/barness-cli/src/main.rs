mod input;
mod transcript;
mod tui;

use std::error::Error;
use std::io::{IsTerminal, Write, stdin, stdout};
use std::path::PathBuf;

use barness_core::agent::{Agent, AgentError, StopReason};
use barness_core::model::ModelClient;
use barness_core::sandbox::Sandbox;
use barness_core::session::Session;
use barness_core::tools::Tools;
use crossterm::style::Stylize;
use tokio::signal::ctrl_c;

use transcript::{Piece, Tone, Transcript};

const USAGE: &str = "usage: barness [--continue] [prompt]";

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

fn problem(result: Option<Result<StopReason, AgentError>>) -> Option<String> {
    match result {
        Some(Ok(StopReason::Finished)) => None,
        Some(Ok(StopReason::ResponseTooLong)) => Some("stopped: the response was cut off".into()),
        Some(Err(error)) => Some(format!("error: {error}")),
        None => Some("cancelled".into()),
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

async fn run_once(agent: &mut Agent<ModelClient>, prompt: &str) -> bool {
    let with_colors = stdout().is_terminal();
    let mut transcript = Transcript::new();
    let result = tokio::select! {
        result = agent.send(
            prompt,
            |event| print_plain(transcript.render(&event), with_colors),
            || None,
        ) => Some(result),
        _ = ctrl_c() => None,
    };
    print_plain(transcript.finish(), with_colors);
    match problem(result) {
        Some(problem) => {
            eprintln!("{problem}");
            false
        }
        None => true,
    }
}

async fn run() -> Result<bool, Box<dyn Error>> {
    let options = parse(std::env::args().skip(1))?;
    let interactive = options.prompt.is_empty();
    if interactive && !(stdin().is_terminal() && stdout().is_terminal()) {
        return Err(USAGE.into());
    }
    let setting = |name, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    let temperature = match std::env::var("BARNESS_TEMPERATURE") {
        Ok(value) => Some(
            value
                .parse()
                .map_err(|_| "BARNESS_TEMPERATURE is not a number")?,
        ),
        Err(_) => None,
    };
    let model = ModelClient::new(
        setting("BARNESS_BASE_URL", "http://127.0.0.1:8000/v1"),
        setting("BARNESS_MODEL", "qwen3.5-4b"),
    )?
    .with_temperature(temperature);
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let database = home.join(".local/share/barness/barness.db");
    let tools = Tools::new(Sandbox::new(&std::env::current_dir()?, &home)?);
    let session = if options.resume {
        Session::resume_latest(&database, tools.project())?
            .ok_or("there is no session to continue in this directory")?
    } else {
        Session::create(&database, tools.project())?
    };
    eprintln!("session {}", session.id());
    let history = session.recent_prompts()?;
    let mut agent = Agent::new(model, tools, session);

    if interactive {
        tui::converse(&mut agent, history).await?;
        Ok(true)
    } else {
        Ok(run_once(&mut agent, &options.prompt).await)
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
