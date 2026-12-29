use barness_server::{Delta, Event};

#[derive(Default)]
pub struct LastAnswer {
    pub text: String,
    pub is_finished: bool,
}

impl LastAnswer {
    pub fn follow(&mut self, event: &Event) {
        match event {
            Event::Delta(Delta::Text(text)) => {
                if self.is_finished && !text.trim().is_empty() {
                    *self = Self::default();
                }
                if !self.is_finished {
                    self.text.push_str(text);
                }
            }
            Event::Delta(Delta::Reasoning(_))
            | Event::ContextUsed(_)
            | Event::CommandsRunning { .. }
            | Event::OutputChanged { .. }
            | Event::SubagentStarted { .. } => {}
            _ => self.is_finished = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_last_answer_starts_again_after_a_tool_call_retry_or_prompt() {
        let text = |text: &str| Event::Delta(Delta::Text(text.into()));
        let call = || Event::ToolStarted {
            id: "a".into(),
            at: None,
            name: "shell".into(),
            arguments: "{}".into(),
        };
        let mut answer = LastAnswer::default();
        for event in [
            text("Let me look."),
            call(),
            text("All go"),
            Event::Retrying {
                problem: "connection lost".into(),
                delay: Duration::ZERO,
            },
            text("\n"),
            text("All "),
            text("good."),
        ] {
            answer.follow(&event);
        }
        assert_eq!(answer.text, "All good.");
        answer.follow(&Event::UserMessage("more".into()));
        answer.follow(&text("\n"));
        answer.follow(&call());
        assert_eq!(answer.text, "All good.");
    }
}
