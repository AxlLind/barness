use std::error::Error;
use std::io::{self, Write, stdout};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};
use std::{panic, thread};

use barness_server::{
    BackgroundCommand, Client, ClientError, ContextUsage, Conversation, Event as AgentEvent, Mode,
    Outcome, Prompt, Update,
};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::{DefaultTerminal, Terminal};
use tokio::time::MissedTickBehavior;

use crate::completion::Completer;
use crate::form::Form;
use crate::input::{Action, Input};
use crate::is_exit_command;
use crate::last_answer::LastAnswer;
use crate::page::Page;
use crate::place::Place;
use crate::spinner;
use crate::start::Start;
use crate::status::{self, Status};
use crate::subagents::Subagents;
use crate::theme;
use crate::tool_call::describe_elapsed;
use crate::transcript::{
    Piece, Tone, Transcript, describe_background_commands, describe_models, describe_sessions,
    describe_skills, printable,
};
use crate::view::{Choice, View, draw, draw_start};

const WHEEL_ROWS: isize = 3;
const NOTICE_TIME: Duration = Duration::from_secs(3);
const ELAPSED_STEP: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(20);
const IDLE_STATUS: &str = "enter to send · ctrl-c to leave";
const IDLE_HINT: &str = "/ commands · @ files · shift-tab plan/build";
const START_HINT: &str = "what should we build or break?";
const WORKING_HINT: &str = "steer the agent…";
const MODE_HINT: &str = "the new mode applies from your next message";
const MODEL_HINT: &str = "the new model applies from your next message";
const STOP_HINT: &str = "press esc again to stop the agent";
const FORM_STATUS: &str = " · ↑↓ choose · enter to answer · esc to stop";
const NO_COMMANDS: &str = "no background commands are running";
const NO_SUCH_COMMAND: &str = "no background command with that number is running";
const OUTDATED_SERVER: &str = "the server is from an older build and will be replaced \
                               once no agent or background command is running";
const INTERRUPTED: &str = "the last run was interrupted; tell the agent to continue";

