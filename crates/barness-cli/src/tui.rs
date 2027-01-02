use std::error::Error;
use std::path::Path;
use std::time::Duration;

use barness_server::{Client, ClientError, Conversation, Prompt, Update};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind};
use tokio::time::MissedTickBehavior;

use crate::app::{App, describe_commands};
use crate::completion::Completer;
use crate::input::{Action, Input};
use crate::is_exit_command;
use crate::place::Place;
use crate::terminal::Terminal;
use crate::transcript::{
    describe_background_commands, describe_models, describe_sessions, describe_skills, printable,
};

const TICK: Duration = Duration::from_millis(20);
const STOP_HINT: &str = "press esc again to stop the agent";
const NO_COMMANDS: &str = "no background commands are running";
const NO_SUCH_COMMAND: &str = "no background command with that number is running";

pub async fn converse(
    client: &Client,
    home: &Path,
    mut conversation: Option<Conversation>,
    orchestrator: Option<i64>,
) -> Result<(), Box<dyn Error>> {
    let project = client.project().await?;
    let place = Place::new(project.folder.clone(), home);
    let mut completer = Completer::new(client, project.folder);
    let mut terminal = Terminal::open()?;
    let mut app = App::new(
        Input::new(project.recent_prompts),
        project.default_model,
        place,
        orchestrator,
    );
    if let Some(opened) = &mut conversation {
        let _ = opened.attend().await;
        app.open_session(&opened.joined, opened.is_server_outdated());
    }
    for problem in &project.found.problems {
        app.print_error(&printable(problem));
    }
    let mut clock = tokio::time::interval(TICK);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut is_changed = true;
    'open: loop {
        is_changed |= app.place.refresh();
        is_changed |= refresh_start(&mut app, client).await;
        if is_changed || app.session.run.is_some() || app.has_old_times() {
            terminal.show(&mut app)?;
        }
        is_changed = false;
        loop {
            tokio::select! {
                _ = clock.tick() => break,
                (current, update) = next_update(&mut conversation) => {
                    is_changed = true;
                    match update {
                        Ok(update) => app.receive(update),
                        Err(ClientError::Closed | ClientError::Io(_)) => {
                            let reopened = match orchestrator == Some(current) {
                                true => client.join(current).await?,
                                false => client.resume(current).await?,
                            };
                            let chosen = (app.session.mode, app.model.clone());
                            conversation = Some(opened(&mut app, reopened).await);
                            (app.session.mode, app.model) = chosen;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        is_changed |= app.drop_old_notice();
        while let Some(event) = terminal.waiting_event()? {
            if is_unused_mouse_event(&event) {
                continue;
            }
            is_changed = true;
            if app.scroll(&event) {
                continue;
            }
            if let Some(form) = &mut app.session.form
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
                        let typed = app.input.area.lines().join("\n");
                        app.input.clear();
                        if let Some(answers) = form.choose(&typed)
                            && let Some(conversation) = &mut conversation
                        {
                            app.session.form = None;
                            let _ = conversation.answer(answers).await;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if app.input.is_empty()
                && let Some(start) = app.start_page()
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
                        if let Some(opened) = resume(&mut app, client, number).await {
                            conversation = Some(opened);
                        }
                        continue;
                    }
                    _ => start.choose_none(),
                }
            }
            let last_notice = app.notice.take();
            let action = app.input.handle(event);
            if matches!(action, Some(Action::Submit(_))) {
                app.session.subagents.stop_watching();
                app.session.page.scroll_to_end();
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
                            && !can_use(&mut app, client, name).await
                        {
                            app.input.put_back(&text);
                            continue;
                        }
                        if let Some(run) = &mut app.session.run {
                            run.queued = Some(text.clone());
                        }
                        if conversation.is_none() {
                            conversation = start(&mut app, client).await;
                        }
                        let prompt = Prompt {
                            text: text.clone(),
                            mode: app.session.mode,
                            model: app.model.clone(),
                            skill,
                        };
                        let is_sent = match &mut conversation {
                            Some(conversation) => conversation.send(prompt).await.is_ok(),
                            None => false,
                        };
                        if !is_sent {
                            app.input.put_back(&text);
                        }
                    }
                    Some(SessionCommand::Copy) => {
                        if let Some(answer) = app.answer_to_copy() {
                            terminal.copy(answer)?;
                        }
                    }
                    Some(SessionCommand::List) => list_sessions(&mut app, client).await,
                    Some(SessionCommand::ListSkills) => list_skills(&mut app, client).await,
                    Some(SessionCommand::ListModels) => list_models(&mut app, client).await,
                    Some(SessionCommand::UseModel(name)) => {
                        if !switch_model(&mut app, client, name).await {
                            app.input.put_back(&text);
                        }
                    }
                    Some(SessionCommand::ListCommands) => match app.session.commands.as_slice() {
                        [] => app.notify(NO_COMMANDS),
                        commands => app.print_note(&describe_background_commands(commands)),
                    },
                    Some(SessionCommand::Stop(number)) => match &mut conversation {
                        Some(conversation) if app.is_running(number) => {
                            let _ = conversation.stop_command(number).await;
                        }
                        _ => app.notify(NO_SUCH_COMMAND),
                    },
                    Some(SessionCommand::New) => {
                        conversation = None;
                        app.close_session();
                    }
                    Some(SessionCommand::Resume(number)) => {
                        if let Some(opened) = resume(&mut app, client, number).await {
                            conversation = Some(opened);
                        }
                    }
                },
                Some(Action::SwitchMode) => app.switch_mode(),
                Some(Action::WatchNext) => app.session.subagents.watch_next(),
                Some(Action::Stop) if app.session.subagents.stop_watching() => {}
                Some(Action::Stop) if app.session.run.is_none() => {}
                Some(Action::Stop) if last_notice.is_some_and(|(_, text)| text == STOP_HINT) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.cancel().await;
                    }
                }
                Some(Action::Stop) => app.notify(STOP_HINT),
                None => {}
            }
            let typed = app.input.typed();
            app.input
                .offer(completer.suggest(&typed, &app.session.commands).await);
        }
    }
    drop(terminal);
    if app.session.run.is_some() {
        println!("the agent keeps working");
    }
    let commands = app.session.commands.len();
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

