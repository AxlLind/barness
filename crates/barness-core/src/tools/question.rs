use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;

use crate::model::ToolSpec;

pub const NAME: &str = "question";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub question: String,
    pub options: Vec<Choice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub label: String,
    pub description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub questions: Vec<Question>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum AskError {
    #[error("nobody is watching this session; ask in your answer instead")]
    Unattended,
    #[error("a question is already open; ask all your questions in one call")]
    AlreadyAsking,
    #[error("there are no questions to ask")]
    Empty,
}

pub fn tool_spec() -> ToolSpec {
    let choice = json!({
        "type": "object",
        "properties": {
            "label": { "type": "string", "description": "The choice in 1 to 5 words." },
            "description": { "type": "string", "description": "What choosing it means." },
        },
        "required": ["label", "description"],
        "additionalProperties": false,
    });
    let question = json!({
        "type": "object",
        "properties": {
            "question": { "type": "string" },
            "options": { "type": "array", "items": choice },
        },
        "required": ["question", "options"],
        "additionalProperties": false,
    });
    ToolSpec {
        name: NAME.into(),
        description: "Ask the user questions and wait for the answers, to clarify what they \
                      want or to let them decide between approaches. The user picks one of \
                      the options or writes their own answer. Ask every question you have \
                      in one call. Put a recommended option first and add (recommended) to \
                      its label."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": { "questions": { "type": "array", "items": question } },
            "required": ["questions"],
            "additionalProperties": false,
        }),
    }
}

pub fn answered(questions: &[Question], answers: &[String]) -> String {
    let lines: Vec<String> = questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let answer = answers.get(index).map_or("no answer", String::as_str);
            format!("{}\n→ {answer}", question.question)
        })
        .collect();
    lines.join("\n\n")
}

#[derive(Default)]
struct Desk {
    is_attended: bool,
    open: Option<oneshot::Sender<Vec<String>>>,
}

#[derive(Clone, Default)]
pub struct Asker {
    desk: Arc<Mutex<Desk>>,
}

impl Asker {
    pub fn ask(&self, questions: &[Question]) -> Result<oneshot::Receiver<Vec<String>>, AskError> {
        if questions.is_empty() {
            return Err(AskError::Empty);
        }
        let mut desk = self.desk.lock().unwrap_or_else(PoisonError::into_inner);
        if !desk.is_attended {
            return Err(AskError::Unattended);
        }
        if desk.open.as_ref().is_some_and(|open| !open.is_closed()) {
            return Err(AskError::AlreadyAsking);
        }
        let (answer, answered) = oneshot::channel();
        desk.open = Some(answer);
        Ok(answered)
    }

    pub fn answer(&self, answers: Vec<String>) -> bool {
        let mut desk = self.desk.lock().unwrap_or_else(PoisonError::into_inner);
        desk.open
            .take()
            .is_some_and(|open| open.send(answers).is_ok())
    }

    pub fn attend(&self, is_attended: bool) -> bool {
        let mut desk = self.desk.lock().unwrap_or_else(PoisonError::into_inner);
        desk.is_attended = is_attended;
        !is_attended && desk.open.take().is_some_and(|open| !open.is_closed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(text: &str) -> Question {
        Question {
            question: text.into(),
            options: vec![Choice {
                label: "yes".into(),
                description: "go ahead".into(),
            }],
        }
    }

    #[tokio::test]
    async fn only_an_attended_session_can_ask_one_question_at_a_time() {
        let asker = Asker::default();
        let questions = [question("go?")];
        assert_eq!(asker.ask(&questions).err(), Some(AskError::Unattended));
        asker.attend(true);
        assert_eq!(asker.ask(&[]).err(), Some(AskError::Empty));
        let answered = asker.ask(&questions).unwrap();
        assert_eq!(asker.ask(&questions).err(), Some(AskError::AlreadyAsking));
        assert!(asker.answer(vec!["yes".into()]));
        assert_eq!(answered.await.unwrap(), ["yes"]);
        assert!(!asker.answer(vec!["late".into()]));

        let abandoned = asker.ask(&questions).unwrap();
        drop(abandoned);
        let open = asker.ask(&questions).unwrap();
        assert!(asker.attend(false));
        assert!(open.await.is_err());
        assert!(!asker.attend(false));
    }

    #[test]
    fn answers_follow_their_questions() {
        let questions = [question("go?"), question("now?")];
        assert_eq!(
            answered(&questions, &["yes".into()]),
            "go?\n→ yes\n\nnow?\n→ no answer"
        );
    }
}