pub async fn converse(
    client: &Client,
    home: &Path,
    mut conversation: Option<Conversation>,
    orchestrator: Option<i64>,
) -> Result<(), Box<dyn Error>> {
    let project = client.project().await?;
    let place = Place::new(project.folder.clone(), home);
    let mut completer = Completer::new(client, project.folder);
    let mut screen = Screen::open(
        Input::new(project.recent_prompts),
        project.default_model,
        place,
        orchestrator,
    )?;
    if let Some(opened) = &mut conversation {
        let _ = opened.attend().await;
    }
    screen.introduce(conversation.as_ref());
    for problem in &project.found.problems {
        screen.print_error(&printable(problem));
    }
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut is_changed = true;
    'open: loop {
        is_changed |= screen.place.refresh();
        is_changed |= screen.refresh_start(client).await;
        if is_changed || screen.run.is_some() || screen.has_old_times() {
            screen.draw()?;
        }
        is_changed = false;
        loop {
            tokio::select! {
                _ = clock.tick() => break,
                (current, update) = next_update(&mut conversation) => {
                    is_changed = true;
                    match update {
                        Ok(update) => screen.receive(update),
                        Err(ClientError::Closed | ClientError::Io(_)) => {
                            let reopened = match orchestrator == Some(current) {
                                true => client.join(current).await?,
                                false => client.resume(current).await?,
                            };
                            conversation = Some(attended(reopened).await);
                            let chosen = (screen.mode, screen.model.clone());
                            screen.introduce(conversation.as_ref());
                            (screen.mode, screen.model) = chosen;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        is_changed |= screen.drop_old_notice();
        while let Some(event) = waiting_event()? {
            if is_unused_mouse_event(&event) {
                continue;
            }
            is_changed = true;
            if screen.scroll(&event) {
                continue;
            }
            if let Some(form) = &mut screen.form
                && let Event::Key(key) = &event
                && key.kind != KeyEventKind::Release
                && key.modifiers.is_empty()
            {
                match key.code {
                    KeyCode::Up => {
                        form.highlight_previous();
                        continue;
                    }
                    KeyCode::Down => {
                        form.highlight_next();
                        continue;
                    }
                    KeyCode::Enter => {
                        let typed = screen.input.area.lines().join("\n");
                        screen.input.clear();
                        if let Some(answers) = form.choose(&typed)
                            && let Some(conversation) = &mut conversation
                        {
                            screen.form = None;
                            let _ = conversation.answer(answers).await;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(start) = &mut screen.start
                && screen.input.is_empty()
                && let Event::Key(key) = &event
                && key.kind != KeyEventKind::Release
                && key.modifiers.is_empty()
            {
                match (key.code, start.chosen()) {
                    (KeyCode::Down, _) => {
                        start.choose_next();
                        continue;
                    }
                    (KeyCode::Up, Some(_)) => {
                        start.choose_previous();
                        continue;
                    }
                    (KeyCode::Enter, Some(number)) => {
                        if let Some(opened) = screen.resume(client, number).await {
                            conversation = Some(opened);
                        }
                        continue;
                    }
                    _ => start.choose_none(),
                }
            }
            let last_notice = screen.notice.take();
            let action = screen.input.handle(event);
            if matches!(action, Some(Action::Submit(_))) {
                screen.subagents.stop_watching();
                screen.page.scroll_to_end();
            }
            match action {
                Some(Action::Submit(text)) if is_exit_command(&text) => {
                    break 'open;
                }
                Some(Action::Leave) => break 'open,
                Some(Action::Submit(text)) => match SessionCommand::parse(&text) {
                    command @ (None | Some(SessionCommand::UseSkill(_))) => {
                        let skill = match command {
                            Some(SessionCommand::UseSkill(name)) => Some(name),
                            _ => None,
                        };
                        if let Some(name) = &skill
                            && !screen.can_use(client, name).await
                        {
                            screen.input.put_back(&text);
                            continue;
                        }
                        if let Some(run) = &mut screen.run {
                            run.queued = Some(text.clone());
                        }
                        if conversation.is_none() {
                            conversation = screen.start(client).await;
                        }
                        let prompt = Prompt {
                            text: text.clone(),
                            mode: screen.mode,
                            model: screen.model.clone(),
                            skill,
                        };
                        let is_sent = match &mut conversation {
                            Some(conversation) => conversation.send(prompt).await.is_ok(),
                            None => false,
                        };
                        if !is_sent {
                            screen.input.put_back(&text);
                        }
                    }
                    Some(SessionCommand::Copy) => screen.copy_answer()?,
                    Some(SessionCommand::List) => screen.list_sessions(client).await,
                    Some(SessionCommand::ListSkills) => screen.list_skills(client).await,
                    Some(SessionCommand::ListModels) => screen.list_models(client).await,
                    Some(SessionCommand::UseModel(name)) => {
                        if !screen.switch_model(client, name).await {
                            screen.input.put_back(&text);
                        }
                    }
                    Some(SessionCommand::ListCommands) => match screen.commands.as_slice() {
                        [] => screen.notify(NO_COMMANDS),
                        commands => screen.print_note(&describe_background_commands(commands)),
                    },
                    Some(SessionCommand::Stop(number)) => match &mut conversation {
                        Some(conversation) if screen.is_running(number) => {
                            let _ = conversation.stop_command(number).await;
                        }
                        _ => screen.notify(NO_SUCH_COMMAND),
                    },
                    Some(SessionCommand::New) => {
                        conversation = None;
                        screen.introduce(None);
                    }
                    Some(SessionCommand::Resume(number)) => {
                        if let Some(opened) = screen.resume(client, number).await {
                            conversation = Some(opened);
                        }
                    }
                },
                Some(Action::SwitchMode) => screen.switch_mode(),
                Some(Action::WatchNext) => screen.subagents.watch_next(),
                Some(Action::Stop) if screen.subagents.stop_watching() => {}
                Some(Action::Stop) if screen.run.is_none() => {}
                Some(Action::Stop) if last_notice.is_some_and(|(_, text)| text == STOP_HINT) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.cancel().await;
                    }
                }
                Some(Action::Stop) => screen.notify(STOP_HINT),
                None => {}
            }
            let typed = screen.input.typed();
            screen
                .input
                .offer(completer.suggest(&typed, &screen.commands).await);
        }
    }
    let is_working = screen.run.is_some();
    let commands = screen.commands.len();
    drop(screen);
    if is_working {
        println!("the agent keeps working");
    }
    if commands > 0 {
        println!("{} still running", describe_commands(commands));
    }
    if let Some(conversation) = conversation {
        let command = match conversation.joined.session {
            session if orchestrator == Some(session) => "orchestrate".into(),
            session => format!("resume {session}"),
        };
        println!("to return to this session: barness {command}");
    }
    Ok(())
}

async fn attended(mut conversation: Conversation) -> Conversation {
    let _ = conversation.attend().await;
    conversation
}

async fn next_update(
    conversation: &mut Option<Conversation>,
) -> (i64, Result<Update, ClientError>) {
    match conversation {
        Some(conversation) => (conversation.joined.session, conversation.next().await),
        None => std::future::pending().await,
    }
}

fn waiting_event() -> io::Result<Option<Event>> {
    if event::poll(Duration::ZERO)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

fn is_unused_mouse_event(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse)
        if !matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown))
}

#[derive(Debug, PartialEq)]
enum SessionCommand {
    Copy,
    List,
    New,
    ListCommands,
    Stop(u64),
    Resume(i64),
    ListSkills,
    UseSkill(String),
    ListModels,
    UseModel(String),
}

impl SessionCommand {
    fn parse(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["/sessions" | "/resume"] => Some(Self::List),
            ["/copy"] => Some(Self::Copy),
            ["/new"] => Some(Self::New),
            ["/skill"] => Some(Self::ListSkills),
            ["/skill", name, ..] => Some(Self::UseSkill((*name).into())),
            ["/model"] => Some(Self::ListModels),
            ["/model", name] => Some(Self::UseModel((*name).into())),
            ["/stop"] => Some(Self::ListCommands),
            ["/stop", number] => Some(Self::Stop(number.parse().ok()?)),
            ["/resume", number] => Some(Self::Resume(number.parse().ok()?)),
            _ => None,
        }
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

fn handle_crashes() -> Receiver<String> {
    let interface = thread::current().id();
    let (sender, background_crashes) = mpsc::channel();
    let print_message = panic::take_hook();
    panic::set_hook(Box::new(move |details| {
        if thread::current().id() == interface {
            restore_terminal();
            print_message(details);
        } else {
            let _ = sender.send(details.to_string());
        }
    }));
    background_crashes
}

fn tell_terminal(status: Status) {
    let mut out = stdout();
    let _ = out.write_all(status::report(status).as_bytes());
    let _ = out.flush();
}

fn restore_terminal() {
    tell_terminal(Status::Clear);
    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
}

struct Screen {
    background_crashes: Receiver<String>,
    drawn: Instant,
    terminal: DefaultTerminal,
    input: Input,
    place: Place,
    orchestrator: Option<i64>,
    session: Option<i64>,
    start: Option<Start>,
    page: Page,
    last_answer: LastAnswer,
    usage: Option<ContextUsage>,
    finished_in: Option<Duration>,
    notice: Option<(Instant, &'static str)>,
    run: Option<Run>,
    form: Option<Form>,
    subagents: Subagents,
    commands: Vec<BackgroundCommand>,
    mode: Mode,
    model: String,
}

impl Screen {
    fn open(
        input: Input,
        model: String,
        place: Place,
        orchestrator: Option<i64>,
    ) -> io::Result<Self> {
        let background_crashes = handle_crashes();
        enable_raw_mode()?;
        execute!(
            stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        Ok(Self {
            background_crashes,
            drawn: Instant::now(),
            terminal: Terminal::new(CrosstermBackend::new(stdout()))?,
            input,
            place,
            orchestrator,
            session: None,
            start: None,
            page: Page::default(),
            last_answer: LastAnswer::default(),
            usage: None,
            finished_in: None,
            notice: None,
            run: None,
            form: None,
            subagents: Subagents::default(),
            commands: Vec::new(),
            mode: Mode::default(),
            model,
        })
    }

    fn introduce(&mut self, conversation: Option<&Conversation>) {
        self.usage = None;
        self.finished_in = None;
        self.session = None;
        self.start = None;
        self.page = Page::default();
        self.last_answer = LastAnswer::default();
        self.run = None;
        self.form = None;
        self.subagents = Subagents::default();
        self.commands.clear();
        self.mode = conversation
            .map(|conversation| conversation.joined.mode())
            .unwrap_or_default();
        tell_terminal(Status::Idle);
        let Some(conversation) = conversation else {
            self.start = Some(Start::default());
            return;
        };
        self.announce(conversation);
        let joined = &conversation.joined;
        self.model = joined.model().into();
        for event in &joined.history {
            self.last_answer.follow(event);
        }
        if !joined.history.is_empty() {
            self.page.print(vec![Piece::new(Tone::Answer, "\n")]);
        }
        self.page.replay(&joined.history);
        match &joined.last_outcome {
            None if joined.history.is_empty() => {}
            None => self.print_error(INTERRUPTED),
            Some(outcome) => self.print_outcome(outcome),
        }
        for update in &joined.updates {
            self.show(update.clone());
        }
    }

    fn announce(&mut self, conversation: &Conversation) {
        self.session = Some(conversation.joined.session);
        if conversation.is_server_outdated() {
            self.print_note(OUTDATED_SERVER);
        }
    }

    async fn start(&mut self, client: &Client) -> Option<Conversation> {
        match client.start().await {
            Ok(conversation) => {
                self.start = None;
                self.page = Page::default();
                self.announce(&conversation);
                Some(attended(conversation).await)
            }
            Err(error) => {
                self.print_error(&error.to_string());
                None
            }
        }
    }

    async fn resume(&mut self, client: &Client, session: i64) -> Option<Conversation> {
        match client.resume(session).await {
            Ok(opened) => {
                let opened = attended(opened).await;
                self.introduce(Some(&opened));
                Some(opened)
            }
            Err(error) => {
                self.print_error(&error.to_string());
                None
            }
        }
    }

    async fn refresh_start(&mut self, client: &Client) -> bool {
        let Some(start) = self.start.as_mut().filter(|start| start.is_outdated()) else {
            return false;
        };
        start.refresh(client.sessions().await.ok());
        true
    }

    fn scroll(&mut self, event: &Event) -> bool {
        let page =
            isize::try_from(self.terminal.get_frame().area().height / 2).unwrap_or(isize::MAX);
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
        self.subagents
            .watched_page()
            .unwrap_or(&mut self.page)
            .scroll(rows);
        true
    }

    fn copy_answer(&mut self) -> io::Result<()> {
        let answer = self.last_answer.text.trim();
        if answer.is_empty() {
            self.notify("there is no answer to copy yet");
            return Ok(());
        }
        execute!(stdout(), CopyToClipboard::to_clipboard_from(answer))?;
        self.notify("copied the last answer");
        Ok(())
    }

    async fn list_sessions(&mut self, client: &Client) {
        match client.sessions().await {
            Ok(sessions) => self.print_note(&format!(
                "{}\n/resume <number> opens one",
                describe_sessions(&sessions)
            )),
            Err(error) => self.print_error(&error.to_string()),
        }
    }

    async fn list_skills(&mut self, client: &Client) {
        match client.project().await {
            Ok(project) => {
                self.print_note(&describe_skills(&project.found));
                for problem in &project.found.problems {
                    self.print_error(&printable(problem));
                }
            }
            Err(error) => self.print_error(&error.to_string()),
        }
    }

    async fn can_use(&mut self, client: &Client, name: &str) -> bool {
        match client.project().await {
            Ok(project) if project.found.skills.iter().any(|skill| skill.name == name) => {
                return true;
            }
            Ok(_) => self.print_error(&format!("there is no skill {name}; /skill lists them")),
            Err(error) => self.print_error(&error.to_string()),
        }
        false
    }

    async fn list_models(&mut self, client: &Client) {
        match client.project().await {
            Ok(project) => self.print_note(&describe_models(&project.models, &self.model)),
            Err(error) => self.print_error(&error.to_string()),
        }
    }

    async fn switch_model(&mut self, client: &Client, name: String) -> bool {
        match client.project().await {
            Ok(project) if project.models.contains(&name) => {
                self.model = name;
                if self.run.is_some() {
                    self.notify(MODEL_HINT);
                }
                return true;
            }
            Ok(_) => self.print_error(&format!("there is no model {name}; /model lists them")),
            Err(error) => self.print_error(&error.to_string()),
        }
        false
    }

    fn switch_mode(&mut self) {
        self.mode = self.mode.other();
        if self.run.is_some() {
            self.notify(MODE_HINT);
        }
    }

    fn is_running(&self, number: u64) -> bool {
        self.commands.iter().any(|command| command.number == number)
    }

    fn notify(&mut self, notice: &'static str) {
        self.notice = Some((Instant::now(), notice));
    }

    fn drop_old_notice(&mut self) -> bool {
        self.notice
            .take_if(|(shown, _)| shown.elapsed() > NOTICE_TIME)
            .is_some()
    }

    fn print_note(&mut self, note: &str) {
        let note = Piece::new(Tone::Output, format!("{note}\n"));
        self.page.print_above_unfinished(note);
    }

    fn print_error(&mut self, problem: &str) {
        let problem = Piece::new(Tone::Error, format!("{problem}\n"));
        self.page.print_above_unfinished(problem);
    }

    fn print_outcome(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Finished => {}
            Outcome::Cancelled => self.print_error("stopped"),
            Outcome::Failed(problem) => self.print_error(&format!("error: {problem}")),
        }
    }

    fn receive(&mut self, mut update: Update) {
        if let Update::Stopped { unread, .. } = &mut update
            && !unread.is_empty()
        {
            self.input.put_back(&std::mem::take(unread).join("\n"));
        }
        let started = self.run.as_ref().map(|run| run.started);
        if let Update::Stopped { outcome, .. } = &update
            && *outcome == Outcome::Finished
        {
            self.finished_in = started.and_then(|started| started.elapsed().ok());
        }
        self.show(update);
    }

    fn show(&mut self, update: Update) {
        match update {
            Update::Started { prompt, at } => {
                self.run = Some(Run {
                    started: at,
                    prompt: prompt.clone().unwrap_or_default(),
                    transcript: Transcript::new(),
                    queued: None,
                });
                self.finished_in = None;
                self.subagents = Subagents::default();
                self.last_answer.is_finished = true;
                tell_terminal(Status::Working(prompt.as_deref().unwrap_or_default()));
                self.page.print(vec![Piece::new(Tone::Answer, "\n")]);
                if let Some(prompt) = prompt {
                    self.page.show_prompt(&prompt);
                }
            }
            Update::Progress(event) => {
                match &event {
                    AgentEvent::Asked(questions) => {
                        let asked = questions.first().map(|question| question.question.as_str());
                        tell_terminal(Status::Asking(asked.unwrap_or_default()));
                        self.form = Some(Form::new(questions.clone()));
                    }
                    AgentEvent::Answered => {
                        let prompt = self.run.as_ref().map(|run| run.prompt.as_str());
                        tell_terminal(Status::Working(prompt.unwrap_or_default()));
                        self.form = None;
                    }
                    _ => {}
                }
                self.last_answer.follow(&event);
                if let AgentEvent::ContextUsed(usage) = event {
                    self.usage = Some(usage);
                }
                if let AgentEvent::CommandsRunning(commands) = &event {
                    self.commands = commands
                        .iter()
                        .filter(|command| command.ending.is_none())
                        .cloned()
                        .collect();
                }
                let Some(run) = &mut self.run else {
                    self.page.replay(&[event]);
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
                    } => self.subagents.start(*session, description, prompt),
                    AgentEvent::SubagentFinished {
                        session, problem, ..
                    } => self.subagents.finish(*session, problem.as_deref()),
                    _ => {}
                }
                self.page.show(&mut run.transcript, &event);
            }
            Update::PromptWaiting(_) => {}
            Update::SubagentProgress { session, event } => self.subagents.show(session, &event),
            Update::Stopped { outcome, unread } => {
                self.form = None;
                self.subagents.finish_all("stopped");
                if let Some(mut run) = self.run.take() {
                    self.page.print(run.transcript.finish());
                }
                if !unread.is_empty() {
                    self.print_error(&format!(
                        "the agent did not read: {}",
                        printable(&unread.join("\n"))
                    ));
                }
                tell_terminal(match &outcome {
                    Outcome::Finished => Status::Done(&self.last_answer.text),
                    Outcome::Failed(problem) => Status::Error(problem),
                    Outcome::Cancelled => Status::Idle,
                });
                self.print_outcome(&outcome);
            }
        }
    }

    fn has_old_times(&self) -> bool {
        self.page.has_changing_calls() && self.drawn.elapsed() >= ELAPSED_STEP
    }

    fn status(&self) -> Line<'static> {
        if let Some((_, notice)) = self.notice {
            return notice.into();
        }
        if self.form.is_some() {
            let waiting = "waiting for you".fg(theme::mode(self.mode)).not_dim();
            return vec![waiting, FORM_STATUS.into()].into();
        }
        if let Some(watching) = self.subagents.status() {
            return watching.into();
        }
        match &self.run {
            Some(run) => run.status(self.subagents.working(), self.commands.len()),
            None => describe_rest(self.finished_in, self.commands.len()),
        }
    }

    fn draw(&mut self) -> io::Result<()> {
        self.drawn = Instant::now();
        let status = self.status();
        self.input.hint(match (&self.form, &self.run) {
            (Some(form), _) => form.hint(),
            (None, Some(_)) => WORKING_HINT,
            (None, None) if self.start.is_some() => START_HINT,
            (None, None) => IDLE_HINT,
        });
        let Self {
            terminal,
            input,
            page,
            usage,
            subagents,
            mode,
            model,
            form,
            start,
            notice,
            place,
            session,
            orchestrator,
            ..
        } = self;
        let choice = Choice { mode: *mode, model };
        if let Some(start) = start {
            let notice = notice.map(|(_, text)| text);
            terminal.draw(|frame| draw_start(frame, start, place, page, input, choice, notice))?;
            return Ok(());
        }
        let page = subagents.watched_page().unwrap_or(page);
        let place = (*session != *orchestrator).then_some(&*place);
        let view = View {
            header: session.map(|session| (session, place)),
            input,
            form: form.as_ref(),
            choice,
            status,
            usage: *usage,
        };
        terminal.draw(|frame| draw(frame, page, view))?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if !thread::panicking() {
            restore_terminal();
        }
        for crash in self.background_crashes.try_iter() {
            eprintln!("{crash}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_commands_are_not_sent_to_the_model() {
        for (typed, expected) in [
            (" /sessions ", SessionCommand::List),
            ("/resume 12", SessionCommand::Resume(12)),
            (
                "/skill review the parser",
                SessionCommand::UseSkill("review".into()),
            ),
            ("/skill", SessionCommand::ListSkills),
            ("/stop", SessionCommand::ListCommands),
            ("/stop 3", SessionCommand::Stop(3)),
            ("/model", SessionCommand::ListModels),
            ("/model large", SessionCommand::UseModel("large".into())),
        ] {
            assert_eq!(SessionCommand::parse(typed), Some(expected));
        }
        for prompt in [
            "/etc/passwd",
            "/model the data first",
            "/new idea: use threads",
            "/resume it",
            "/stop it",
            "new",
        ] {
            assert_eq!(SessionCommand::parse(prompt), None);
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