async fn start(app: &mut App, client: &Client) -> Option<Conversation> {
    match client.start().await {
        Ok(conversation) => {
            app.begin_session(
                conversation.joined.session,
                conversation.is_server_outdated(),
            );
            Some(attended(conversation).await)
        }
        Err(error) => {
            app.print_error(&error.to_string());
            None
        }
    }
}

async fn resume(app: &mut App, client: &Client, session: i64) -> Option<Conversation> {
    match client.resume(session).await {
        Ok(conversation) => Some(opened(app, conversation).await),
        Err(error) => {
            app.print_error(&error.to_string());
            None
        }
    }
}

async fn opened(app: &mut App, conversation: Conversation) -> Conversation {
    let conversation = attended(conversation).await;
    app.open_session(&conversation.joined, conversation.is_server_outdated());
    conversation
}

async fn refresh_start(app: &mut App, client: &Client) -> bool {
    let Some(start) = app.start_page().filter(|start| start.is_outdated()) else {
        return false;
    };
    start.refresh(client.sessions().await.ok());
    true
}

async fn list_sessions(app: &mut App, client: &Client) {
    match client.sessions().await {
        Ok(sessions) => app.print_note(&format!(
            "{}\n/resume <number> opens one",
            describe_sessions(&sessions)
        )),
        Err(error) => app.print_error(&error.to_string()),
    }
}

async fn list_skills(app: &mut App, client: &Client) {
    match client.project().await {
        Ok(project) => {
            app.print_note(&describe_skills(&project.found));
            for problem in &project.found.problems {
                app.print_error(&printable(problem));
            }
        }
        Err(error) => app.print_error(&error.to_string()),
    }
}

async fn can_use(app: &mut App, client: &Client, name: &str) -> bool {
    match client.project().await {
        Ok(project) if project.found.skills.iter().any(|skill| skill.name == name) => {
            return true;
        }
        Ok(_) => app.print_error(&format!("there is no skill {name}; /skill lists them")),
        Err(error) => app.print_error(&error.to_string()),
    }
    false
}

async fn list_models(app: &mut App, client: &Client) {
    match client.project().await {
        Ok(project) => app.print_note(&describe_models(&project.models, &app.model)),
        Err(error) => app.print_error(&error.to_string()),
    }
}

async fn switch_model(app: &mut App, client: &Client, name: String) -> bool {
    match client.project().await {
        Ok(project) if project.models.contains(&name) => {
            app.use_model(name);
            return true;
        }
        Ok(_) => app.print_error(&format!("there is no model {name}; /model lists them")),
        Err(error) => app.print_error(&error.to_string()),
    }
    false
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
}
