use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use ratatui_textarea::{CursorMove, TextArea};

use crate::completion::{Suggestion, last_word};

#[derive(Debug, PartialEq)]
pub enum Action {
    Submit(String),
    Stop,
    WatchNext,
    SwitchMode,
    Leave,
}

pub struct Input {
    pub area: TextArea<'static>,
    history: Vec<String>,
    shown_entry: usize,
    pub suggestions: Vec<Suggestion>,
    pub highlighted: usize,
    dismissed_at: Option<String>,
}

impl Input {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            area: text_area(""),
            shown_entry: history.len(),
            history,
            suggestions: Vec::new(),
            highlighted: 0,
            dismissed_at: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.area.is_empty()
    }

    pub fn hint(&mut self, hint: &str) {
        self.area.set_placeholder_text(format!(" {hint}"));
        self.area.set_placeholder_style(Style::new().dim());
    }

    pub fn clear(&mut self) {
        self.shown_entry = self.history.len();
        self.area = text_area("");
    }

    pub fn put_back(&mut self, text: &str) {
        let typed = self.area.lines().join("\n");
        self.area = match typed.as_str() {
            "" => text_area(text),
            typed => text_area(&format!("{text}\n{typed}")),
        };
    }

    pub fn typed(&self) -> String {
        let (row, column) = self.position();
        match self.area.lines().get(row) {
            Some(line) => line.chars().take(column).collect(),
            None => String::new(),
        }
    }

    pub fn offer(&mut self, suggestions: Vec<Suggestion>) {
        if self.dismissed_at.as_ref() == Some(&self.typed()) {
            return;
        }
        self.dismissed_at = None;
        if self.suggestions != suggestions {
            self.suggestions = suggestions;
            self.highlighted = 0;
        }
    }

    fn position(&self) -> (usize, usize) {
        let cursor = self.area.cursor();
        (cursor.0, cursor.1)
    }

    fn dismiss_suggestions(&mut self) {
        self.suggestions.clear();
        self.dismissed_at = Some(self.typed());
    }

    fn accept_suggestion(&mut self) {
        let suggestion = self.suggestions.swap_remove(self.highlighted);
        for _ in last_word(&self.typed()).chars() {
            self.area.delete_char();
        }
        self.area.insert_str(suggestion.text + " ");
        self.suggestions.clear();
    }

    pub fn handle(&mut self, event: Event) -> Option<Action> {
        match event {
            Event::Paste(text) => {
                self.area
                    .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
                None
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(key),
            _ => None,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let single_line = self.area.lines().len() == 1;
        let last_suggestion = self.suggestions.len().checked_sub(1);
        match key.code {
            KeyCode::Tab if last_suggestion.is_some() => self.accept_suggestion(),
            KeyCode::Tab if self.is_empty() => return Some(Action::WatchNext),
            KeyCode::BackTab => return Some(Action::SwitchMode),
            KeyCode::Esc if last_suggestion.is_some() => self.dismiss_suggestions(),
            KeyCode::Esc => return Some(Action::Stop),
            KeyCode::Up if last_suggestion.is_some() => {
                self.highlighted = self.highlighted.saturating_sub(1);
            }
            KeyCode::Down if let Some(last) = last_suggestion => {
                self.highlighted = (self.highlighted + 1).min(last);
            }
            KeyCode::Char('c') if control && !self.is_empty() => self.clear(),
            KeyCode::Char('c' | 'd') if control && self.is_empty() => return Some(Action::Leave),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                self.area.insert_newline();
            }
            KeyCode::Enter => {
                let text = self.area.lines().join("\n");
                if !text.trim().is_empty() {
                    self.history.push(text.clone());
                    self.clear();
                    return Some(Action::Submit(text));
                }
            }
            KeyCode::Up if single_line => self.show_entry(self.shown_entry.saturating_sub(1)),
            KeyCode::Down if single_line => self.show_entry(self.shown_entry + 1),
            _ => {
                self.area.input(key);
            }
        }
        None
    }

    fn show_entry(&mut self, entry: usize) {
        self.shown_entry = entry.min(self.history.len());
        self.area = text_area(self.history.get(entry).map_or("", String::as_str));
        self.dismiss_suggestions();
    }
}

