use std::error::Error;
use std::path::Path;
use std::time::Duration;

use barness_server::{Client, ClientError, Conversation, Prompt, Update};
use tokio::time::MissedTickBehavior;

use crate::app::{App, Request};
use crate::completion::Completer;
use crate::input::Input;
use crate::place::Place;
use crate::terminal::Terminal;
use crate::transcript::{describe_models, describe_sessions, describe_skills, printable};

const TICK: Duration = Duration::from_millis(20);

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
    if let Some(joined) = conversation {
        conversation = Some(opened(&mut app, joined).await);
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
        if is_changed || app.is_working() || app.has_old_times() {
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
                            let reopened = attended(reopened).await;
                            app.reopen_session(&reopened.joined, reopened.is_server_outdated());
                            conversation = Some(reopened);
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }

        is_changed |= app.drop_old_notice();
        while let Some(event) = terminal.waiting_event()? {
            is_changed = true;
            match app.handle(event) {
                None => {}
                Some(Request::Leave) => break 'open,
                Some(Request::Copy(answer)) => terminal.copy(&answer)?,
                Some(Request::Send(prompt)) => {
                    let text = prompt.text.clone();
                    if !send(&mut app, client, &mut conversation, prompt).await {
                        app.input.put_back(&text);
                    }
                }
                Some(Request::Answer(answers)) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.answer(answers).await;
                    }
                }
                Some(Request::Cancel) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.cancel().await;
                    }
                }
                Some(Request::StopCommand(number)) => {
                    if let Some(conversation) = &mut conversation {
                        let _ = conversation.stop_command(number).await;
                    }
                }
                Some(Request::Open(number)) => {
                    if let Some(opened) = resume(&mut app, client, number).await {
                        conversation = Some(opened);
                    }
                }
                Some(Request::Close) => {
                    conversation = None;
                    app.close_session();
                }
                Some(Request::ListSessions) => list_sessions(&mut app, client).await,
                Some(Request::ListSkills) => list_skills(&mut app, client).await,
                Some(Request::ListModels) => list_models(&mut app, client).await,
                Some(Request::UseModel(name)) => use_model(&mut app, client, name).await,
            }
            let typed = app.input.typed();
            app.input
                .offer(completer.suggest(&typed, app.commands()).await);
        }
    }
    drop(terminal);
    for note in app.notes_on_leaving() {
        println!("{note}");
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

async fn send(
    app: &mut App,
    client: &Client,
    conversation: &mut Option<Conversation>,
    prompt: Prompt,
) -> bool {
    if let Some(name) = &prompt.skill
        && !can_use(app, client, name).await
    {
        return false;
    }
    if conversation.is_none() {
        *conversation = start(app, client).await;
    }
    match conversation {
        Some(conversation) => conversation.send(prompt).await.is_ok(),
        None => false,
    }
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
        Ok(project) => app.print_note(&describe_models(&project.models, app.model())),
        Err(error) => app.print_error(&error.to_string()),
    }
}

async fn use_model(app: &mut App, client: &Client, name: String) {
    let problem = match client.project().await {
        Ok(project) if project.models.contains(&name) => return app.use_model(name),
        Ok(_) => format!("there is no model {name}; /model lists them"),
        Err(error) => error.to_string(),
    };
    app.print_error(&problem);
    app.input.put_back(&format!("/model {name}"));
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
