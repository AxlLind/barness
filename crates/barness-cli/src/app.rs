use std::time::{Duration, Instant, SystemTime};

use barness_server::{
    BackgroundCommand, ContextUsage, Event as AgentEvent, Joined, Mode, Outcome, Prompt, Update,
};
use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::style::Stylize;
use ratatui::text::Line;

use crate::command::SessionCommand;
use crate::form::Form;
use crate::input::{Action, Input};
use crate::last_answer::LastAnswer;
use crate::page::Page;
use crate::place::Place;
use crate::spinner;
use crate::start::Start;
use crate::status::Status;
use crate::subagents::Subagents;
use crate::theme;
use crate::tool_call::describe_elapsed;
use crate::transcript::{Piece, Tone, Transcript, describe_background_commands, printable};
use crate::view::{Choice, View, draw, draw_start};

const WHEEL_ROWS: isize = 3;
const NOTICE_TIME: Duration = Duration::from_secs(3);
const ELAPSED_STEP: Duration = Duration::from_secs(1);
const IDLE_STATUS: &str = "enter to send · ctrl-c to leave";
const IDLE_HINT: &str = "/ commands · @ files · shift-tab plan/build";
const START_HINT: &str = "what should we build or break?";
const WORKING_HINT: &str = "steer the agent…";
const MODE_HINT: &str = "the new mode applies from your next message";
const MODEL_HINT: &str = "the new model applies from your next message";
const STOP_HINT: &str = "press esc again to stop the agent";
const NO_COMMANDS: &str = "no background commands are running";
const NO_SUCH_COMMAND: &str = "no background command with that number is running";
const FORM_STATUS: &str = " · ↑↓ choose · enter to answer · esc to stop";
const OUTDATED_SERVER: &str = "the server is from an older build and will be replaced \
                               once no agent or background command is running";
const INTERRUPTED: &str = "the last run was interrupted; tell the agent to continue";

#[derive(Debug, PartialEq)]
pub enum Request {
    Send(Prompt),
    Answer(Vec<String>),
    Cancel,
    StopCommand(u64),
    Open(i64),
    Close,
    ListSessions,
    ListSkills,
    ListModels,
    UseModel(String),
    Copy(String),
    Leave,
}

pub struct App {
    drawn: Instant,
    height: u16,
    pub input: Input,
    pub place: Place,
    orchestrator: Option<i64>,
    notice: Option<(Instant, &'static str)>,
    model: String,
    session: Session,
}

#[derive(Default)]
struct Session {
    number: Option<i64>,
    start: Start,
    page: Page,
    last_answer: LastAnswer,
    usage: Option<ContextUsage>,
    finished_in: Option<Duration>,
    last_outcome: Option<Outcome>,
    run: Option<Run>,
    form: Option<Form>,
    subagents: Subagents,
    commands: Vec<BackgroundCommand>,
    mode: Mode,
}

impl App {
    pub fn new(input: Input, model: String, place: Place, orchestrator: Option<i64>) -> Self {
        Self {
            drawn: Instant::now(),
            height: 0,
            input,
            place,
            orchestrator,
            notice: None,
            model,
            session: Session::default(),
        }
    }

    pub fn close_session(&mut self) {
        self.session = Session::default();
    }

    pub fn start_page(&mut self) -> Option<&mut Start> {
        match self.session.number {
            Some(_) => None,
            None => Some(&mut self.session.start),
        }
    }

    pub fn open_session(&mut self, joined: &Joined, is_server_outdated: bool) {
        self.close_session();
        self.begin_session(joined.session, is_server_outdated);
        self.session.mode = joined.mode();
        self.model = joined.model().into();
        for event in &joined.history {
            self.session.last_answer.follow(event);
        }
        if !joined.history.is_empty() {
            self.session
                .page
                .print(vec![Piece::new(Tone::Answer, "\n")]);
        }
        self.session.page.replay(&joined.history);
        match &joined.last_outcome {
            None if joined.history.is_empty() => {}
            None => self.print_error(INTERRUPTED),
            Some(outcome) => self.print_outcome(outcome),
        }
        for update in &joined.updates {
            self.show(update.clone());
        }
    }

