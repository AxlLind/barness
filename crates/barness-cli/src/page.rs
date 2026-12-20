use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Wrap,
};

use crate::markdown::Markdown;
use crate::table::{self, is_table_row};
use crate::transcript::{Piece, Tone, style};

const TAB: &str = "    ";
pub const BANNER: [(&str, u8); 2] = [
    ("█▄▄ ▄▀█ █▀█ █▄ █ █▀▀ █▀ █▀", 45),
    ("█▄█ █▀█ █▀▄ █ ▀█ ██▄ ▄█ ▄█", 63),
];

enum Entry {
    Line(Line<'static>),
    Table(String),
}

impl Entry {
    fn paragraph(&self, width: u16) -> Paragraph<'_> {
        let text = match self {
            Self::Line(line) => line.clone().into(),
            Self::Table(source) => table::render(source, width),
        };
        Paragraph::new(text).wrap(Wrap { trim: false })
    }

    fn height(&self, width: u16) -> usize {
        self.paragraph(width).line_count(width).max(1)
    }
}

#[derive(Default)]
pub struct Page {
    entries: Vec<Entry>,
    heights: Vec<usize>,
    unfinished: Line<'static>,
    markdown: Markdown,
    width: u16,
    last_top: usize,
    scrolled_to: Option<usize>,
}

impl Page {
    pub fn with_banner() -> Self {
        let colored = BANNER.map(|(row, color)| Line::styled(row, Color::Indexed(color)));
        let blank = || std::iter::once(Line::default());
        Self {
            entries: blank()
                .chain(colored)
                .chain(blank())
                .map(Entry::Line)
                .collect(),
            ..Self::default()
        }
    }

    pub fn print(&mut self, pieces: Vec<Piece>) {
        for Piece { tone, text } in pieces {
            for (index, part) in text.replace('\t', TAB).split('\n').enumerate() {
                if index > 0 {
                    self.finish_line();
                }
                append(&mut self.unfinished, part, style(tone));
            }
        }
    }

    pub fn print_above_unfinished(&mut self, piece: Piece) {
        let unfinished = std::mem::take(&mut self.unfinished);
        let markdown = self.markdown.clone();
        self.print(vec![piece]);
        self.unfinished = unfinished;
        self.markdown = markdown;
    }

    pub fn scroll(&mut self, rows: isize) {
        let from = self.scrolled_to.unwrap_or(self.last_top);
        let to = from.saturating_add_signed(rows);
        self.scrolled_to = (to < self.last_top).then_some(to);
    }

    pub fn scroll_to_end(&mut self) {
        self.scrolled_to = None;
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let [mut free, bar] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        self.fit(free.width);
        let unfinished = self.preview_unfinished();
        let unfinished_height = unfinished.as_ref().map(|entry| entry.height(self.width));
        let total = self.heights.iter().chain(&unfinished_height).sum::<usize>();
        self.last_top = total.saturating_sub(free.height.into());
        self.scrolled_to = self.scrolled_to.filter(|top| *top < self.last_top);
        let top = self.scrolled_to.unwrap_or(self.last_top);

        let mut hidden = top;
        let entries = self.entries.iter().chain(&unfinished);
        for (entry, height) in entries.zip(self.heights.iter().chain(&unfinished_height)) {
            if hidden >= *height {
                hidden -= height;
                continue;
            }
            let shown =
                u16::try_from(height - hidden).map_or(free.height, |rows| rows.min(free.height));
            let [entry_area, rest] =
                Layout::vertical([Constraint::Length(shown), Constraint::Fill(1)]).areas(free);
            let skipped = u16::try_from(hidden).unwrap_or(u16::MAX);
            let paragraph = entry.paragraph(self.width).scroll((skipped, 0));
            frame.render_widget(paragraph, entry_area);
            hidden = 0;
            free = rest;
            if free.is_empty() {
                break;
            }
        }

        if self.last_top > 0 {
            let mut position = ScrollbarState::new(self.last_top + 1).position(top);
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .style(Style::default().dim())
                .render(bar, frame.buffer_mut(), &mut position);
        }
    }

    fn fit(&mut self, width: u16) {
        if width != self.width {
            let first_shown = self.scrolled_to.map(|row| self.entry_at(row));
            self.width = width;
            self.heights.clear();
            self.measure_new_entries();
            self.scrolled_to = first_shown.map(|entry| self.heights[..entry].iter().sum());
        }
        self.measure_new_entries();
    }

    fn measure_new_entries(&mut self) {
        let new = self.entries[self.heights.len()..].iter();
        self.heights
            .extend(new.map(|entry| entry.height(self.width)));
    }

    fn entry_at(&self, row: usize) -> usize {
        let mut end = 0;
        self.heights
            .iter()
            .take_while(|height| {
                end += **height;
                end <= row
            })
            .count()
    }

    fn finish_line(&mut self) {
        let line = std::mem::take(&mut self.unfinished);
        let Some(row) = self.table_row(&line) else {
            let line = styled(&mut self.markdown, line);
            self.entries.push(Entry::Line(line));
            return;
        };
        if let Some(Entry::Table(source)) = self.entries.last_mut() {
            source.push('\n');
            source.push_str(&row);
            self.heights.truncate(self.entries.len() - 1);
        } else {
            self.entries.push(Entry::Table(row));
        }
    }

    fn preview_unfinished(&self) -> Option<Entry> {
        if self.unfinished.spans.is_empty() || self.table_row(&self.unfinished).is_some() {
            return None;
        }
        let line = styled(&mut self.markdown.clone(), self.unfinished.clone());
        Some(Entry::Line(line))
    }

