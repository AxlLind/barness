use std::time::SystemTime;

use barness_server::{ContextUsage, Mode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};

use crate::form::Form;
use crate::header;
use crate::input::Input;
use crate::page::Page;
use crate::place::Place;
use crate::start::{self, Start};
use crate::theme;
use crate::transcript::printable;
use crate::usage;

const MAX_INPUT_HEIGHT: u16 = 10;
const MAX_SHOWN_SUGGESTIONS: usize = 10;
const MIN_HEADER_SCREEN_HEIGHT: u16 = 12;
const MIN_TITLE_GAP: usize = 8;
const MIN_BAR_WIDTH: u16 = 80;
const MAX_START_WIDTH: u16 = 72;
const MIN_BANNER_SCREEN_HEIGHT: u16 = 20;

#[derive(Clone, Copy)]
pub struct Choice<'a> {
    pub mode: Mode,
    pub model: &'a str,
}

pub struct View<'a> {
    pub header: Option<(i64, Option<&'a Place>)>,
    pub input: &'a Input,
    pub form: Option<&'a Form>,
    pub choice: Choice<'a>,
    pub status: Line<'static>,
    pub usage: Option<ContextUsage>,
}

pub fn draw(frame: &mut Frame, page: &mut Page, view: View) {
    let View {
        header,
        input,
        form,
        choice,
        status,
        usage,
    } = view;
    let header = header.filter(|_| frame.area().height >= MIN_HEADER_SCREEN_HEIGHT);
    let usage = match usage {
        Some(usage) if frame.area().width >= MIN_BAR_WIDTH => usage::describe_with_bar(usage),
        Some(usage) => usage::describe(usage),
        None => Line::default(),
    };
    let [header_row, separator, page_area, _, input_area, status_row] = Layout::vertical([
        Constraint::Length(header.is_some().into()),
        Constraint::Length(header.is_some().into()),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(input_height(input)),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [status_area, _, usage_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(usage.width() as u16),
    ])
    .areas(status_row.inner(Margin::new(2, 0)));

    if let Some((session, place)) = header {
        let area = header_row.inner(Margin::new(2, 0));
        frame.render_widget(header::describe(session, place, area.width), area);
        let line = "─".repeat(separator.width.into()).fg(theme::LINE);
        frame.render_widget(line, separator);
    }
    page.draw(frame, page_area);
    if !input.suggestions.is_empty() {
        draw_suggestions(frame, input, page_area);
    }
    if let Some(form) = form {
        draw_form(frame, form, theme::mode(choice.mode), page_area);
    }
    draw_input(frame, input, choice, input_area);
    frame.render_widget(status.dim(), status_area);
    frame.render_widget(usage.dim(), usage_area);
}

fn input_height(input: &Input) -> u16 {
    (input.area.lines().len() as u16).clamp(1, MAX_INPUT_HEIGHT) + 2
}

fn draw_input(frame: &mut Frame, input: &Input, choice: Choice, input_area: Rect) {
    let Choice { mode, model } = choice;
    let color = theme::mode(mode);
    let model = Line::from(vec![
        format!(" {} ", printable(model)).dim(),
        "─".fg(theme::LINE),
    ]);
    let has_room =
        mode.name().len() + model.width() + MIN_TITLE_GAP <= usize::from(input_area.width);
    let mut border = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::LINE)
        .padding(Padding::horizontal(1))
        .title(Line::from(vec![
            "─ ".fg(theme::LINE),
            mode.name().fg(color).bold(),
            " ".into(),
        ]));
    if has_room {
        border = border.title(model.right_aligned());
    }
    let [marker, text] = Layout::horizontal([Constraint::Length(2), Constraint::Fill(1)])
        .areas(border.inner(input_area));
    frame.render_widget(border, input_area);
    frame.render_widget(Line::from("❯ ").bold().fg(color), marker);
    frame.render_widget(&input.area, text);
}

