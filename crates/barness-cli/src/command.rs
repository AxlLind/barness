#[derive(Debug, PartialEq)]
pub enum SessionCommand {
    Copy,
    List,
    New,
    ListCommands,
    Stop(u64),
    Resume(i64),
    ListSkills,
    UseSkill(String),
    ListModels,
    UseModel(String),
    Leave,
}

impl SessionCommand {
    pub fn parse(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["/sessions" | "/resume"] => Some(Self::List),
            ["/copy"] => Some(Self::Copy),
            ["/new"] => Some(Self::New),
            ["/skill"] => Some(Self::ListSkills),
            ["/skill", name, ..] => Some(Self::UseSkill((*name).into())),
            ["/model"] => Some(Self::ListModels),
            ["/model", name] => Some(Self::UseModel((*name).into())),
            ["/stop"] => Some(Self::ListCommands),
            ["/stop", number] => Some(Self::Stop(number.parse().ok()?)),
            ["/resume", number] => Some(Self::Resume(number.parse().ok()?)),
            ["quit" | "exit"] => Some(Self::Leave),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_commands_are_not_sent_to_the_model() {
        for (typed, expected) in [
            (" /sessions ", SessionCommand::List),
            ("/resume 12", SessionCommand::Resume(12)),
            (
                "/skill review the parser",
                SessionCommand::UseSkill("review".into()),
            ),
            ("/skill", SessionCommand::ListSkills),
            ("/stop", SessionCommand::ListCommands),
            ("/stop 3", SessionCommand::Stop(3)),
            ("/model", SessionCommand::ListModels),
            ("/model large", SessionCommand::UseModel("large".into())),
            (" exit ", SessionCommand::Leave),
        ] {
            assert_eq!(SessionCommand::parse(typed), Some(expected));
        }
        for prompt in [
            "/etc/passwd",
            "/model the data first",
            "/new idea: use threads",
            "/resume it",
            "/stop it",
            "new",
            "exit code 1 means what?",
        ] {
            assert_eq!(SessionCommand::parse(prompt), None);
        }
    }
}
