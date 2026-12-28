use crate::mode::NeedsInput;
use crate::model::Message;
use crate::session::Outcome;

const SUMMARY_PROMPT: &str = include_str!("summary_prompt.md");
const MIN_SHOWN_BYTES: usize = 200;

fn describe(needs_input: &NeedsInput) -> String {
    let outcome = match &needs_input.outcome {
        Outcome::Finished => "finished".into(),
        Outcome::Failed(problem) => format!("failed: {problem}"),
        Outcome::Cancelled => "stopped".into(),
    };
    let NeedsInput {
        session, project, ..
    } = needs_input;
    format!(
        "session {session} in {} needs input: {outcome}",
        project.display()
    )
}

pub(crate) fn size(message: &Message) -> usize {
    match message {
        Message::System { content }
        | Message::User { content }
        | Message::Tool { content, .. }
        | Message::Report { content, .. }
        | Message::CommandEnded { content, .. } => content.len(),
        Message::ModeChanged { mode } => mode.note().len(),
        Message::SessionNeedsInput(needs_input) => describe(needs_input).len(),
        Message::SkillChosen { name, file } => name.len() + file.as_ref().map_or(0, String::len),
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let calls: usize = tool_calls
                .iter()
                .map(|call| call.function.name.len() + call.function.unvalidated_arguments.len())
                .sum();
            content.len() + calls
        }
    }
}

pub(crate) fn first_kept(messages: &[Message], start: usize, max_kept_bytes: usize) -> usize {
    let mut kept_bytes = 0;
    let mut first = None;
    for (index, message) in messages.iter().enumerate().skip(start).rev() {
        kept_bytes += size(message);
        if matches!(message, Message::Tool { .. }) {
            continue;
        }
        if first.is_some() && kept_bytes > max_kept_bytes {
            break;
        }
        first = Some(index);
    }
    first.unwrap_or(start)
}

pub(crate) fn summary_request(messages: &[Message], max_bytes: usize) -> Vec<Message> {
    let mut limit = usize::MAX;
    let transcript = loop {
        let transcript = transcript(messages, limit);
        if transcript.len() <= max_bytes || limit <= MIN_SHOWN_BYTES {
            break shorten(&transcript, max_bytes);
        }
        limit = limit.min(transcript.len()) / 2;
    };
    vec![
        Message::system(SUMMARY_PROMPT),
        Message::user(format!(
            "<transcript>\n{transcript}</transcript>\n\nWrite the handover note."
        )),
    ]
}

fn transcript(messages: &[Message], limit: usize) -> String {
    let mut transcript = String::new();
    let mut add = |speaker: &str, text: &str, limit: usize| {
        if !text.is_empty() {
            transcript.push_str(&format!("[{speaker}]\n{}\n\n", shorten(text, limit)));
        }
    };
    for message in messages {
        match message {
            Message::System { .. } | Message::ModeChanged { .. } => {}
            Message::User { content } => add("user", content, usize::MAX),
            Message::SkillChosen { name, file } => {
                let file = file.as_deref().unwrap_or("not found");
                add(&format!("the user chose the skill {name}"), file, limit);
            }
            Message::Tool { content, .. } => add("tool result", content, limit),
            Message::SessionNeedsInput(needs_input) => {
                add("barness", &describe(needs_input), limit)
            }
            Message::Report {
                session, content, ..
            } => {
                add(&format!("report from subagent {session}"), content, limit);
            }
            Message::CommandEnded {
                command, content, ..
            } => {
                add(
                    &format!("background command {command} ended"),
                    content,
                    limit,
                );
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                add("agent", content, limit);
                for call in tool_calls {
                    add(
                        &format!("agent calls {}", call.function.name),
                        &call.function.unvalidated_arguments,
                        limit,
                    );
                }
            }
        }
    }
    transcript
}

pub(crate) fn shorten(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let head = &text[..text.floor_char_boundary(max_bytes / 2)];
    let tail = &text[text.ceil_char_boundary(text.len() - max_bytes / 2)..];
    let omitted = text.len() - head.len() - tail.len();
    format!("{head}\n[{omitted} bytes omitted]\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FunctionCall, ToolCall};

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                unvalidated_arguments: "{}".into(),
            },
        }
    }

    fn step(id: &str, output: &str) -> [Message; 2] {
        [
            Message::Assistant {
                content: String::new(),
                reasoning: Some("private".into()),
                tool_calls: vec![call(id)],
            },
            Message::tool_result(&call(id), &crate::tools::success(output.into())),
        ]
    }

    fn history() -> Vec<Message> {
        let mut messages = vec![Message::system("system"), Message::user("goal")];
        for id in ["a", "b", "c"] {
            messages.extend(step(id, &id.repeat(1000)));
        }
        messages
    }

    #[test]
    fn keeps_recent_steps_without_separating_results_from_their_calls() {
        for (budget, expected) in [(10, 6), (1100, 6), (2100, 4), (3100, 1), (100_000, 1)] {
            assert_eq!(first_kept(&history(), 1, budget), expected, "{budget}");
        }
        assert_eq!(first_kept(&history(), 6, 10), 6);
    }

    #[test]
    fn the_summary_request_fits_and_mentions_every_step() {
        let messages = history();
        let full = summary_request(&messages, 100_000);
        let [Message::System { .. }, Message::User { content }] = full.as_slice() else {
            panic!("unexpected request {full:?}");
        };
        assert!(content.contains(&"b".repeat(1000)));
        assert!(content.contains("[user]\ngoal"));
        assert!(!content.contains("private"));

        let small = summary_request(&messages, 1500);
        assert!(size(&small[1]) < 1700);
        for id in ["a", "b", "c"] {
            let Message::User { content } = &small[1] else {
                panic!("unexpected request {small:?}");
            };
            assert!(content.contains(&id.repeat(50)));
        }
    }

    #[test]
    fn user_messages_and_earlier_notes_are_not_shortened_to_fit() {
        let note = format!("{}KEY-FACT{}", "x".repeat(400), "x".repeat(400));
        let mut messages = history();
        messages[1] = Message::user(&note);
        let request = summary_request(&messages, 2500);
        assert!(matches!(&request[1], Message::User { content }
            if content.contains(&note) && content.len() < 2700));
    }

    #[test]
    fn shortening_respects_character_boundaries() {
        let text = "å🦀".repeat(100);
        for limit in 0..40 {
            assert!(shorten(&text, limit).contains("bytes omitted"));
        }
        assert_eq!(shorten("short", 5), "short");
    }
}
