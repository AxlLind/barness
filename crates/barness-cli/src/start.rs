use std::time::{Duration, Instant, SystemTime};

use barness_server::{ListedSession, Outcome};
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};

use crate::place::Place;
use crate::theme;
use crate::transcript::{describe_age, describe_state, prompt_preview};
use crate::wrap::cut;

const MAX_SESSIONS: usize = 6;
const LIST_HEADING_ROWS: usize = 2;
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const MIN_STATE_WIDTH: usize = 60;
const KEYS: [(&str, &str); 4] = [
    ("/", "commands"),
    ("@", "files"),
    ("shift-tab", "plan or build"),
    ("ctrl-c", "leave"),
];
const KEY_GAP: &str = "   ";
pub const BANNER: [(&str, u8); 2] = [
    ("█▄▄ ▄▀█ █▀█ █▄ █ █▀▀ █▀ █▀", 45),
    ("█▄█ █▀█ █▀▄ █ ▀█ ██▄ ▄█ ▄█", 63),
];

#[derive(Default)]
pub struct Start {
    sessions: Vec<ListedSession>,
    chosen: Option<i64>,
    refreshed: Option<Instant>,
}

impl Start {
    pub fn is_outdated(&self) -> bool {
        let can_change = self
            .sessions
            .iter()
            .any(|session| session.is_working || session.is_waiting);
        self.refreshed
            .is_none_or(|refreshed| can_change && refreshed.elapsed() > REFRESH_INTERVAL)
    }

    pub fn refresh(&mut self, sessions: Option<Vec<ListedSession>>) {
        self.refreshed = Some(Instant::now());
        if let Some(mut sessions) = sessions {
            sessions.truncate(MAX_SESSIONS);
            self.sessions = sessions;
        }
    }

    fn position(&self) -> Option<usize> {
        let chosen = self.chosen?;
        self.sessions
            .iter()
            .position(|session| session.summary.id == chosen)
    }

    pub fn chosen(&self) -> Option<i64> {
        self.position().and(self.chosen)
    }

    pub fn choose_next(&mut self) {
        let next = self.position().map_or(0, |position| position + 1);
        if let Some(session) = self.sessions.get(next) {
            self.chosen = Some(session.summary.id);
        }
    }

    pub fn choose_previous(&mut self) {
        let previous = self.position().and_then(|position| position.checked_sub(1));
        self.chosen = previous.map(|previous| self.sessions[previous].summary.id);
    }

    pub fn choose_none(&mut self) {
        self.chosen = None;
    }

    pub fn heading(place: &Place, width: u16) -> Vec<Line<'static>> {
        let described = match &place.branch {
            Some(branch) => format!("{} · {branch}", place.name),
            None => place.name.clone(),
        };
        let is_wide = usize::from(width) >= 2 * BANNER[0].0.chars().count();
        let cells = if is_wide { 2 } else { 1 };
        let mut lines = BANNER
            .map(|(row, color)| {
                let row: String = row
                    .chars()
                    .flat_map(|symbol| std::iter::repeat_n(symbol, cells))
                    .collect();
                Line::from(row).fg(Color::Indexed(color)).centered()
            })
            .to_vec();
        lines.push(Line::default());
        lines.push(Line::from(described).dim().centered());
        lines
    }

    pub fn list(&self, width: u16, rows: u16, now: SystemTime) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let shown = usize::from(rows).saturating_sub(LIST_HEADING_ROWS);
        if self.sessions.is_empty() || shown == 0 {
            return Vec::new();
        }
        let title = "  pick up where you left off".bold();
        let keys = "↑↓ and enter  ".dim();
        let gap = width.saturating_sub(title.width() + keys.width());
        let mut lines = vec![Line::from(title), Line::default()];
        if gap > 0 {
            lines[0].push_span(" ".repeat(gap));
            lines[0].push_span(keys);
        }
        let skipped = self
            .position()
            .map_or(0, |position| (position + 1).saturating_sub(shown));
        let ids = self.sessions.iter().map(|session| session.summary.id);
        let id_width = ids.max().unwrap_or_default().to_string().len();
        for session in self.sessions.iter().skip(skipped).take(shown) {
            let is_chosen = self.chosen == Some(session.summary.id);
            let row = session_row(session, id_width, width, now);
            lines.push(match is_chosen {
                true => row.bold().bg(theme::BAND),
                false => row,
            });
        }
        lines
    }
}

