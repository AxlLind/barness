use barness_server::Question;
use ratatui::style::Stylize;
use ratatui::text::Line;

use crate::transcript::printable;

pub struct Form {
    questions: Vec<Question>,
    answers: Vec<String>,
    highlighted: usize,
}

impl Form {
    pub fn new(questions: Vec<Question>) -> Self {
        Self {
            questions,
            answers: Vec::new(),
            highlighted: 0,
        }
    }

    fn current(&self) -> Option<&Question> {
        self.questions.get(self.answers.len())
    }

    pub fn highlight_previous(&mut self) {
        self.highlighted = self.highlighted.saturating_sub(1);
    }

    pub fn highlight_next(&mut self) {
        let options = self.current().map_or(0, |question| question.options.len());
        self.highlighted = (self.highlighted + 1).min(options.saturating_sub(1));
    }

    pub fn choose(&mut self, typed: &str) -> Option<Vec<String>> {
        let current = self.current()?;
        let answer = match typed.trim() {
            "" => current.options.get(self.highlighted)?.label.clone(),
            typed => typed.into(),
        };
        self.answers.push(answer);
        self.highlighted = 0;
        self.current().is_none().then(|| self.answers.clone())
    }

    pub fn lines(&self) -> Vec<Line<'static>> {
        let Some(current) = self.current() else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        if self.questions.len() > 1 {
            let count = self.questions.len();
            let number = self.answers.len() + 1;
            lines.push(Line::from(format!("question {number} of {count}")).dim());
        }
        lines.extend(
            printable(&current.question)
                .lines()
                .map(|line| Line::from(line.to_owned()).bold()),
        );
        for (index, choice) in current.options.iter().enumerate() {
            let label = format!("{} {}", index + 1, printable(&choice.label));
            let label = match index == self.highlighted {
                true => format!("› {label}").cyan().bold(),
                false => format!("  {label}").into(),
            };
            let description = format!("  {}", printable(&choice.description)).dim();
            lines.push(Line::from(vec![label, description]));
        }
        lines.push(Line::from("  or type your own answer").dim());
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barness_server::Choice;

    fn question(text: &str, labels: &[&str]) -> Question {
        Question {
            question: text.into(),
            options: labels
                .iter()
                .map(|&label| Choice {
                    label: label.into(),
                    description: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn each_question_is_answered_with_a_choice_or_typed_text() {
        let mut form = Form::new(vec![question("Which?", &["a", "b"]), question("Why?", &[])]);
        form.highlight_next();
        form.highlight_next();
        assert_eq!(form.choose(""), None);
        assert!(form.lines()[0].to_string().contains("question 2 of 2"));
        assert_eq!(form.choose(""), None);
        assert_eq!(
            form.choose(" because "),
            Some(vec!["b".into(), "because".into()])
        );
    }
}
