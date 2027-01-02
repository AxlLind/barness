use barness_server::{Choice, Question};
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};

use crate::theme;
use crate::transcript::printable;
use crate::wrap::wrapped;

const MARGIN: usize = 2;
const INDENT: usize = 4;
const LABEL_GAP: usize = 2;
const MIN_DESCRIPTION_WIDTH: usize = 20;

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

    pub fn question(&self) -> &str {
        self.current()
            .map_or("", |question| question.question.as_str())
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

    pub fn hint(&self) -> &'static str {
        match self.current() {
            Some(question) if question.options.is_empty() => "type your answer",
            _ => "or type your own answer",
        }
    }

    pub fn lines(&self, width: u16, color: Color) -> Vec<Line<'static>> {
        let Some(current) = self.current() else {
            return Vec::new();
        };
        let width = usize::from(width);
        let mut lines = vec![Line::default()];
        if self.questions.len() > 1 {
            let count = self.questions.len();
            let number = self.answers.len() + 1;
            lines.push(format!("    question {number} of {count}").dim().into());
        }
        let question = printable(&current.question);
        let rows = question
            .lines()
            .flat_map(|line| wrapped(line, width.saturating_sub(INDENT + MARGIN)));
        lines.extend(rows.enumerate().map(|(index, row)| {
            let start = if index == 0 { "  ? " } else { "    " };
            Line::from(vec![start.fg(color), row.into()]).bold()
        }));
        if !current.options.is_empty() {
            lines.push(Line::default());
        }
        let labels = current.options.iter();
        let label_width = labels
            .map(|choice| INDENT + Span::raw(printable(&choice.label)).width() + LABEL_GAP)
            .max()
            .unwrap_or_default();
        for (index, choice) in current.options.iter().enumerate() {
            let rows = choice_rows(choice, label_width, width);
            if index != self.highlighted {
                lines.extend(rows);
                continue;
            }
            lines.extend(rows.into_iter().enumerate().map(|(index, mut row)| {
                if index == 0 {
                    row.spans[0] = "  ❯ ".fg(color).bold();
                }
                let free = width.saturating_sub(row.width());
                row.push_span(" ".repeat(free));
                row.bg(theme::BAND)
            }));
        }
        lines
    }
}

fn choice_rows(choice: &Choice, label_width: usize, width: usize) -> Vec<Line<'static>> {
    let one_line = |text: &str| printable(text).replace('\n', " ");
    let indented = |row: String| vec![" ".repeat(INDENT).into(), Span::raw(row)];
    let width = width.saturating_sub(MARGIN);
    let beside_label = width.saturating_sub(label_width);
    let label = one_line(&choice.label);
    let description = one_line(&choice.description);
    if beside_label < MIN_DESCRIPTION_WIDTH {
        let width = width.saturating_sub(INDENT);
        let label = wrapped(&label, width).into_iter().map(indented);
        let description = wrapped(&description, width).into_iter();
        let description = description.filter(|row| !row.is_empty()).map(indented);
        return label
            .map(Line::from)
            .chain(description.map(|row| Line::from(row).dim()))
            .collect();
    }
    let rows = wrapped(&description, beside_label).into_iter().enumerate();
    rows.map(|(index, row)| {
        let mut line = match index {
            0 => Line::from(indented(label.clone())),
            _ => Line::default(),
        };
        line.push_span(" ".repeat(label_width.saturating_sub(line.width())));
        line.push_span(row.dim());
        line
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn shown(form: &Form, width: u16) -> Vec<String> {
        let lines = form.lines(width, theme::PLAN);
        let lines = lines.iter().map(Line::to_string);
        lines.map(|line| line.trim_end().to_owned()).collect()
    }

    #[test]
    fn descriptions_stand_beside_their_choices_or_below_them_when_it_is_narrow() {
        let mut only = question("What should undo bring back?", &["Files", "Everything"]);
        only.options[0].description = "the conversation stays as it is".into();
        let mut form = Form::new(vec![only]);
        form.highlight_next();
        assert_eq!(
            shown(&form, 60),
            [
                "",
                "  ? What should undo bring back?",
                "",
                "    Files       the conversation stays as it is",
                "  ❯ Everything",
            ]
        );
        assert_eq!(
            shown(&form, 30),
            [
                "",
                "  ? What should undo bring",
                "    back?",
                "",
                "    Files",
                "    the conversation stays",
                "    as it is",
                "  ❯ Everything",
            ]
        );
    }

    #[test]
    fn only_the_highlighted_choice_stands_on_a_band() {
        let form = Form::new(vec![question("Which?", &["a", "b"])]);
        let lines = form.lines(30, theme::PLAN);
        let banded: Vec<bool> = lines
            .iter()
            .map(|line| line.style.bg == Some(theme::BAND))
            .collect();
        assert_eq!(banded, [false, false, false, true, false]);
        assert_eq!(lines[3].width(), 30);
    }

    #[test]
    fn each_question_is_answered_with_a_choice_or_typed_text() {
        let mut form = Form::new(vec![question("Which?", &["a", "b"]), question("Why?", &[])]);
        form.highlight_next();
        form.highlight_next();
        assert_eq!(form.choose(""), None);
        assert!(shown(&form, 60)[1].contains("question 2 of 2"));
        assert_eq!(form.choose(""), None);
        assert_eq!(
            form.choose(" because "),
            Some(vec!["b".into(), "because".into()])
        );
    }
}
