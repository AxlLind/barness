use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::{
    Client, ClientError, Conversation, Delta, Event, Mode, NeedsInput, Outcome, Prompt,
    ServerError, ToolOutput, Update, serve,
};

const MODEL: &str = "test-model";
const OTHER_MODEL: &str = "other-model";
const WORDS: [&str; 4] = ["one ", "two ", "three ", "four"];
const BROKEN_WORD: &str = "\"";
const BACKGROUND_COMMAND: &str = r#"{"tool_calls":[{"index":0,"id":"call","function":{"name":"shell","arguments":"{\"command\":\"sleep 60\",\"background\":true}"}}]}"#;
const QUESTION: &str = r#"{"tool_calls":[{"index":0,"id":"ask","function":{"name":"question","arguments":"{\"questions\":[{\"question\":\"Which one?\",\"options\":[{\"label\":\"A\",\"description\":\"first\"}]}]}"}}]}"#;
const MODELS: &str = r#"{"data":[]}"#;

struct Fixture {
    root: TempDir,
    allowed_words: Arc<Semaphore>,
    server: Option<Server>,
}

struct Server {
    runtime: Runtime,
    work: JoinHandle<Result<(), ServerError>>,
}

impl Server {
    async fn kill(self) {
        let stop = move || self.runtime.shutdown_timeout(Duration::from_secs(5));
        tokio::task::spawn_blocking(stop).await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.runtime.shutdown_background();
        }
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::with_words(WORDS.iter().map(|&word| word.to_owned()).collect()).await
    }

    async fn with_words(words: Vec<String>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = model.local_addr().unwrap();
        let allowed_words = Arc::new(Semaphore::new(0));
        tokio::spawn(answer_requests(model, words.into(), allowed_words.clone()));
        for folder in ["run", "project/.git", "other/.git", ".config/barness"] {
            fs::create_dir_all(root.path().join(folder)).unwrap();
        }
        fs::write(
            root.path().join(".config/barness/config.toml"),
            format!(
                "default_model = \"{MODEL}\"\n\
                 [[models]]\nname = \"{MODEL}\"\nbase_url = \"http://{address}\"\n\
                 [[models]]\nname = \"{OTHER_MODEL}\"\nbase_url = \"http://{address}\"\n"
            ),
        )
        .unwrap();
        let server = Some(start_server(&root).await);
        Self {
            root,
            allowed_words,
            server,
        }
    }

    fn client_in(&self, folder: &str) -> Client {
        let root = self.root.path();
        Client::new(root.join("run"), root.join(folder)).unwrap()
    }

    fn client(&self) -> Client {
        self.client_in("project")
    }

    async fn crash_and_restart_server(&mut self) {
        let data = self.root.path().join(".local/share/barness");
        let at_crash = self.root.path().join("at-crash");
        let copy = Command::new("cp")
            .arg("-r")
            .args([&data, &at_crash])
            .status();
        assert!(copy.unwrap().success());
        self.server.take().unwrap().kill().await;
        fs::remove_dir_all(&data).unwrap();
        fs::rename(at_crash, data).unwrap();
        self.server = Some(start_server(&self.root).await);
    }
}

async fn start_server(root: &TempDir) -> Server {
    let home = root.path().to_owned();
    let runtime = home.join("run");
    let socket = runtime.join("barness.sock");
    let _ = fs::remove_file(&socket);
    let own_runtime = Runtime::new().unwrap();
    let work = own_runtime.spawn(async move { serve(&home, &runtime).await });
    wait_until(|| UnixStream::connect(&socket).is_ok()).await;
    Server {
        runtime: own_runtime,
        work,
    }
}

async fn within_limit<T>(work: impl Future<Output = T>) -> T {
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, work)
        .await
        .expect("waited too long")
}

async fn wait_until(mut is_done: impl FnMut() -> bool) {
    let waiting = async {
        while !is_done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within_limit(waiting).await;
}

fn prompt(text: &str, mode: Mode) -> Prompt {
    Prompt {
        text: text.into(),
        mode,
        model: MODEL.into(),
        skill: None,
    }
}

async fn ask(conversation: &mut Conversation, text: &str) {
    conversation.send(prompt(text, Mode::Build)).await.unwrap();
}

async fn next(conversation: &mut Conversation) -> Update {
    within_limit(conversation.next()).await.unwrap()
}

async fn answer_requests(listener: TcpListener, words: Arc<[String]>, allowed: Arc<Semaphore>) {
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(answer(stream, words.clone(), allowed.clone()));
    }
}

