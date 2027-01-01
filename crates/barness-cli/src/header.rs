use ratatui::style::Stylize;
use ratatui::text::{Line, Span};

use crate::place::Place;
use crate::theme;
use crate::wrap::cut;

const NAME: &str = "barness";
const GAP: usize = 2;

pub fn describe(session: i64, place: Option<&Place>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    let described = match place {
        Some(place) => format!("  session {session} · {}", place.name),
        None => format!("  orchestrator · session {session}"),
    };
    let described = cut(&described, width.saturating_sub(NAME.len()));
    let mut line = Line::from(vec![NAME.fg(theme::ACCENT).bold(), described.dim()]);
    if let Some(branch) = place.and_then(|place| place.branch.clone()) {
        let taken = line.width() + Span::raw(&branch).width();
        if taken + GAP <= width {
            line.push_span(" ".repeat(width - taken));
            line.push_span(branch.dim());
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_is_left_out_first_when_there_is_no_room() {
        let mut place = Place::new("/home/me/project".into(), "/home/me".as_ref());
        place.branch = Some("main".into());
        for (width, expected) in [
            (40, "barness  session 12 · ~/project     main"),
            (37, "barness  session 12 · ~/project  main"),
            (36, "barness  session 12 · ~/project"),
            (26, "barness  session 12 · ~/pr"),
        ] {
            assert_eq!(describe(12, Some(&place), width).to_string(), expected);
        }
        let orchestrator = describe(3, None, 40).to_string();
        assert_eq!(orchestrator, "barness  orchestrator · session 3");
    }
}