    pub fn reopen_session(&mut self, joined: &Joined, is_server_outdated: bool) {
        let chosen = (self.session.mode, self.model.clone());
        self.open_session(joined, is_server_outdated);
        (self.session.mode, self.model) = chosen;
    }

    pub fn begin_session(&mut self, session: i64, is_server_outdated: bool) {
        self.session.page = Page::default();
        self.session.number = Some(session);
        if is_server_outdated {
            self.print_note(OUTDATED_SERVER);
        }
    }

    pub fn handle(&mut self, event: Event) -> Option<Request> {
        if self.scroll(&event) {
            return None;
        }
        if let Event::Key(key) = &event
            && key.kind != KeyEventKind::Release
            && key.modifiers.is_empty()
        {
            if let Some(form) = &mut self.session.form {
                match key.code {
                    KeyCode::Up => {
                        form.highlight_previous();
                        return None;
                    }
                    KeyCode::Down => {
                        form.highlight_next();
                        return None;
                    }
                    KeyCode::Enter => {
                        let typed = self.input.area.lines().join("\n");
                        self.input.clear();
                        let answers = form.choose(&typed)?;
                        self.session.form = None;
                        return Some(Request::Answer(answers));
                    }
                    _ => {}
                }
            }
            if self.input.is_empty()
                && let Some(start) = self.start_page()
            {
                match (key.code, start.chosen()) {
                    (KeyCode::Down, _) => {
                        start.choose_next();
                        return None;
                    }
                    (KeyCode::Up, Some(_)) => {
                        start.choose_previous();
                        return None;
                    }
                    (KeyCode::Enter, Some(number)) => return Some(Request::Open(number)),
                    _ => start.choose_none(),
                }
            }
        }
        let last_notice = self.notice.take();
        match self.input.handle(event)? {
            Action::Submit(text) => return self.submit(text),
            Action::Leave => return Some(Request::Leave),
            Action::SwitchMode => self.switch_mode(),
            Action::WatchNext => self.session.subagents.watch_next(),
            Action::Stop if self.session.subagents.stop_watching() => {}
            Action::Stop if self.session.run.is_none() => {}
            Action::Stop if last_notice.is_some_and(|(_, text)| text == STOP_HINT) => {
                return Some(Request::Cancel);
            }
            Action::Stop => self.notify(STOP_HINT),
        }
        None
    }

    fn submit(&mut self, text: String) -> Option<Request> {
        self.session.subagents.stop_watching();
        self.session.page.scroll_to_end();
        let skill = match SessionCommand::parse(&text) {
            None => None,
            Some(SessionCommand::UseSkill(name)) => Some(name),
            Some(SessionCommand::Leave) => return Some(Request::Leave),
            Some(SessionCommand::Copy) => return self.answer_to_copy().map(Request::Copy),
            Some(SessionCommand::List) => return Some(Request::ListSessions),
            Some(SessionCommand::ListSkills) => return Some(Request::ListSkills),
            Some(SessionCommand::ListModels) => return Some(Request::ListModels),
            Some(SessionCommand::UseModel(name)) => return Some(Request::UseModel(name)),
            Some(SessionCommand::New) => return Some(Request::Close),
            Some(SessionCommand::Resume(number)) => return Some(Request::Open(number)),
            Some(SessionCommand::Stop(number)) if self.is_running(number) => {
                return Some(Request::StopCommand(number));
            }
            Some(SessionCommand::Stop(_)) => {
                self.notify(NO_SUCH_COMMAND);
                return None;
            }
            Some(SessionCommand::ListCommands) => {
                match self.session.commands.as_slice() {
                    [] => self.notify(NO_COMMANDS),
                    commands => self.print_note(&describe_background_commands(commands)),
                }
                return None;
            }
        };
        Some(Request::Send(Prompt {
            text,
            mode: self.session.mode,
            model: self.model.clone(),
            skill,
        }))
    }