async fn answer(
    mut stream: TcpStream,
    words: Arc<[String]>,
    allowed: Arc<Semaphore>,
) -> io::Result<()> {
    let request = read_request(&mut stream).await?;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
        .await?;
    if request.starts_with(b"GET") {
        return stream.write_all(MODELS.as_bytes()).await;
    }
    for word in words.iter() {
        allowed.acquire().await.unwrap().forget();
        let delta = match word.as_str() {
            BACKGROUND_COMMAND | QUESTION => word.clone(),
            _ => format!(r#"{{"content":"{word}"}}"#),
        };
        let delta = format!(r#"{{"choices":[{{"delta":{delta}}}]}}"#);
        stream
            .write_all(format!("data: {delta}\n\n").as_bytes())
            .await?;
    }
    let end = r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
    stream
        .write_all(format!("data: {end}\n\ndata: [DONE]\n\n").as_bytes())
        .await
}

async fn read_request(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let length = stream.read(&mut buffer).await?;
        if length == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        request.extend_from_slice(&buffer[..length]);
        let text = String::from_utf8_lossy(&request);
        let Some(header_end) = text.find("\r\n\r\n") else {
            continue;
        };
        let body_length = text[..header_end]
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or_default();
        if request.len() >= header_end + 4 + body_length {
            return Ok(request);
        }
    }
}

fn text_in(updates: &[Update]) -> String {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Progress(Event::Delta(Delta::Text(text))) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

async fn read_text(conversation: &mut Conversation, expected: &str) {
    let mut text = String::new();
    while text != expected {
        text.push_str(&text_in(&[next(conversation).await]));
    }
}

async fn read_to_stop(conversation: &mut Conversation) -> (String, Outcome) {
    let mut updates = Vec::new();
    loop {
        let update = next(conversation).await;
        if let Update::Stopped { outcome, .. } = update {
            return (text_in(&updates), outcome);
        }
        updates.push(update);
    }
}

async fn reopened(client: &Client, session: i64) -> Conversation {
    within_limit(async {
        loop {
            let conversation = client.resume(session).await.unwrap();
            if conversation.joined.updates.is_empty() {
                return conversation;
            }
            drop(conversation);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn wait_until_idle(client: &Client) {
    let waiting = async {
        while client.sessions().await.unwrap()[0].is_working {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within_limit(waiting).await;
}

#[tokio::test]
async fn joining_during_an_answer_misses_and_repeats_nothing() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut first = client.start().await.unwrap();
    ask(&mut first, "count").await;
    fixture.allowed_words.add_permits(2);
    read_text(&mut first, "one two ").await;

    let mut second = client.resume(first.joined.session).await.unwrap();
    assert!(matches!(
        second.joined.updates.as_slice(),
        [
            Update::Started { prompt: Some(prompt), .. },
            Update::Progress(Event::ModelChanged(_)),
            Update::Progress(Event::ContextUsed(_)),
            Update::Progress(Event::Delta(Delta::Text(text))),
        ]
            if prompt == "count" && text == "one two "
    ));
    fixture.allowed_words.add_permits(2);
    let expected = ("three four".to_owned(), Outcome::Finished);
    assert_eq!(read_to_stop(&mut second).await, expected);
    assert_eq!(read_to_stop(&mut first).await, expected);
}

#[tokio::test]
async fn a_delivered_prompt_is_known_to_whoever_joins_next() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    within_limit(conversation.deliver(prompt("first", Mode::Build)))
        .await
        .unwrap();
    let working = client.join(session).await.unwrap();
    assert!(working.joined.updates.iter().any(
        |update| matches!(update, Update::Started { prompt: Some(text), .. } if text == "first")
    ));
    within_limit(working.deliver(prompt("second", Mode::Build)))
        .await
        .unwrap();
    let joined = client.join(session).await.unwrap().joined;
    assert!(
        joined
            .updates
            .contains(&Update::PromptWaiting("second".into()))
    );
}

#[tokio::test]
async fn leaving_right_after_sending_keeps_the_agent_working() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "count").await;
    drop(conversation);
    let listing = async {
        while client.sessions().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within_limit(listing).await;
    assert!(client.sessions().await.unwrap()[0].is_working);

    fixture.allowed_words.add_permits(WORDS.len());
    wait_until_idle(&client).await;
    let listed = client.sessions().await.unwrap();
    assert_eq!(listed[0].summary.last_outcome, Some(Outcome::Finished));
    let again = reopened(&client, session).await;
    assert_eq!(again.joined.last_outcome, Some(Outcome::Finished));
    assert_eq!(
        again.joined.history,
        [
            Event::ModelChanged(MODEL.into()),
            Event::UserMessage("count".into()),
            Event::Delta(Delta::Text(WORDS.concat())),
        ]
    );
}

#[tokio::test]
async fn any_client_can_stop_the_agent_and_everyone_hears_it() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut first = client.start().await.unwrap();
    ask(&mut first, "count").await;
    fixture.allowed_words.add_permits(1);
    read_text(&mut first, "one ").await;
    let mut second = client.resume(first.joined.session).await.unwrap();
    second.cancel().await.unwrap();
    assert_eq!(read_to_stop(&mut first).await.1, Outcome::Cancelled);
    assert_eq!(read_to_stop(&mut second).await.1, Outcome::Cancelled);
}

#[tokio::test]
async fn a_stopped_answer_is_remembered() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "count").await;
    fixture.allowed_words.add_permits(2);
    read_text(&mut conversation, "one two ").await;
    conversation.cancel().await.unwrap();
    read_to_stop(&mut conversation).await;
    drop(conversation);
    fixture.allowed_words.add_permits(100);

    let mut again = reopened(&client, session).await;
    let remembered = "one two\n\n[interrupted before this answer was finished]";
    let expected = [
        Event::ModelChanged(MODEL.into()),
        Event::UserMessage("count".into()),
        Event::Delta(Delta::Text(remembered.into())),
    ];
    assert_eq!(again.joined.history, expected);
    ask(&mut again, "continue").await;
    assert_eq!(read_to_stop(&mut again).await.1, Outcome::Finished);
}

#[tokio::test]
async fn a_client_that_stops_reading_is_dropped_without_hurting_others() {
    let (bursts, burst) = (40, 1_000);
    let fixture = Fixture::with_words(vec!["word ".into(); bursts * burst]).await;
    let client = fixture.client();
    let mut reading = client.start().await.unwrap();
    let mut stuck = client.resume(reading.joined.session).await.unwrap();
    ask(&mut reading, "count").await;
    for _ in 0..bursts {
        fixture.allowed_words.add_permits(burst);
        read_text(&mut reading, &"word ".repeat(burst)).await;
    }
    assert_eq!(read_to_stop(&mut reading).await.1, Outcome::Finished);

    let problem = within_limit(async {
        loop {
            if let Err(problem) = stuck.next().await {
                return problem;
            }
        }
    })
    .await;
    assert!(matches!(problem, ClientError::Closed));
}

#[tokio::test]
async fn a_restart_leaves_the_session_interrupted_until_it_is_continued() {
    let mut fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "count").await;
    fixture.allowed_words.add_permits(1);
    read_text(&mut conversation, "one ").await;
    fixture.crash_and_restart_server().await;

    let listed = client.sessions().await.unwrap();
    assert!(!listed[0].is_working && listed[0].summary.last_outcome.is_none());
    let mut again = client.resume(session).await.unwrap();
    assert_eq!(again.joined.last_outcome, None);
    fixture.allowed_words.add_permits(100);
    ask(&mut again, "continue").await;
    let (text, outcome) = read_to_stop(&mut again).await;
    assert_eq!((text, outcome), (WORDS.concat(), Outcome::Finished));
}

#[tokio::test]
async fn a_failure_and_unread_messages_are_kept_for_whoever_returns() {
    let fixture = Fixture::with_words(vec!["one ".into(), BROKEN_WORD.into()]).await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "count").await;
    fixture.allowed_words.add_permits(1);
    read_text(&mut conversation, "one ").await;
    ask(&mut conversation, "faster").await;
    drop(conversation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.allowed_words.add_permits(1);
    wait_until_idle(&client).await;

    let again = client.resume(session).await.unwrap();
    assert!(matches!(
        again.joined.updates.last(),
        Some(Update::Stopped { outcome: Outcome::Failed(_), unread }) if unread == &["faster"]
    ));
    drop(again);
    let later = reopened(&client, session).await;
    assert!(matches!(
        later.joined.last_outcome,
        Some(Outcome::Failed(_))
    ));
}

#[tokio::test]
async fn sessions_of_other_projects_cannot_be_joined_even_while_open() {
    let fixture = Fixture::new().await;
    let conversation = fixture.client().start().await.unwrap();
    let elsewhere = fixture.client_in("other");
    assert!(matches!(
        elsewhere.resume(conversation.joined.session).await,
        Err(ClientError::Refused(_))
    ));
}

#[tokio::test]
async fn only_one_server_runs_at_a_time() {
    let fixture = Fixture::new().await;
    let home = fixture.root.path();
    assert!(matches!(
        serve(home, &PathBuf::from(home).join("run")).await,
        Err(ServerError::AlreadyRunning)
    ));
}

#[tokio::test]
async fn an_older_server_is_replaced_only_when_no_agent_is_working() {
    let mut fixture = Fixture::new().await;
    let mut client = fixture.client();
    client.build += 1;
    let mut conversation = fixture.client().start().await.unwrap();
    ask(&mut conversation, "count").await;
    fixture.allowed_words.add_permits(1);
    read_text(&mut conversation, "one ").await;
    assert!(
        client
            .resume(conversation.joined.session)
            .await
            .unwrap()
            .is_server_outdated()
    );

    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    let config = fixture.root.path().join(".config/barness/config.toml");
    fs::write(config, "from_a_newer_build = true").unwrap();
    assert!(client.try_connect().await.unwrap().is_none());
    let server = fixture.server.take().unwrap();
    server.work.await.unwrap().unwrap();
    server.runtime.shutdown_background();
}

#[tokio::test]
async fn a_background_command_keeps_its_session_and_the_server_running() {
    let fixture = Fixture::with_words(vec![BACKGROUND_COMMAND.into()]).await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "start it").await;
    fixture.allowed_words.add_permits(1);
    while !matches!(
        next(&mut conversation).await,
        Update::Progress(Event::ToolFinished { .. })
    ) {}
    conversation.cancel().await.unwrap();
    read_to_stop(&mut conversation).await;
    drop(conversation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listed = client.sessions().await.unwrap();
    assert!(listed[0].commands == 1 && !listed[0].is_working && !listed[0].is_waiting);

    let mut newer = fixture.client();
    newer.build += 1;
    let mut again = newer.resume(session).await.unwrap();
    assert!(again.is_server_outdated());
    again.stop_command(1).await.unwrap();
    while !matches!(
        next(&mut again).await,
        Update::Progress(Event::CommandEnded { .. })
    ) {}
    assert!(newer.try_connect().await.unwrap().is_none());
}

#[tokio::test]
async fn the_mode_of_a_session_is_known_to_whoever_joins() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    assert_eq!(conversation.joined.mode(), Mode::Build);
    conversation.send(prompt("look", Mode::Plan)).await.unwrap();
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    let during = client.resume(session).await.unwrap();
    assert!(!during.joined.updates.is_empty());
    assert_eq!(during.joined.mode(), Mode::Plan);
    drop((conversation, during));
    let later = reopened(&client, session).await;
    assert_eq!(later.joined.mode(), Mode::Plan);
}