    fn table_row(&self, line: &Line<'static>) -> Option<String> {
        let text = answer_text(line)?;
        (!self.markdown.is_in_code() && is_table_row(text)).then(|| text.to_owned())
    }
}

fn styled(markdown: &mut Markdown, line: Line<'static>) -> Line<'static> {
    if let Some(text) = answer_text(&line) {
        return markdown.style(text);
    }
    if !line.spans.is_empty() {
        markdown.leave_code();
    }
    line
}

fn answer_text<'a>(line: &'a Line<'static>) -> Option<&'a str> {
    match line.spans.as_slice() {
        [answer] if answer.style == style(Tone::Answer) => Some(&answer.content),
        _ => None,
    }
}

fn append(line: &mut Line<'static>, text: &str, style: Style) {
    match line.spans.last_mut() {
        _ if text.is_empty() => {}
        Some(last) if last.style == style => last.content.to_mut().push_str(text),
        _ => line.spans.push(Span::styled(text.to_owned(), style)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn print(page: &mut Page, text: &str) {
        page.print(vec![Piece::new(Tone::Answer, text)]);
    }

    fn shown(page: &mut Page, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width + 1, height)).unwrap();
        terminal
            .draw(|frame| page.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    fn numbered(count: usize) -> Page {
        let mut page = Page::default();
        for number in 1..=count {
            print(&mut page, &format!("line {number}\n"));
        }
        page
    }

    #[test]
    fn the_end_is_shown_until_scrolled_up_and_again_after_returning() {
        let mut page = numbered(9);
        assert_eq!(shown(&mut page, 20, 2), ["line 8", "line 9"]);
        page.scroll(-3);
        assert_eq!(shown(&mut page, 20, 2), ["line 5", "line 6"]);
        print(&mut page, "line 10\nline 11");
        assert_eq!(shown(&mut page, 20, 2), ["line 5", "line 6"]);
        page.scroll(isize::MIN);
        assert_eq!(shown(&mut page, 20, 2), ["line 1", "line 2"]);
        page.scroll(isize::MAX);
        print(&mut page, "\nline 12");
        assert_eq!(shown(&mut page, 20, 2), ["line 11", "line 12"]);
    }

    #[test]
    fn new_output_is_followed_when_growing_taller_reveals_the_end() {
        let mut page = numbered(9);
        shown(&mut page, 20, 2);
        page.scroll(-1);
        assert_eq!(shown(&mut page, 20, 2), ["line 7", "line 8"]);
        shown(&mut page, 20, 4);
        print(&mut page, "line 10\n");
        assert_eq!(shown(&mut page, 20, 2), ["line 9", "line 10"]);
    }

    #[test]
    fn every_row_of_a_wrapped_line_can_be_reached() {
        let mut page = Page::default();
        print(&mut page, "a1 a2 a3 a4 a5");
        assert_eq!(shown(&mut page, 5, 1), ["a5"]);
        page.scroll(-1);
        assert_eq!(shown(&mut page, 5, 1), ["a3 a4"]);
        page.scroll(-1);
        assert_eq!(shown(&mut page, 5, 1), ["a1 a2"]);
    }

    #[test]
    fn resizing_wraps_again_and_stays_at_the_same_line() {
        let mut page = Page::default();
        for name in ["a", "b", "c", "d"] {
            print(&mut page, &format!("{name}1 {name}2\n"));
        }
        shown(&mut page, 5, 1);
        page.scroll(-1);
        assert_eq!(shown(&mut page, 5, 1), ["c1 c2"]);
        assert_eq!(shown(&mut page, 2, 2), ["c1", "c2"]);
        assert_eq!(shown(&mut page, 5, 1), ["c1 c2"]);
    }

    #[test]
    fn markdown_is_styled_while_the_line_is_written() {
        let mut page = Page::default();
        print(&mut page, "- run **this**");
        assert_eq!(shown(&mut page, 20, 1), ["• run this"]);
        print(&mut page, " now\n");
        assert_eq!(shown(&mut page, 20, 1), ["• run this now"]);
    }

    #[test]
    fn tables_grow_by_whole_rows_and_can_be_scrolled() {
        let mut page = Page::default();
        print(&mut page, "| a | b |\n|---|---|\n| long | 1 |\n| x");
        let rows = shown(&mut page, 20, 5);
        assert!(
            rows[3].contains("long") && rows[4].starts_with('└'),
            "{rows:?}"
        );
        print(&mut page, " | 2 |\nafter");
        let rows = shown(&mut page, 20, 4);
        assert!(
            rows[0].contains("long") && rows[1].contains('x'),
            "{rows:?}"
        );
        assert_eq!(rows[3], "after");
        page.scroll(isize::MIN);
        assert!(shown(&mut page, 20, 4)[0].starts_with('┌'));
    }

    #[test]
    fn notes_do_not_break_the_line_being_written() {
        let mut page = Page::default();
        print(&mut page, "```\n- one");
        page.print_above_unfinished(Piece::new(Tone::Output, "note\n"));
        print(&mut page, " two\n- three");
        assert_eq!(
            shown(&mut page, 20, 4),
            ["```", "note", "- one two", "- three"]
        );
    }

    #[test]
    fn code_blocks_keep_their_pipes() {
        let mut page = Page::default();
        print(&mut page, "```\n| a |\n|---|\n```\n");
        assert_eq!(shown(&mut page, 20, 4), ["```", "| a |", "|---|", "```"]);
    }
}