fn session_row(
    session: &ListedSession,
    id_width: usize,
    width: usize,
    now: SystemTime,
) -> Line<'static> {
    let (mark, color) = mark(session);
    let state = match session.is_waiting {
        true => "waiting for you",
        false => describe_state(session),
    };
    let age = now.duration_since(session.summary.last_used);
    let age = describe_age(age.unwrap_or_default());
    let state = match width < MIN_STATE_WIDTH {
        true => format!("  {age}  "),
        false => format!("  {state} · {age}  "),
    };
    let state = match session.is_working || session.is_waiting {
        true => state.fg(color),
        false => state.dim(),
    };
    let start = format!("{:>id_width$}  ", session.summary.id);
    let mark = format!("  {mark} ").fg(color).bold();
    let taken = mark.width() + start.len() + state.width();
    let free = width.saturating_sub(taken);
    let prompt = cut(&prompt_preview(&session.summary.first_prompt), free);
    let gap = free.saturating_sub(Span::raw(&prompt).width());
    Line::from(vec![
        mark,
        format!("{start}{prompt}{}", " ".repeat(gap)).into(),
        state,
    ])
}

fn mark(session: &ListedSession) -> (&'static str, Color) {
    match &session.summary.last_outcome {
        _ if session.is_working => ("●", theme::ACCENT),
        _ if session.is_waiting => ("?", theme::PLAN),
        Some(Outcome::Finished) => ("✓", theme::GOOD),
        Some(Outcome::Failed(_)) => ("✗", theme::BAD),
        None | Some(Outcome::Cancelled) => ("■", Color::Reset),
    }
}

pub fn keys(width: u16) -> Line<'static> {
    let mut line = Line::default();
    for (key, meaning) in KEYS {
        let gap = if line.spans.is_empty() { "" } else { KEY_GAP };
        let added = [gap.into(), key.bold(), format!(" {meaning}").dim()];
        let added_width: usize = added.iter().map(Span::width).sum();
        if line.width() + added_width > width.into() {
            break;
        }
        line.extend(added);
    }
    line.centered()
}

#[cfg(test)]
mod tests {
    use super::*;
    use barness_server::SessionSummary;

    fn session(id: i64, prompt: &str, last_outcome: Option<Outcome>) -> ListedSession {
        ListedSession {
            summary: SessionSummary {
                id,
                project: "/project".into(),
                last_outcome,
                last_used: SystemTime::UNIX_EPOCH,
                first_prompt: prompt.into(),
            },
            is_working: false,
            commands: 0,
            is_waiting: false,
        }
    }

    fn start(sessions: Vec<ListedSession>) -> Start {
        let mut start = Start::default();
        start.refresh(Some(sessions));
        start
    }

    fn rows(start: &Start, width: u16, rows: u16) -> Vec<String> {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(7200);
        let lines = start.list(width, rows, now);
        lines.iter().map(Line::to_string).collect()
    }

    #[test]
    fn sessions_are_listed_with_their_state_when_there_is_room() {
        let mut waiting = session(11, "add an index", None);
        waiting.is_waiting = true;
        let start = start(vec![
            waiting,
            session(9, "a rather long first prompt", Some(Outcome::Finished)),
        ]);
        assert_eq!(
            rows(&start, 60, 9)[2..],
            [
                "  ? 11  add an index              waiting for you · 2h ago  ",
                "  ✓  9  a rather long first prompt       finished · 2h ago  ",
            ]
        );
        assert_eq!(
            rows(&start, 30, 9)[2..],
            [
                "  ? 11  add an index  2h ago  ",
                "  ✓  9  a rather lon  2h ago  ",
            ]
        );
    }

    #[test]
    fn the_choice_moves_through_the_list_and_back_out_of_it() {
        let mut start = start((1..=3).map(|id| session(id, "x", None)).collect());
        assert_eq!(start.chosen(), None);
        for expected in [1, 2, 3, 3] {
            start.choose_next();
            assert_eq!(start.chosen(), Some(expected));
        }
        assert!(rows(&start, 40, 4)[3].contains("3  x"));
        for expected in [Some(2), Some(1), None, None] {
            start.choose_previous();
            assert_eq!(start.chosen(), expected);
        }
    }

    #[test]
    fn the_choice_stays_on_its_session_when_the_list_changes() {
        let mut start = start(vec![session(1, "x", None), session(2, "x", None)]);
        start.choose_next();
        start.refresh(Some(vec![session(2, "x", None), session(1, "x", None)]));
        assert_eq!(start.chosen(), Some(1));
        start.refresh(Some(vec![session(2, "x", None)]));
        assert_eq!(start.chosen(), None);
    }

    #[test]
    fn the_list_is_only_read_again_while_a_session_can_change() {
        let long_ago = Instant::now().checked_sub(2 * REFRESH_INTERVAL);
        let mut listed = session(1, "x", None);
        assert!(Start::default().is_outdated());
        for is_working in [false, true] {
            listed.is_working = is_working;
            let mut start = start(vec![listed.clone()]);
            assert!(!start.is_outdated());
            start.refreshed = long_ago;
            assert_eq!(start.is_outdated(), is_working);
        }
    }

    #[test]
    fn keys_that_do_not_fit_are_left_out() {
        assert_eq!(keys(25).to_string(), "/ commands   @ files");
        assert!(keys(80).to_string().ends_with("ctrl-c leave"));
    }
}