#[tokio::test]
async fn the_model_of_a_session_is_known_to_whoever_joins() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let project = client.project().await.unwrap();
    assert_eq!(project.default_model, MODEL);
    assert_eq!(project.models, [MODEL, OTHER_MODEL]);
    let mut conversation = client.start().await.unwrap();
    assert_eq!(conversation.joined.model(), MODEL);
    let chosen = Prompt {
        model: OTHER_MODEL.into(),
        ..prompt("count", Mode::Build)
    };
    conversation.send(chosen).await.unwrap();
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    let session = conversation.joined.session;
    let joined = client.join(session).await.unwrap().joined;
    assert_eq!(joined.model(), OTHER_MODEL);
}

#[tokio::test]
async fn a_prompt_for_an_unknown_model_is_kept_and_another_model_can_continue() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    let unknown = Prompt {
        model: "gone".into(),
        ..prompt("count", Mode::Build)
    };
    conversation.send(unknown).await.unwrap();
    let (_, outcome) = read_to_stop(&mut conversation).await;
    assert!(matches!(outcome, Outcome::Failed(problem) if problem.contains("gone")));
    drop(conversation);

    let mut again = reopened(&client, session).await;
    assert_eq!(again.joined.model(), "gone");
    let kept = Event::UserMessage("count".into());
    assert!(again.joined.history.contains(&kept));
    fixture.allowed_words.add_permits(WORDS.len());
    ask(&mut again, "again").await;
    let (text, outcome) = read_to_stop(&mut again).await;
    assert_eq!((text, outcome), (WORDS.concat(), Outcome::Finished));
}