    fn scroll(&mut self, event: &Event) -> bool {
        let page = isize::try_from(self.height / 2).unwrap_or(isize::MAX);
        let rows = match event {
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => -WHEEL_ROWS,
                MouseEventKind::ScrollDown => WHEEL_ROWS,
                _ => return false,
            },
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::PageUp => -page,
                    KeyCode::PageDown => page,
                    KeyCode::Home if control => isize::MIN,
                    KeyCode::End if control => isize::MAX,
                    _ => return false,
                }
            }
            _ => return false,
        };
        self.session
            .subagents
            .watched_page()
            .unwrap_or(&mut self.session.page)
            .scroll(rows);
        true
    }

    fn answer_to_copy(&mut self) -> Option<String> {
        let answer = self.session.last_answer.text.trim();
        let (notice, answer) = match answer.is_empty() {
            true => ("there is no answer to copy yet", None),
            false => ("copied the last answer", Some(answer.to_owned())),
        };
        self.notify(notice);
        answer
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn commands(&self) -> &[BackgroundCommand] {
        &self.session.commands
    }

    pub fn is_working(&self) -> bool {
        self.session.run.is_some()
    }

    pub fn notes_on_leaving(&self) -> Vec<String> {
        let working = self
            .is_working()
            .then(|| "the agent keeps working".to_owned());
        let running = match self.session.commands.len() {
            0 => None,
            count => Some(format!("{} still running", describe_commands(count))),
        };
        working.into_iter().chain(running).collect()
    }

    pub fn use_model(&mut self, name: String) {
        self.model = name;
        if self.session.run.is_some() {
            self.notify(MODEL_HINT);
        }
    }

    fn switch_mode(&mut self) {
        self.session.mode = self.session.mode.other();
        if self.session.run.is_some() {
            self.notify(MODE_HINT);
        }
    }

    fn is_running(&self, number: u64) -> bool {
        self.session
            .commands
            .iter()
            .any(|command| command.number == number)
    }

    fn notify(&mut self, notice: &'static str) {
        self.notice = Some((Instant::now(), notice));
    }

    pub fn drop_old_notice(&mut self) -> bool {
        self.notice
            .take_if(|(shown, _)| shown.elapsed() > NOTICE_TIME)
            .is_some()
    }

    pub fn print_note(&mut self, note: &str) {
        let note = Piece::new(Tone::Output, format!("{note}\n"));
        self.session.page.print_above_unfinished(note);
    }

    pub fn print_error(&mut self, problem: &str) {
        let problem = Piece::new(Tone::Error, format!("{problem}\n"));
        self.session.page.print_above_unfinished(problem);
    }

    fn print_outcome(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Finished => {}
            Outcome::Cancelled => self.print_error("stopped"),
            Outcome::Failed(problem) => self.print_error(&format!("error: {problem}")),
        }
    }

    pub fn receive(&mut self, mut update: Update) {
        if let Update::Stopped { unread, .. } = &mut update
            && !unread.is_empty()
        {
            self.input.put_back(&std::mem::take(unread).join("\n"));
        }
        let started = self.session.run.as_ref().map(|run| run.started);
        if let Update::Stopped { outcome, .. } = &update
            && *outcome == Outcome::Finished
        {
            self.session.finished_in = started.and_then(|started| started.elapsed().ok());
        }
        self.show(update);
    }

    fn show(&mut self, update: Update) {
        match update {
            Update::Started { prompt, at } => {
                self.session.run = Some(Run {
                    started: at,
                    prompt: prompt.clone().unwrap_or_default(),
                    transcript: Transcript::new(),
                    queued: None,
                });
                self.session.finished_in = None;
                self.session.subagents = Subagents::default();
                self.session.last_answer.is_finished = true;
                self.session
                    .page
                    .print(vec![Piece::new(Tone::Answer, "\n")]);
                if let Some(prompt) = prompt {
                    self.session.page.show_prompt(&prompt);
                }
            }
            Update::Progress(event) => {
                match &event {
                    AgentEvent::Asked(questions) => {
                        self.session.form = Some(Form::new(questions.clone()));
                    }
                    AgentEvent::Answered => self.session.form = None,
                    _ => {}
                }
                self.session.last_answer.follow(&event);
                if let AgentEvent::ContextUsed(usage) = event {
                    self.session.usage = Some(usage);
                }
                if let AgentEvent::CommandsRunning(commands) = &event {
                    self.session.commands = commands
                        .iter()
                        .filter(|command| command.ending.is_none())
                        .cloned()
                        .collect();
                }
                let Some(run) = &mut self.session.run else {
                    self.session.page.replay(&[event]);
                    return;
                };
                if matches!(event, AgentEvent::UserMessage(_)) {
                    run.queued = None;
                }
                match &event {
                    AgentEvent::SubagentStarted {
                        session,
                        description,
                        prompt,
                    } => self.session.subagents.start(*session, description, prompt),
                    AgentEvent::SubagentFinished {
                        session, problem, ..
                    } => self.session.subagents.finish(*session, problem.as_deref()),
                    _ => {}
                }
                self.session.page.show(&mut run.transcript, &event);
            }
            Update::PromptWaiting(text) => {
                if let Some(run) = &mut self.session.run {
                    run.queued = Some(text);
                }
            }
            Update::SubagentProgress { session, event } => {
                self.session.subagents.show(session, &event)
            }
            Update::Stopped { outcome, unread } => {
                self.session.form = None;
                self.session.subagents.finish_all("stopped");
                if let Some(mut run) = self.session.run.take() {
                    self.session.page.print(run.transcript.finish());
                }
                if !unread.is_empty() {
                    self.print_error(&format!(
                        "the agent did not read: {}",
                        printable(&unread.join("\n"))
                    ));
                }
                self.print_outcome(&outcome);
                self.session.last_outcome = Some(outcome);
            }
        }
    }

    pub fn has_old_times(&self) -> bool {
        self.session.page.has_changing_calls() && self.drawn.elapsed() >= ELAPSED_STEP
    }

    pub fn status(&self) -> Status<'_> {
        if let Some(form) = &self.session.form {
            return Status::Asking(form.question());
        }
        if let Some(run) = &self.session.run {
            return Status::Working(&run.prompt);
        }
        match &self.session.last_outcome {
            Some(Outcome::Finished) => Status::Done(&self.session.last_answer.text),
            Some(Outcome::Failed(problem)) => Status::Error(problem),
            Some(Outcome::Cancelled) | None => Status::Idle,
        }
    }

    fn status_line(&self) -> Line<'static> {
        if let Some((_, notice)) = self.notice {
            return notice.into();
        }
        if self.session.form.is_some() {
            let waiting = "waiting for you"
                .fg(theme::mode(self.session.mode))
                .not_dim();
            return vec![waiting, FORM_STATUS.into()].into();
        }
        if let Some(watching) = self.session.subagents.status() {
            return watching.into();
        }
        match &self.session.run {
            Some(run) => run.status(
                self.session.subagents.working(),
                self.session.commands.len(),
            ),
            None => describe_rest(self.session.finished_in, self.session.commands.len()),
        }
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        self.drawn = Instant::now();
        self.height = frame.area().height;
        let status = self.status_line();
        self.input
            .hint(match (&self.session.form, &self.session.run) {
                (Some(form), _) => form.hint(),
                (None, Some(_)) => WORKING_HINT,
                (None, None) if self.session.number.is_none() => START_HINT,
                (None, None) => IDLE_HINT,
            });
        let Self {
            input,
            model,
            notice,
            place,
            session,
            orchestrator,
            ..
        } = self;
        let choice = Choice {
            mode: session.mode,
            model,
        };
        let Some(number) = session.number else {
            let notice = notice.map(|(_, text)| text);
            let Session { start, page, .. } = session;
            draw_start(frame, start, place, page, input, choice, notice);
            return;
        };
        let place = (Some(number) != *orchestrator).then_some(&*place);
        let view = View {
            header: Some((number, place)),
            input,
            form: session.form.as_ref(),
            choice,
            status,
            usage: session.usage,
        };
        let watched = session.subagents.watched_page();
        let page = watched.unwrap_or(&mut session.page);
        draw(frame, page, view);
    }
}

