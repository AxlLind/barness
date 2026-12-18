use std::error::Error;
use std::io::{Write, stdout};
use std::path::PathBuf;

use barness_core::agent::{Agent, Event, StopReason};
use barness_core::model::{Delta, ModelClient};
use barness_core::sandbox::Sandbox;
use barness_core::session::Session;
use barness_core::tools::Tools;
use tokio::io::{AsyncBufReadExt, BufReader, stdin};
use tokio::signal::ctrl_c;

const USAGE: &str = "usage: barness [--continue] [prompt]";
const MAX_SHOWN_TOOL_LINES: usize = 12;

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

fn printable(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn shortened(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let hidden = lines.len().saturating_sub(MAX_SHOWN_TOOL_LINES);
    if hidden == 0 {
        return lines.join("\n");
    }
    let half = MAX_SHOWN_TOOL_LINES / 2;
    format!(
        "{}\n... {hidden} more lines ...\n{}",
        lines[..half].join("\n"),
        lines[lines.len() - half..].join("\n")
    )
}

fn render(event: Event) {
    match event {
        Event::Delta(Delta::Text(text)) => print!("{}", printable(&text)),
        Event::Delta(Delta::Reasoning(text)) => print!("\x1b[2m{}\x1b[0m", printable(&text)),
        Event::ToolStarted { name, arguments } => println!(
            "\n\x1b[36m> {} {}\x1b[0m",
            printable(&name),
            printable(&arguments)
        ),
        Event::ToolFinished(output) => {
            let color = if output.is_error { 31 } else { 32 };
            let content = shortened(&printable(&output.content));
            println!("\x1b[{color}m{content}\x1b[0m");
        }
    }
    let _ = stdout().flush();
}

async fn send(agent: &mut Agent<ModelClient>, prompt: &str) -> bool {
    let result = tokio::select! {
        result = agent.send(prompt, render) => Some(result),
        _ = ctrl_c() => None,
    };
    println!();
    match result {
        Some(Ok(StopReason::Finished)) => return true,
        Some(Ok(StopReason::ResponseTooLong)) => eprintln!("stopped: the response was cut off"),
        Some(Ok(StopReason::TooManyModelCalls)) => eprintln!("stopped: too many steps"),
        Some(Err(error)) => eprintln!("error: {error}"),
        None => eprintln!("cancelled"),
    }
    false
}

async fn converse(agent: &mut Agent<ModelClient>) -> Result<(), Box<dyn Error>> {
    let mut lines = BufReader::new(stdin()).lines();
    loop {
        print!("\n\x1b[1mbarness>\x1b[0m ");
        stdout().flush()?;
        let line = tokio::select! {
            line = lines.next_line() => line?,
            _ = ctrl_c() => None,
        };
        match line {
            Some(prompt) if prompt.trim().is_empty() => {}
            Some(prompt) if is_exit_command(&prompt) => return Ok(()),
            Some(prompt) => {
                send(agent, &prompt).await;
            }
            None => return Ok(()),
        }
    }
}

async fn run() -> Result<bool, Box<dyn Error>> {
    let options = parse(std::env::args().skip(1))?;
    let setting = |name, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    let model = ModelClient::new(
        setting("BARNESS_BASE_URL", "http://127.0.0.1:8000/v1"),
        setting("BARNESS_MODEL", "qwen3.5-4b"),
    )?;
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
    let mut agent = Agent::new(model, tools, session);

    if options.prompt.is_empty() {
        converse(&mut agent).await?;
        Ok(true)
    } else {
        Ok(send(&mut agent, &options.prompt).await)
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

    #[test]
    fn terminal_escape_sequences_are_removed() {
        assert_eq!(printable("a\x1b[2J\x07\n\tå"), "a[2J\n\tå");
    }

    #[test]
    fn long_tool_output_is_shortened_in_the_middle() {
        let text: Vec<String> = (1..=100).map(|line| line.to_string()).collect();
        let shown = shortened(&text.join("\n"));
        assert!(shown.starts_with("1\n"));
        assert!(shown.ends_with("\n100"));
        assert!(shown.contains("88 more lines"));
    }
}