pub fn draw_start(
    frame: &mut Frame,
    start: &Start,
    place: &Place,
    page: &mut Page,
    input: &Input,
    choice: Choice,
    notice: Option<&'static str>,
) {
    let [screen, keys_row, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [_, column, _] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Max(MAX_START_WIDTH),
        Constraint::Fill(1),
    ])
    .areas(screen);
    let (heading, top) = match frame.area().height >= MIN_BANNER_SCREEN_HEIGHT {
        true => (Start::heading(place, column.width), frame.area().height / 9),
        false => (Vec::new(), 0),
    };
    let heading_gap = if heading.is_empty() { 0 } else { 2 };
    let [_, heading_area, _, input_area, _, below] = Layout::vertical([
        Constraint::Length(top),
        Constraint::Length(heading.len() as u16),
        Constraint::Length(heading_gap),
        Constraint::Length(input_height(input)),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(column);
    let list = start.list(below.width, below.height, SystemTime::now());
    let [list_area, _, page_area] = Layout::vertical([
        Constraint::Length(list.len() as u16),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(below);
    let keys = match notice {
        Some(notice) => Line::from(notice).dim().centered(),
        None => start::keys(keys_row.width),
    };

    frame.render_widget(Paragraph::new(heading), heading_area);
    draw_input(frame, input, choice, input_area);
    frame.render_widget(Paragraph::new(list), list_area);
    page.draw(frame, page_area);
    if !input.suggestions.is_empty() {
        let rows = input.suggestions.len().min(MAX_SHOWN_SUGGESTIONS) as u16;
        let height = rows.min(below.height);
        frame.render_widget(Clear, below);
        draw_suggestions(frame, input, Rect { height, ..below });
    }
    frame.render_widget(keys, keys_row);
}

fn draw_form(frame: &mut Frame, form: &Form, color: Color, page_area: Rect) {
    let lines = form.lines(page_area.width, color);
    let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let [_, area] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(rows.min(page_area.height)),
    ])
    .areas(page_area);
    let hidden = rows - area.height;
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).scroll((hidden, 0)), area);
}