#[tokio::test]
async fn skills_of_the_project_and_the_user_are_described() {
    let fixture = Fixture::new().await;
    for (folder, text) in [
        (
            "project/.agents/skills/review",
            "---\ndescription: a\n---\n",
        ),
        (".config/barness/skills/pdf", "---\ndescription: b\n---\n"),
        (".agents/skills/broken", "nothing"),
    ] {
        let folder = fixture.root.path().join(folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("SKILL.md"), text).unwrap();
    }
    let found = fixture.client().project().await.unwrap().found;
    let names: Vec<&str> = found.skills.iter().map(|skill| &*skill.name).collect();
    assert_eq!(names, ["review", "pdf"]);
    assert!(found.problems[0].contains("broken/SKILL.md"));
}

#[tokio::test]
async fn sessions_of_every_project_are_listed_and_joined_by_number() {
    let fixture = Fixture::new().await;
    let mut conversation = fixture.client().start().await.unwrap();
    let session = conversation.joined.session;
    conversation
        .send(prompt("first", Mode::Plan))
        .await
        .unwrap();
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    drop(conversation);
    let mut other = fixture.client_in("other").start().await.unwrap();
    ask(&mut other, "second").await;
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut other).await;

    let elsewhere = fixture.client_in("other");
    let listed = elsewhere.all_sessions().await.unwrap();
    let projects: Vec<PathBuf> = listed
        .iter()
        .map(|listed| listed.summary.project.clone())
        .collect();
    let root = fixture.root.path().canonicalize().unwrap();
    assert_eq!(projects, [root.join("other"), root.join("project")]);

    let mut joined = elsewhere.join(session).await.unwrap();
    assert_eq!(joined.joined.mode(), Mode::Plan);
    joined.send(prompt("again", Mode::Plan)).await.unwrap();
    while !matches!(next(&mut joined).await, Update::Started { .. }) {}
    drop(joined);
    fixture.allowed_words.add_permits(WORDS.len());
    let watching = reopened(&fixture.client(), session).await;
    let history = &watching.joined.history;
    assert!(history.contains(&Event::UserMessage("again".into())));
    assert!(matches!(
        elsewhere.join(999).await,
        Err(ClientError::Refused(_))
    ));
}

