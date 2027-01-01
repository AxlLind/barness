use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};

use crate::theme;

const FENCE: &str = "```";
const MAX_HEADING_LEVEL: usize = 6;

#[derive(Default, Clone)]
pub struct Markdown {
    is_in_code: bool,
}

impl Markdown {
    pub fn is_in_code(&self) -> bool {
        self.is_in_code
    }

    pub fn leave_code(&mut self) {
        self.is_in_code = false;
    }

    pub fn style(&mut self, text: &str) -> Line<'static> {
        if text.trim_start().starts_with(FENCE) {
            self.is_in_code = !self.is_in_code;
            return Line::from(text.to_owned().dim());
        }
        if self.is_in_code {
            return Line::from(Span::styled(text.to_owned(), code()));
        }
        if let Some(heading) = heading(text) {
            let mut spans = Vec::new();
            inline(heading, &mut spans);
            let spans = spans.into_iter().map(|span| span.bold().underlined());
            return Line::from_iter(spans);
        }
        let content = text.trim_start();
        let indent = &text[..text.len() - content.len()];
        let mut spans = Vec::new();
        let content = match content.strip_prefix("- ").or(content.strip_prefix("* ")) {
            Some(item) => {
                spans.push(Span::raw(format!("{indent}• ")));
                item
            }
            None => text,
        };
        inline(content, &mut spans);
        Line::from(spans)
    }
}

pub fn code() -> Style {
    Style::default().fg(theme::ACCENT)
}

fn heading(text: &str) -> Option<&str> {
    let title = text.trim_start_matches('#');
    let level = text.len() - title.len();
    (1..=MAX_HEADING_LEVEL)
        .contains(&level)
        .then(|| title.strip_prefix(' '))?
}

fn inline(text: &str, spans: &mut Vec<Span<'static>>) {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(next) = rest.chars().next() {
        let styled = [("`", code()), ("**", Style::default().bold())]
            .into_iter()
            .find_map(|(marker, style)| {
                let (inside, after) = rest.strip_prefix(marker)?.split_once(marker)?;
                let is_tight = !inside.is_empty() && inside.trim() == inside;
                is_tight.then(|| (Span::styled(inside.to_owned(), style), after))
            });
        match styled {
            Some((span, after)) => {
                if !plain.is_empty() {
                    spans.push(Span::raw(std::mem::take(&mut plain)));
                }
                spans.push(span);
                rest = after;
            }
            None => {
                plain.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    if !plain.is_empty() {
        spans.push(Span::raw(plain));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled(text: &str) -> Vec<(String, Style)> {
        Markdown::default()
            .style(text)
            .spans
            .into_iter()
            .map(|span| (span.content.into_owned(), span.style))
            .collect()
    }

    #[test]
    fn bold_code_lists_and_headings_are_styled() {
        let plain = Style::default();
        assert_eq!(
            styled("  - run `a **b**` **now** å"),
            [
                ("  • ".into(), plain),
                ("run ".into(), plain),
                ("a **b**".into(), code()),
                (" ".into(), plain),
                ("now".into(), plain.bold()),
                (" å".into(), plain),
            ]
        );
        let title = plain.bold().underlined();
        assert_eq!(
            styled("### 1. **Singly** `Node`"),
            [
                ("1. ".into(), title),
                ("Singly".into(), title),
                (" ".into(), title),
                ("Node".into(), title.fg(theme::ACCENT)),
            ]
        );
    }

    #[test]
    fn unmatched_markers_and_operators_stay_as_written() {
        for text in ["a ** b ** c", "one ` two", "#include <x>", "**", "``", "-x"] {
            assert_eq!(styled(text), [(text.to_owned(), Style::default())]);
        }
    }

    #[test]
    fn code_blocks_are_left_unchanged() {
        let mut markdown = Markdown::default();
        markdown.style("```rust");
        let line = markdown.style("- **not** a list");
        assert_eq!(line.spans[0].content, "- **not** a list");
        assert_eq!(line.spans[0].style, code());
        markdown.style("```");
        assert_eq!(markdown.style("- item").spans[0].content, "• ");
    }
}