struct Run {
    started: SystemTime,
    prompt: String,
    transcript: Transcript,
    queued: Option<String>,
}

impl Run {
    fn status(&self, subagents: usize, commands: usize) -> Line<'static> {
        let elapsed = self.started.elapsed().unwrap_or_default();
        let mut details = format!(" {}", describe_elapsed(elapsed));
        match subagents {
            0 => {}
            1 => details.push_str(" · 1 subagent, tab to watch"),
            count => details.push_str(&format!(" · {count} subagents, tab to watch")),
        }
        if commands > 0 {
            details.push_str(&format!(" · {}", describe_commands(commands)));
        }
        match &self.queued {
            Some(message) => details.push_str(&format!(" · queued: {}", printable(message))),
            None => details.push_str(" · esc esc to stop"),
        }
        let mut status = spinner::working(elapsed);
        status.push(details.replace('\n', " ").into());
        status.into()
    }
}

fn describe_rest(finished_in: Option<Duration>, commands: usize) -> Line<'static> {
    let mut status = Line::default();
    if let Some(elapsed) = finished_in {
        status.push_span("finished".fg(theme::GOOD).not_dim());
        status.push_span(format!(" in {} · ", describe_elapsed(elapsed)));
    }
    status.push_span(match commands {
        0 => IDLE_STATUS.into(),
        _ => format!("{} running, /stop to end", describe_commands(commands)),
    });
    status
}