#[tokio::test]
async fn there_is_one_orchestrator_until_a_new_one_is_made() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let first = client.orchestrate(false).await.unwrap().joined.session;
    assert_eq!(
        client.orchestrate(false).await.unwrap().joined.session,
        first
    );
    let second = client.orchestrate(true).await.unwrap().joined.session;
    assert_ne!(second, first);
    assert_eq!(
        client.orchestrate(false).await.unwrap().joined.session,
        second
    );
}

#[tokio::test]
async fn the_orchestrator_can_be_joined_again_after_the_server_restarts() {
    let mut fixture = Fixture::new().await;
    let client = fixture.client();
    let conversation = client.orchestrate(false).await.unwrap();
    let orchestrator = conversation.joined.session;
    fixture.crash_and_restart_server().await;
    let joined = client.join(orchestrator).await.unwrap().joined;
    assert_eq!(joined.session, orchestrator);
    assert!(matches!(
        client.resume(orchestrator).await,
        Err(ClientError::Refused(_))
    ));
}

fn needing_input(history: &[Event]) -> Vec<NeedsInput> {
    history
        .iter()
        .filter_map(|event| match event {
            Event::SessionNeedsInput(needs_input) => Some(needs_input.clone()),
            _ => None,
        })
        .collect()
}

async fn orchestrator_history(client: &Client) -> Vec<Event> {
    let joined = client.orchestrate(false).await.unwrap().joined;
    let updates = joined.updates.into_iter();
    let live = updates.filter_map(|update| match update {
        Update::Progress(event) => Some(event),
        _ => None,
    });
    joined.history.into_iter().chain(live).collect()
}

#[tokio::test]
async fn the_orchestrator_hears_once_when_a_session_needs_input_and_nobody_watches() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    drop(client.orchestrate(false).await.unwrap());
    let mut conversation = client.start().await.unwrap();
    let session = conversation.joined.session;
    ask(&mut conversation, "go").await;
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(needing_input(&orchestrator_history(&client).await).is_empty());

    fixture.allowed_words.add_permits(WORDS.len());
    drop(conversation);
    let expected = NeedsInput {
        session,
        project: fixture.root.path().canonicalize().unwrap().join("project"),
        outcome: Outcome::Finished,
    };
    wait_until_async(async || {
        needing_input(&orchestrator_history(&client).await) == [expected.clone()]
    })
    .await;
    wait_until_async(async || {
        let listed = client.all_sessions().await.unwrap();
        listed.iter().all(|listed| !listed.is_working)
    })
    .await;
    drop(client.join(session).await.unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(needing_input(&orchestrator_history(&client).await).len(), 1);
}