fn text_area(text: &str) -> TextArea<'static> {
    let mut area = TextArea::new(text.split('\n').map(str::to_owned).collect());
    area.set_cursor_line_style(Style::default());
    area.move_cursor(CursorMove::Bottom);
    area.move_cursor(CursorMove::End);
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(input: &mut Input, code: KeyCode, modifiers: KeyModifiers) -> Option<Action> {
        input.handle(Event::Key(KeyEvent::new(code, modifiers)))
    }

    fn type_text(input: &mut Input, text: &str) {
        for character in text.chars() {
            press(input, KeyCode::Char(character), KeyModifiers::NONE);
        }
    }

    #[test]
    fn enter_submits_and_clears_unless_the_input_is_empty() {
        let mut input = Input::new(Vec::new());
        assert_eq!(press(&mut input, KeyCode::Enter, KeyModifiers::NONE), None);
        type_text(&mut input, "hi");
        assert_eq!(
            press(&mut input, KeyCode::Enter, KeyModifiers::NONE),
            Some(Action::Submit("hi".into()))
        );
        assert!(input.is_empty());
    }

    #[test]
    fn pasted_and_alt_enter_newlines_do_not_submit() {
        let mut input = Input::new(Vec::new());
        assert_eq!(input.handle(Event::Paste("a\r\nb".into())), None);
        press(&mut input, KeyCode::Enter, KeyModifiers::ALT);
        type_text(&mut input, "c");
        assert_eq!(
            press(&mut input, KeyCode::Enter, KeyModifiers::NONE),
            Some(Action::Submit("a\nb\nc".into()))
        );
    }

    #[test]
    fn text_put_back_goes_before_what_was_typed_since() {
        let mut input = Input::new(Vec::new());
        input.put_back("queued");
        assert_eq!(input.area.lines(), ["queued"]);
        input.clear();
        type_text(&mut input, "typed");
        input.put_back("queued");
        assert_eq!(input.area.lines(), ["queued", "typed"]);
    }

    #[test]
    fn tab_replaces_the_word_with_the_highlighted_suggestion() {
        let suggestion = |text: &str| Suggestion {
            text: text.into(),
            note: String::new(),
        };
        let mut input = Input::new(vec!["old".into()]);
        type_text(&mut input, "see å @pa");
        assert_eq!(input.typed(), "see å @pa");
        input.offer(vec![suggestion("a.rs"), suggestion("b.rs")]);
        press(&mut input, KeyCode::Down, KeyModifiers::NONE);
        press(&mut input, KeyCode::Down, KeyModifiers::NONE);
        press(&mut input, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(input.area.lines(), ["see å b.rs "]);
        press(&mut input, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(input.area.lines(), ["old"]);
        input.offer(vec![suggestion("a.rs")]);
        assert!(input.suggestions.is_empty());
    }

    #[test]
    fn dismissed_suggestions_return_after_typing_more() {
        let offered = vec![Suggestion {
            text: "/new".into(),
            note: String::new(),
        }];
        let mut input = Input::new(Vec::new());
        type_text(&mut input, "/");
        input.offer(offered.clone());
        press(&mut input, KeyCode::Esc, KeyModifiers::NONE);
        input.offer(offered.clone());
        assert!(input.suggestions.is_empty());
        type_text(&mut input, "n");
        input.offer(offered.clone());
        assert_eq!(input.suggestions, offered);
        let sent = press(&mut input, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(sent, Some(Action::Submit("/n".into())));
    }

    #[test]
    fn arrows_walk_through_earlier_prompts() {
        let mut input = Input::new(vec!["one".into(), "two".into()]);
        for (code, expected) in [
            (KeyCode::Up, "two"),
            (KeyCode::Up, "one"),
            (KeyCode::Up, "one"),
            (KeyCode::Down, "two"),
            (KeyCode::Down, ""),
            (KeyCode::Down, ""),
            (KeyCode::Up, "two"),
        ] {
            press(&mut input, code, KeyModifiers::NONE);
            assert_eq!(input.area.lines(), [expected]);
        }
    }

    #[test]
    fn shift_tab_switches_the_mode_and_keeps_the_typed_text() {
        let mut input = Input::new(Vec::new());
        type_text(&mut input, "hi");
        let action = press(&mut input, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(action, Some(Action::SwitchMode));
        assert_eq!(input.typed(), "hi");
    }

    #[test]
    fn control_c_and_d_leave_only_when_the_input_is_empty() {
        let mut input = Input::new(Vec::new());
        for key in ['c', 'd'] {
            let pressed = press(&mut input, KeyCode::Char(key), KeyModifiers::CONTROL);
            assert_eq!(pressed, Some(Action::Leave));
        }
        type_text(&mut input, "x");
        let control_d = press(&mut input, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!((control_d, input.is_empty()), (None, false));
        let control_c = press(&mut input, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!((control_c, input.is_empty()), (None, true));
    }

    #[test]
    fn escape_closes_suggestions_before_it_asks_to_stop() {
        let mut input = Input::new(Vec::new());
        type_text(&mut input, "/");
        input.offer(vec![Suggestion {
            text: "/new".into(),
            note: String::new(),
        }]);
        let mut escape = || press(&mut input, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!([escape(), escape()], [None, Some(Action::Stop)]);
    }
}