fn describe_commands(count: usize) -> String {
    match count {
        1 => "1 background command".into(),
        _ => format!("{count} background commands"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barness_server::{Choice, Delta, ListedSession, Question, SessionSummary};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn app() -> App {
        let place = Place::new("/home/me/project".into(), "/home/me".as_ref());
        App::new(Input::new(Vec::new()), "qwen".into(), place, None)
    }

    fn shown(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().to_string()
    }

    fn started(prompt: &str) -> Update {
        Update::Started {
            prompt: Some(prompt.into()),
            at: SystemTime::now(),
        }
    }

    fn stopped(outcome: Outcome, unread: &[&str]) -> Update {
        Update::Stopped {
            outcome,
            unread: unread.iter().map(|&text| text.into()).collect(),
        }
    }

    fn says(text: &str) -> Update {
        Update::Progress(AgentEvent::Delta(Delta::Text(text.into())))
    }

    fn asked() -> Update {
        Update::Progress(AgentEvent::Asked(vec![Question {
            question: "Which?".into(),
            options: vec![Choice {
                label: "a".into(),
                description: "first".into(),
            }],
        }]))
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Request> {
        app.handle(Event::Key(code.into()))
    }

    fn submit(app: &mut App, text: &str) -> Option<Request> {
        app.handle(Event::Paste(text.into()));
        press(app, KeyCode::Enter)
    }

    #[test]
    fn what_is_submitted_is_sent_unless_it_is_a_command() {
        let mut app = app();
        app.session.mode = Mode::Plan;
        let prompt = |text: &str, skill: Option<&str>| {
            Some(Request::Send(Prompt {
                text: text.into(),
                mode: Mode::Plan,
                model: "qwen".into(),
                skill: skill.map(str::to_owned),
            }))
        };
        for (text, expected) in [
            ("fix it", prompt("fix it", None)),
            (
                "/skill review it",
                prompt("/skill review it", Some("review")),
            ),
            ("/resume 3", Some(Request::Open(3))),
            ("/new", Some(Request::Close)),
            ("/stop 3", None),
            ("exit", Some(Request::Leave)),
        ] {
            assert_eq!(submit(&mut app, text), expected);
            assert!(app.input.is_empty());
        }
    }

    #[test]
    fn only_a_second_esc_in_a_row_stops_the_agent() {
        let mut app = app();
        app.begin_session(1, false);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        app.receive(started("go"));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        let (shown, _) = app.notice.as_mut().unwrap();
        *shown -= 2 * NOTICE_TIME;
        app.drop_old_notice();
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Request::Cancel));
    }

    #[test]
    fn what_is_submitted_to_a_question_is_its_answer() {
        let mut app = app();
        app.begin_session(1, false);
        app.receive(started("go"));
        for (typed, expected) in [("", "a"), ("/new", "/new")] {
            app.receive(asked());
            let answer = Some(Request::Answer(vec![expected.into()]));
            assert_eq!(submit(&mut app, typed), answer);
            assert!(app.input.is_empty());
            assert_eq!(app.status(), Status::Working("go"));
        }
    }

    #[test]
    fn a_session_is_chosen_on_the_start_page_only_while_nothing_is_typed() {
        let mut app = app();
        let sessions = [7, 5].map(|number| ListedSession {
            summary: SessionSummary {
                id: number,
                project: "/home/me/project".into(),
                last_outcome: None,
                last_used: SystemTime::now(),
                first_prompt: "go".into(),
            },
            is_working: false,
            commands: 0,
            is_waiting: false,
        });
        app.start_page().unwrap().refresh(Some(sessions.into()));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Request::Open(5)));
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert!(matches!(submit(&mut app, "fix it"), Some(Request::Send(_))));
    }

    #[test]
    fn a_prompt_is_queued_from_when_the_server_has_it_until_it_is_read() {
        let mut app = app();
        app.begin_session(1, false);
        app.receive(started("go"));
        submit(&mut app, "faster");
        assert!(!shown(&mut app).contains("queued"));
        app.receive(Update::PromptWaiting("faster".into()));
        assert!(shown(&mut app).contains("queued: faster"));
        app.receive(Update::Progress(AgentEvent::UserMessage("faster".into())));
        assert!(!shown(&mut app).contains("queued"));
    }

    #[test]
    fn an_opened_session_continues_where_it_was() {
        let mut app = app();
        let earlier = Joined {
            model_at_opening: "large".into(),
            history: vec![
                AgentEvent::ModeChanged(Mode::Plan),
                AgentEvent::UserMessage("look around".into()),
                AgentEvent::Delta(Delta::Text("found it".into())),
            ],
            ..joined(1)
        };
        app.open_session(&earlier, true);
        let screen = shown(&mut app);
        for text in ["older build", "look around", "found it", "was interrupted"] {
            assert!(screen.contains(text), "{text} in {screen}");
        }
        assert_eq!(
            submit(&mut app, "/copy"),
            Some(Request::Copy("found it".into()))
        );

        let running = Joined {
            last_outcome: Some(Outcome::Finished),
            updates: vec![started("go on")],
            ..earlier
        };
        app.open_session(&running, false);
        assert!(!shown(&mut app).contains("was interrupted"));
        assert_eq!(app.status(), Status::Working("go on"));
        let expected = Prompt {
            text: "faster".into(),
            mode: Mode::Plan,
            model: "large".into(),
            skill: None,
        };
        assert_eq!(submit(&mut app, "faster"), Some(Request::Send(expected)));
    }

    #[test]
    fn esc_or_a_new_prompt_returns_from_a_subagent_to_the_main_page() {
        let mut app = app();
        app.begin_session(1, false);
        app.receive(started("go"));
        app.receive(Update::Progress(AgentEvent::SubagentStarted {
            session: 2,
            description: "look".into(),
            prompt: "find it".into(),
        }));
        for leave in [KeyCode::Esc, KeyCode::Enter] {
            press(&mut app, KeyCode::Tab);
            assert!(shown(&mut app).contains("❯ find it"));
            app.input.put_back("x");
            press(&mut app, leave);
            assert!(shown(&mut app).contains("❯ go"));
            assert_eq!(app.notice, None);
            app.input.clear();
        }
    }

    #[test]
    fn reconnecting_keeps_the_chosen_mode_and_model() {
        let mut app = app();
        app.open_session(&joined(1), false);
        app.switch_mode();
        app.use_model("large".into());
        app.reopen_session(&joined(1), false);
        assert_eq!((app.session.mode, app.model()), (Mode::Plan, "large"));
    }

    #[test]
    fn prompts_the_agent_did_not_read_return_to_the_input() {
        let mut app = app();
        app.begin_session(1, false);
        app.receive(started("go"));
        app.receive(stopped(Outcome::Cancelled, &["also the docs", "and tests"]));
        assert_eq!(app.input.area.lines(), ["also the docs", "and tests"]);
    }

    #[test]
    fn the_status_and_the_question_follow_the_run() {
        let mut app = app();
        app.begin_session(1, false);
        assert_eq!(app.status(), Status::Idle);
        for (update, expected) in [
            (started("go"), Status::Working("go")),
            (asked(), Status::Asking("Which?")),
            (
                Update::Progress(AgentEvent::Answered),
                Status::Working("go"),
            ),
            (asked(), Status::Asking("Which?")),
            (stopped(Outcome::Cancelled, &[]), Status::Idle),
            (started("again"), Status::Working("again")),
            (says("hi"), Status::Working("again")),
            (stopped(Outcome::Finished, &[]), Status::Done("hi")),
            (started("more"), Status::Working("more")),
            (
                stopped(Outcome::Failed("no model".into()), &[]),
                Status::Error("no model"),
            ),
        ] {
            app.receive(update);
            assert_eq!(app.status(), expected);
            let is_asking = matches!(expected, Status::Asking(_));
            assert_eq!(shown(&mut app).contains("? Which?"), is_asking);
        }
    }

    fn used(last: Update) -> App {
        let mut app = app();
        app.open_session(&joined(1), true);
        for update in [
            Update::Progress(AgentEvent::ContextUsed(ContextUsage {
                tokens: 9_000,
                window: Some(30_000),
            })),
            Update::Progress(AgentEvent::CommandsRunning(vec![BackgroundCommand {
                number: 1,
                script: "sleep 60".into(),
                is_awaited: false,
                ending: None,
                took: None,
            }])),
            started("go"),
            says("hi"),
            Update::Progress(AgentEvent::SubagentStarted {
                session: 2,
                description: "look".into(),
                prompt: "find it".into(),
            }),
            last,
        ] {
            app.receive(update);
        }
        app.session.subagents.watch_next();
        app.session.mode = Mode::Plan;
        app
    }

    #[test]
    fn another_session_shows_nothing_of_the_one_before() {
        let open: fn(&mut App) = |app| app.open_session(&joined(3), false);
        for leave in [open, App::close_session] {
            for last in [asked(), stopped(Outcome::Finished, &[])] {
                let (mut used, mut fresh) = (used(last), app());
                leave(&mut used);
                leave(&mut fresh);
                assert_eq!(shown(&mut used), shown(&mut fresh));
                assert_eq!(used.status(), Status::Idle);
                assert_eq!(used.answer_to_copy(), None);
            }
        }
    }

    fn joined(session: i64) -> Joined {
        Joined {
            session,
            model_at_opening: "qwen".into(),
            history: Vec::new(),
            last_outcome: None,
            updates: Vec::new(),
        }
    }

    #[test]
    fn at_rest_the_status_tells_how_long_the_run_took_and_what_still_runs() {
        let took = Some(Duration::from_secs(91));
        for (finished_in, commands, expected) in [
            (None, 0, IDLE_STATUS.to_owned()),
            (took, 0, format!("finished in 1m 31s · {IDLE_STATUS}")),
            (
                took,
                1,
                "finished in 1m 31s · 1 background command running, /stop to end".into(),
            ),
        ] {
            assert_eq!(describe_rest(finished_in, commands).to_string(), expected);
        }
    }
}