#[tokio::test]
async fn without_an_orchestrator_nobody_is_told() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut conversation = client.start().await.unwrap();
    ask(&mut conversation, "go").await;
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    drop(conversation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listed = client.all_sessions().await.unwrap();
    assert_eq!(listed.len(), 1);
}

async fn wait_until_async(mut is_done: impl AsyncFnMut() -> bool) {
    let waiting = async {
        while !is_done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    within_limit(waiting).await;
}

#[tokio::test]
async fn an_event_keeps_the_mode_of_the_orchestrator() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let mut orchestrator = client.orchestrate(false).await.unwrap();
    orchestrator.send(prompt("plan", Mode::Plan)).await.unwrap();
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut orchestrator).await;
    drop(orchestrator);

    let mut conversation = client.start().await.unwrap();
    ask(&mut conversation, "go").await;
    fixture.allowed_words.add_permits(2 * WORDS.len());
    read_to_stop(&mut conversation).await;
    drop(conversation);
    wait_until_async(async || !needing_input(&orchestrator_history(&client).await).is_empty())
        .await;
    assert_eq!(
        client.orchestrate(false).await.unwrap().joined.mode(),
        Mode::Plan
    );
}

#[tokio::test]
async fn an_earlier_orchestrator_is_not_reported() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    let earlier = client.orchestrate(false).await.unwrap().joined.session;
    drop(client.orchestrate(true).await.unwrap());
    let mut conversation = client.join(earlier).await.unwrap();
    ask(&mut conversation, "go").await;
    fixture.allowed_words.add_permits(WORDS.len());
    read_to_stop(&mut conversation).await;
    drop(conversation);
    fixture.allowed_words.add_permits(WORDS.len());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(needing_input(&orchestrator_history(&client).await).is_empty());
}

async fn tool_output(conversation: &mut Conversation) -> ToolOutput {
    loop {
        if let Update::Progress(Event::ToolFinished { output, .. }) = next(conversation).await {
            return output;
        }
    }
}

async fn wait_for_question(conversation: &mut Conversation) {
    while !matches!(next(conversation).await, Update::Progress(Event::Asked(_))) {}
}

#[tokio::test]
async fn questions_are_asked_only_while_an_interface_attends() {
    let fixture = Fixture::with_words(vec![QUESTION.into()]).await;
    let client = fixture.client();
    let mut attending = client.start().await.unwrap();
    let session = attending.joined.session;
    attending.attend().await.unwrap();
    ask(&mut attending, "go").await;
    fixture.allowed_words.add_permits(1);
    wait_for_question(&mut attending).await;
    attending.answer(vec!["A".into()]).await.unwrap();
    assert_eq!(
        next(&mut attending).await,
        Update::Progress(Event::Answered)
    );
    assert_eq!(tool_output(&mut attending).await.content, "Which one?\n→ A");

    fixture.allowed_words.add_permits(1);
    wait_for_question(&mut attending).await;
    let mut watching = client.join(session).await.unwrap();
    drop(attending);
    let (_, outcome) = read_to_stop(&mut watching).await;
    assert_eq!(outcome, Outcome::Cancelled);

    ask(&mut watching, "again").await;
    fixture.allowed_words.add_permits(1);
    let output = tool_output(&mut watching).await;
    assert!(
        output.content.contains("ask in your answer instead"),
        "{output:?}"
    );
}

#[tokio::test]
async fn a_cancelled_session_does_not_wake_the_orchestrator() {
    let fixture = Fixture::new().await;
    let client = fixture.client();
    drop(client.orchestrate(false).await.unwrap());
    let mut conversation = client.start().await.unwrap();
    ask(&mut conversation, "go").await;
    fixture.allowed_words.add_permits(1);
    read_text(&mut conversation, "one ").await;
    conversation.cancel().await.unwrap();
    read_to_stop(&mut conversation).await;
    drop(conversation);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(needing_input(&orchestrator_history(&client).await).is_empty());
}
