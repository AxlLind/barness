use ratatui::style::Style;
use ratatui::text::Text;
use tui_markdown::{Options, StyleSheet, from_str_with_options};

use crate::markdown::code;

const TOP_LEFT_CORNER: char = '┌';

#[derive(Clone)]
struct TableStyle;

impl StyleSheet for TableStyle {
    fn code(&self) -> Style {
        code()
    }

    fn table_header(&self) -> Style {
        Style::default().bold()
    }

    fn table_border(&self) -> Style {
        Style::default().dim()
    }
}

pub fn is_table_row(text: &str) -> bool {
    text.trim_start().starts_with('|')
}

pub fn render(source: &str, width: u16) -> Text<'_> {
    let table = from_str_with_options(source, &Options::new(TableStyle).table_width(width));
    if table.to_string().starts_with(TOP_LEFT_CORNER) {
        table
    } else {
        Text::from(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_aligned_and_wrapped_to_the_width() {
        let table = "| Op | Time |\n|---|---:|\n| `push` one value | O(1) |";
        let rendered = render(table, 20).to_string();
        let rows: Vec<&str> = rendered.lines().collect();
        assert!(
            rows.iter()
                .all(|row| row.chars().count() == rows[0].chars().count())
        );
        assert!(rows[0].chars().count() <= 20, "{rendered}");
        for word in ["push", "one", "value", "O(1)"] {
            assert!(rendered.contains(word), "{rendered}");
        }
        assert!(!rendered.contains('`'));
    }

    #[test]
    fn rows_that_are_no_table_stay_as_written() {
        for source in ["| just a pipe", "| a |\n| b |"] {
            assert_eq!(render(source, 20).to_string(), source);
        }
    }
}
