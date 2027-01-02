use std::error::Error;
use std::path::Path;

use barness_server::{Client, Event, Joined, ListedSession, Mode, Prompt, Update};

use crate::last_answer::LastAnswer;
use crate::transcript::{describe_all_sessions, describe_state, project_name};

pub async fn all_sessions(client: &Client, home: &Path) -> Result<String, Box<dyn Error>> {
    Ok(describe_all_sessions(&client.all_sessions().await?, home))
}

pub async fn start(client: &Client, text: String, mode: Mode) -> Result<String, Box<dyn Error>> {
    let conversation = client.start().await?;
    let session = conversation.joined.session;
    let prompt = prompt(text, mode, &conversation.joined);
    conversation.deliver(prompt).await?;
    Ok(format!("started session {session}"))
}

pub async fn send(client: &Client, session: i64, text: String) -> Result<String, Box<dyn Error>> {
    let conversation = client.join(session).await?;
    let prompt = next_prompt(text, &conversation.joined);
    conversation.deliver(prompt).await?;
    Ok(format!("sent to session {session}"))
}

pub async fn read(client: &Client, session: i64, home: &Path) -> Result<String, Box<dyn Error>> {
    let conversation = client.join(session).await?;
    let listed = listed(client, session).await?;
    let state = describe_state(&listed);
    let project = project_name(&listed.summary.project, home);
    let reading = describe_reading(&conversation.joined, listed.is_working);
    Ok(format!(
        "session {session} · {state} · {project}\n\n{reading}"
    ))
}

fn describe_reading(joined: &Joined, is_working: bool) -> String {
    let answer = answer_in(joined);
    let answer = answer.trim();
    let mut notes = Vec::new();
    match waiting_prompts(joined) {
        0 => {}
        1 => {
            notes.push("1 prompt is not delivered yet, so this answer is to an earlier one".into())
        }
        count => notes.push(format!(
            "{count} prompts are not delivered yet, so this answer is to an earlier one"
        )),
    }
    if is_working && !answer.is_empty() {
        notes.push("the session is still working, so this answer is not final".into());
    }
    let answer = match answer {
        "" => "there is no answer to the last prompt yet",
        answer => answer,
    };
    let notes: String = notes.iter().map(|note| format!("[{note}]\n")).collect();
    format!("{notes}{answer}")
}

fn waiting_prompts(joined: &Joined) -> usize {
    joined
        .updates
        .iter()
        .fold(0, |waiting, update| match update {
            Update::PromptWaiting(_) => waiting + 1,
            Update::Started { .. }
            | Update::Stopped { .. }
            | Update::Progress(Event::UserMessage(_)) => 0,
            _ => waiting,
        })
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

fn next_prompt(text: String, joined: &Joined) -> Prompt {
    prompt(text, joined.mode(), joined)
}

fn prompt(text: String, mode: Mode, joined: &Joined) -> Prompt {
    Prompt {
        text,
        mode,
        model: joined.model().into(),
        skill: None,
    }
}

fn answer_in(joined: &Joined) -> String {
    let updates = joined.updates.iter();
    let events = updates.filter_map(|update| match update {
        Update::Progress(event) => Some(event.clone()),
        Update::Started {
            prompt: Some(prompt),
            ..
        } => Some(Event::UserMessage(prompt.clone())),
        _ => None,
    });
    let mut answer = LastAnswer::default();
    for event in joined.history.iter().cloned().chain(events) {
        if matches!(event, Event::UserMessage(_)) {
            answer = LastAnswer::default();
        }
        answer.follow(&event);
    }
    answer.text
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use barness_server::{Delta, Outcome};

    use super::*;

    fn joined(history: Vec<Event>, updates: Vec<Update>) -> Joined {
        Joined {
            session: 1,
            model_at_opening: String::new(),
            history,
            last_outcome: None,
            updates,
        }
    }

    #[test]
    fn the_next_prompt_keeps_a_planning_session_planning() {
        let session = joined(vec![Event::ModeChanged(Mode::Plan)], Vec::new());
        assert_eq!(next_prompt("go".into(), &session).mode, Mode::Plan);
    }

    #[test]
    fn the_answer_comes_from_after_the_last_prompt() {
        let text = |text: &str| Event::Delta(Delta::Text(text.into()));
        let prompt = |text: &str| Event::UserMessage(text.into());
        let answer = |history, updates| answer_in(&joined(history, updates));
        assert_eq!(answer(vec![prompt("a"), text("one")], Vec::new()), "one");
        let progress = vec![Update::Progress(prompt("b"))];
        assert_eq!(answer(vec![prompt("a"), text("one")], progress), "");
        let progress = vec![Update::Progress(prompt("b")), Update::Progress(text("two"))];
        assert_eq!(answer(vec![prompt("a"), text("one")], progress), "two");
        let started = vec![started("b")];
        assert_eq!(answer(vec![prompt("a"), text("one")], started), "");
    }

    fn started(prompt: &str) -> Update {
        Update::Started {
            prompt: Some(prompt.into()),
            at: UNIX_EPOCH,
        }
    }

    fn reading(updates: Vec<Update>, is_working: bool) -> String {
        describe_reading(&joined(Vec::new(), updates), is_working)
    }

    #[test]
    fn an_answer_still_being_written_says_so() {
        let one = Update::Progress(Event::Delta(Delta::Text("one".into())));
        assert_eq!(
            reading(vec![started("a"), one.clone()], true),
            "[the session is still working, so this answer is not final]\none"
        );
        let stopped = Update::Stopped {
            outcome: Outcome::Finished,
            unread: Vec::new(),
        };
        assert_eq!(reading(vec![started("a"), one, stopped], false), "one");
        assert_eq!(
            reading(vec![started("a")], true),
            "there is no answer to the last prompt yet"
        );
    }

    #[test]
    fn prompts_not_yet_delivered_are_counted_until_the_session_reads_them() {
        let one = Update::Progress(Event::Delta(Delta::Text("one".into())));
        let waiting = |text: &str| Update::PromptWaiting(text.into());
        let mut updates = vec![started("a"), one, waiting("b")];
        assert_eq!(
            reading(updates.clone(), true),
            "[1 prompt is not delivered yet, so this answer is to an earlier one]\n\
             [the session is still working, so this answer is not final]\none"
        );
        updates.push(waiting("c"));
        assert!(reading(updates.clone(), true).starts_with("[2 prompts are not delivered yet"));
        updates.push(Update::Progress(Event::UserMessage("b\n\nc".into())));
        assert_eq!(
            reading(updates, true),
            "there is no answer to the last prompt yet"
        );
    }
}