fn draw_suggestions(frame: &mut Frame, input: &Input, area: Rect) {
    let rows = input
        .suggestions
        .len()
        .min(MAX_SHOWN_SUGGESTIONS)
        .min(area.height.into());
    let first = (input.highlighted + 1).saturating_sub(rows);
    let lines = input
        .suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(index, suggestion)| {
            let text = format!("  {:<12}", suggestion.text);
            let text = match index == input.highlighted {
                true => text.fg(theme::ACCENT).bold(),
                false => text.into(),
            };
            Line::from(vec![text, format!("  {}", suggestion.note).dim()])
        })
        .collect::<Vec<_>>();
    let [_, list] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(rows as u16)]).areas(area);
    frame.render_widget(Clear, list);
    frame.render_widget(Paragraph::new(lines), list);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::Suggestion;
    use crate::transcript::{Piece, Tone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(page: &mut Page, input: &Input, mode: Mode) -> Vec<String> {
        screen_with(page, input, None, mode)
    }

    fn screen_with(page: &mut Page, input: &Input, form: Option<&Form>, mode: Mode) -> Vec<String> {
        screen_of_height(8, page, input, form, mode)
    }

    fn screen_of_height(
        height: u16,
        page: &mut Page,
        input: &Input,
        form: Option<&Form>,
        mode: Mode,
    ) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(30, height)).unwrap();
        terminal
            .draw(|frame| {
                let view = View {
                    header: Some((7, None)),
                    input,
                    form,
                    choice: Choice {
                        mode,
                        model: "qwen",
                    },
                    status: "working a long time".into(),
                    usage: Some(ContextUsage {
                        tokens: 9_000,
                        window: Some(300_000),
                    }),
                };
                draw(frame, page, view);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..30).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn the_end_of_a_long_streaming_line_stays_visible_above_the_input() {
        let mut page = Page::default();
        for word in 1..=60 {
            page.print(vec![Piece::new(Tone::Answer, format!("w{word} "))]);
        }
        let rows = screen(&mut page, &Input::new(Vec::new()), Mode::Plan);
        assert!(rows[..3].concat().contains("w60"), "{rows:?}");
        assert_eq!(rows[3].trim(), "");
        assert_eq!(rows[4], format!("╭─ plan {} qwen ─╮", "─".repeat(14)));
        assert!(rows[5].starts_with("│ ❯ ") && rows[5].ends_with(" │"));
        assert_eq!(rows[6], format!("╰{}╯", "─".repeat(28)));
        assert_eq!(rows[7], "  working a long  3% of 300k  ");
    }

    #[test]
    fn an_open_question_is_shown_above_the_input() {
        let form = Form::new(vec![barness_server::Question {
            question: "Which?".into(),
            options: vec![barness_server::Choice {
                label: "a".into(),
                description: "first".into(),
            }],
        }]);
        let shown = screen_with(
            &mut Page::default(),
            &Input::new(Vec::new()),
            Some(&form),
            Mode::Build,
        );
        assert_eq!(
            shown[..3],
            [
                "  ? Which?                    ",
                "                              ",
                "  ❯ a  first                  "
            ]
        );
    }

    #[test]
    fn the_header_stays_above_a_long_page_unless_the_screen_is_short() {
        let mut page = Page::default();
        page.print(vec![Piece::new(Tone::Answer, "line\n".repeat(40))]);
        let input = Input::new(Vec::new());
        for (height, has_header) in [(11, false), (12, true)] {
            let rows = screen_of_height(height, &mut page, &input, None, Mode::Build);
            assert_eq!(rows[0].starts_with("  barness  orchestrator"), has_header);
            assert_eq!(rows[1] == "─".repeat(30), has_header);
            assert!(rows[2].starts_with("  line"));
        }
    }

    #[test]
    fn suggestions_take_the_place_of_the_sessions_on_the_start_screen() {
        let mut page = Page::default();
        page.print(vec![Piece::new(Tone::Output, "a note\n")]);
        let start = Start::default();
        let place = Place::new("/home/me/project".into(), "/home/me".as_ref());
        let mut input = Input::new(Vec::new());
        let choice = Choice {
            mode: Mode::Plan,
            model: "a-model-with-a-name-too-long-for-this",
        };
        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        let mut shown = |input: &Input| {
            terminal
                .draw(|frame| draw_start(frame, &start, &place, &mut page, input, choice, None))
                .unwrap();
            terminal.backend().to_string()
        };
        let before = shown(&input);
        assert!(!before.contains("a-model"));
        for text in ["█▄▄ ▄▀█", "~/project", "─ plan ─", "a note", "/ commands"] {
            assert!(before.contains(text), "{text} in {before}");
        }
        input.offer(vec![Suggestion {
            text: "/new".into(),
            note: "start over".into(),
        }]);
        let after = shown(&input);
        assert!(after.contains("start over") && !after.contains("a note"));
    }

    #[test]
    fn a_hint_fills_the_input_until_something_is_typed() {
        const HINT: &str = "steer the agent…";
        let mut input = Input::new(Vec::new());
        input.hint(HINT);
        let empty = screen(&mut Page::default(), &input, Mode::Build).concat();
        assert!(empty.contains(&format!("❯   {HINT}")));
        input.put_back("hi");
        let typed = screen(&mut Page::default(), &input, Mode::Build).concat();
        assert!(typed.contains("❯ hi") && !typed.contains(HINT));
    }

    #[test]
    fn the_highlighted_suggestion_stays_visible() {
        let mut input = Input::new(Vec::new());
        input.suggestions = (0..9)
            .map(|number| Suggestion {
                text: format!("file{number}"),
                note: String::new(),
            })
            .collect();
        input.highlighted = 7;
        let shown = screen(&mut Page::default(), &input, Mode::Build).concat();
        assert!(
            shown.contains("file7") && shown.contains("file5"),
            "{shown}"
        );
        assert!(!shown.contains("file4") && !shown.contains("file8"));
    }
}
