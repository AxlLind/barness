use std::error::Error;
use std::path::Path;

use barness_server::{Client, Event, Joined, ListedSession, Mode, Prompt, Update};

use crate::last_answer::LastAnswer;
use crate::transcript::{describe_all_sessions, describe_state, project_name};

pub async fn all_sessions(client: &Client, home: &Path) -> Result<String, Box<dyn Error>> {
    Ok(describe_all_sessions(&client.all_sessions().await?, home))
}

pub async fn start(client: &Client, text: String, mode: Mode) -> Result<String, Box<dyn Error>> {
    let mut conversation = client.start().await?;
    let session = conversation.joined.session;
    conversation.send(prompt(text, mode)).await?;
    Ok(format!("started session {session}"))
}

pub async fn send(client: &Client, session: i64, text: String) -> Result<String, Box<dyn Error>> {
    let mut conversation = client.join(session).await?;
    let mode = conversation.joined.mode();
    conversation.send(prompt(text, mode)).await?;
    Ok(format!("sent to session {session}"))
}

pub async fn read(client: &Client, session: i64, home: &Path) -> Result<String, Box<dyn Error>> {
    let conversation = client.join(session).await?;
    let listed = listed(client, session).await?;
    let answer = answer_in(&conversation.joined);
    let answer = match answer.trim() {
        "" => "there is no answer to the last prompt yet",
        answer => answer,
    };
    let state = describe_state(&listed);
    let project = project_name(&listed.summary.project, home);
    Ok(format!(
        "session {session} · {state} · {project}\n\n{answer}"
    ))
}

pub async fn stop(client: &Client, session: i64) -> Result<String, Box<dyn Error>> {
    if !listed(client, session).await?.is_working {
        return Ok(format!("session {session} is not working"));
    }
    client.join(session).await?.cancel().await?;
    Ok(format!("stopping session {session}"))
}

async fn listed(client: &Client, session: i64) -> Result<ListedSession, Box<dyn Error>> {
    let sessions = client.all_sessions().await?;
    let listed = sessions
        .into_iter()
        .find(|listed| listed.summary.id == session);
    Ok(listed.ok_or(format!("there is no session {session}"))?)
}

fn prompt(text: String, mode: Mode) -> Prompt {
    Prompt {
        text,
        mode,
        skill: None,
    }
}

fn answer_in(joined: &Joined) -> String {
    let updates = joined.updates.iter();
    let events = updates.filter_map(|update| match update {
        Update::Progress(event) => Some(event),
        _ => None,
    });
    let mut answer = LastAnswer::default();
    for event in joined.history.iter().chain(events) {
        if matches!(event, Event::UserMessage(_)) {
            answer = LastAnswer::default();
        }
        answer.follow(event);
    }
    answer.text
}

#[cfg(test)]
mod tests {
    use barness_server::Delta;

    use super::*;

    #[test]
    fn the_answer_comes_from_after_the_last_prompt() {
        let text = |text: &str| Event::Delta(Delta::Text(text.into()));
        let prompt = |text: &str| Event::UserMessage(text.into());
        let answer = |history: Vec<Event>, updates: Vec<Update>| {
            answer_in(&Joined {
                session: 1,
                history,
                last_outcome: None,
                updates,
            })
        };
        assert_eq!(answer(vec![prompt("a"), text("one")], Vec::new()), "one");
        let progress = vec![Update::Progress(prompt("b"))];
        assert_eq!(answer(vec![prompt("a"), text("one")], progress), "");
        let progress = vec![Update::Progress(prompt("b")), Update::Progress(text("two"))];
        assert_eq!(answer(vec![prompt("a"), text("one")], progress), "two");
    }
}
