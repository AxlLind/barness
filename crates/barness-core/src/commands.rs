use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::select_all;
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio_util::task::AbortOnDropHandle;

use crate::sandbox::OUTPUT_FOLDER;
use crate::tools::Ending;

const MAX_FILE_BYTES: usize = 100 * 1024 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_millis(250);
const MAX_REPORTED_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackgroundCommand {
    pub number: u64,
    pub script: String,
    pub is_awaited: bool,
    pub ending: Option<Ending>,
    pub took: Option<Duration>,
}

#[derive(Debug)]
pub struct RunningCommand {
    pub number: u64,
    pub is_awaited: bool,
    script: String,
    file: PathBuf,
    output: Arc<Mutex<Output>>,
    has_output: Arc<Notify>,
    reporter: Option<AbortOnDropHandle<()>>,
    took: Arc<OnceLock<Duration>>,
    exit: AbortOnDropHandle<io::Result<Exit>>,
}

impl RunningCommand {
    pub fn start(
        mut command: Command,
        script: &str,
        folder: &Path,
        max_shown_bytes: usize,
    ) -> io::Result<Self> {
        let (number, path, file) = create_output_file(folder)?;
        let (reader, writer) = io::pipe()?;
        let started = Instant::now();
        let child = command
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .kill_on_drop(true)
            .spawn()?;
        let reader = Receiver::from_owned_fd(reader.into())?;
        let output = Arc::new(Mutex::new(Output::new(file, max_shown_bytes)));
        let has_output = Arc::new(Notify::new());
        let took = Arc::new(OnceLock::new());
        let stopwatch = Stopwatch {
            started,
            took: took.clone(),
        };
        let work = tokio::spawn(follow(
            stopwatch,
            ProcessGroup(child),
            reader,
            output.clone(),
            has_output.clone(),
        ));
        Ok(Self {
            number,
            is_awaited: false,
            script: script.into(),
            file: path,
            output,
            has_output,
            reporter: None,
            took,
            exit: AbortOnDropHandle::new(work),
        })
    }

    pub fn report_output(&mut self, report: impl Fn(String) + Send + 'static) {
        let output = self.output.clone();
        let has_output = self.has_output.clone();
        let work = tokio::spawn(async move {
            loop {
                has_output.notified().await;
                let end = lock(&output).end();
                report(end);
                tokio::time::sleep(REPORT_INTERVAL).await;
            }
        });
        self.reporter = Some(AbortOnDropHandle::new(work));
    }

    pub async fn wait(&mut self) -> io::Result<Exit> {
        match (&mut self.exit).await {
            Ok(exit) => exit,
            Err(error) if error.is_cancelled() => Ok(Exit::Stopped),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    pub fn took(&self) -> Option<Duration> {
        self.took.get().copied()
    }

    pub fn output_path(&self) -> String {
        format!("{OUTPUT_FOLDER}/{}.txt", self.number)
    }

    pub fn shown_output(&self) -> String {
        lock(&self.output).shown(&self.output_path())
    }

    pub fn remove_file_if_all_was_shown(&self) {
        if lock(&self.output).omitted == 0 {
            let _ = fs::remove_file(&self.file);
        }
    }
}

struct Stopwatch {
    started: Instant,
    took: Arc<OnceLock<Duration>>,
}

impl Drop for Stopwatch {
    fn drop(&mut self) {
        let _ = self.took.set(self.started.elapsed());
    }
}

struct ProcessGroup(Child);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let leader = self.0.id().and_then(|id| Pid::from_raw(id as i32));
        if let Some(leader) = leader {
            let _ = kill_process_group(leader, Signal::KILL);
        }
    }
}

async fn follow(
    _stopwatch: Stopwatch,
    mut group: ProcessGroup,
    mut reader: Receiver,
    output: Arc<Mutex<Output>>,
    has_output: Arc<Notify>,
) -> io::Result<Exit> {
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer).await? {
            0 => break,
            count => {
                lock(&output).push(&buffer[..count]);
                has_output.notify_one();
            }
        }
    }
    let status = group.0.wait().await?;
    Ok(status.code().map_or_else(
        || Exit::Signal(status.signal().unwrap_or_default()),
        Exit::Code,
    ))
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn create_output_file(folder: &Path) -> io::Result<(u64, PathBuf, File)> {
    let mut number = 1;
    loop {
        let path = folder.join(format!("{number}.txt"));
        match File::create_new(&path) {
            Ok(file) => return Ok((number, path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Default)]
pub struct CommandStopper(Arc<Mutex<HashMap<u64, AbortHandle>>>);

impl CommandStopper {
    fn add(&self, command: &RunningCommand) {
        lock(&self.0).insert(command.number, command.exit.abort_handle());
    }

    pub fn stop(&self, number: u64) {
        if let Some(command) = lock(&self.0).remove(&number) {
            command.abort();
        }
    }
}

#[derive(Default)]
pub struct Commands {
    running: Vec<RunningCommand>,
    exited: VecDeque<(RunningCommand, io::Result<Exit>)>,
    stopper: CommandStopper,
}

impl Commands {
    pub fn count(&self) -> usize {
        self.running.len() + self.exited.len()
    }

    pub fn listed(&self) -> Vec<BackgroundCommand> {
        let exited = self
            .exited
            .iter()
            .map(|(command, exit)| (command, Some(Ending::from(exit))));
        self.running
            .iter()
            .map(|command| (command, None))
            .chain(exited)
            .map(|(command, ending)| BackgroundCommand {
                number: command.number,
                script: command.script.clone(),
                is_awaited: command.is_awaited,
                ending,
                took: command.took(),
            })
            .collect()
    }

    pub fn stopper(&self) -> CommandStopper {
        self.stopper.clone()
    }

    pub fn add(&mut self, command: RunningCommand) {
        self.stopper.add(&command);
        self.running.push(command);
    }

    pub fn has_ended(&self) -> bool {
        let is_finished = |command: &RunningCommand| command.exit.is_finished();
        !self.exited.is_empty() || self.running.iter().any(is_finished)
    }

    pub async fn next(&mut self) -> Option<(RunningCommand, io::Result<Exit>)> {
        if self.count() == 0 {
            return None;
        }
        if self.exited.is_empty() {
            self.next_exit().await;
        }
        self.exited.pop_front()
    }

    pub async fn next_exit(&mut self) {
        if self.running.is_empty() {
            return std::future::pending().await;
        }
        let waiting = self
            .running
            .iter_mut()
            .map(|command| Box::pin(command.wait()));
        let (exit, index, _) = select_all(waiting).await;
        self.exited
            .push_back((self.running.swap_remove(index), exit));
    }

    pub fn stop(&self, number: u64) -> bool {
        let command = self.running.iter().find(|command| command.number == number);
        if let Some(command) = command {
            command.exit.abort();
        }
        command.is_some()
    }
}

#[derive(Debug)]
struct Output {
    file: File,
    free_file_bytes: usize,
    half: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

impl Output {
    fn new(file: File, max_shown_bytes: usize) -> Self {
        Self {
            file,
            free_file_bytes: MAX_FILE_BYTES,
            half: max_shown_bytes / 2,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let saved = &bytes[..bytes.len().min(self.free_file_bytes)];
        self.free_file_bytes = match self.file.write_all(saved) {
            Ok(()) => self.free_file_bytes - saved.len(),
            Err(_) => 0,
        };
        let (head, rest) = bytes.split_at(bytes.len().min(self.half - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..excess);
        self.omitted += excess;
    }

    fn end(&self) -> String {
        let head = match self.omitted {
            0 => &self.head[..],
            _ => &[],
        };
        let kept = head.len() + self.tail.len();
        let skipped = kept.saturating_sub(MAX_REPORTED_BYTES);
        let end: Vec<u8> = head
            .iter()
            .chain(&self.tail)
            .skip(skipped)
            .copied()
            .collect();
        String::from_utf8_lossy(&end).into_owned()
    }

    fn shown(&self, path: &str) -> String {
        let (front, back) = self.tail.as_slices();
        let tail = [front, back].concat();
        if self.omitted == 0 {
            return String::from_utf8_lossy(&[&self.head[..], &tail].concat()).into_owned();
        }
        let saved = match self.free_file_bytes {
            0 => "the first part",
            _ => "all output",
        };
        format!(
            "{}\n[{} bytes omitted; {saved} is in {path}]\n{}",
            String::from_utf8_lossy(&self.head),
            self.omitted,
            String::from_utf8_lossy(&tail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_is_joined_from_both_kept_parts_unless_some_is_missing() {
        for (max_shown_bytes, written, expected) in [
            (8, "abcdef\ng", "abcdef\ng"),
            (8, "abcdefgh\ni\n", "h\ni\n"),
        ] {
            let mut output = Output::new(tempfile::tempfile().unwrap(), max_shown_bytes);
            output.push(written.as_bytes());
            assert_eq!(output.end(), expected);
        }
    }

    #[tokio::test]
    async fn the_time_stops_when_the_command_ends_not_when_that_is_noticed() {
        let folder = tempfile::tempdir().unwrap();
        for (script, is_stopped) in [("sleep 0.1", false), ("sleep 60", true)] {
            let mut shell = Command::new("bash");
            shell.args(["-c", script]);
            let started = Instant::now();
            let mut command = RunningCommand::start(shell, script, folder.path(), 1_000).unwrap();
            assert_eq!(command.took(), None);
            if is_stopped {
                command.exit.abort();
            }
            while !command.exit.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let ended = started.elapsed();
            tokio::time::sleep(Duration::from_millis(50)).await;
            command.wait().await.unwrap();
            let took = command.took().unwrap();
            assert!(took <= ended && (is_stopped || took >= Duration::from_millis(100)));
        }
    }

    #[tokio::test]
    async fn a_noisy_command_is_reported_a_few_times_with_its_end() {
        let folder = tempfile::tempdir().unwrap();
        let script = "for i in $(seq 100); do echo $i; sleep 0.01; done; sleep 0.5";
        let mut shell = Command::new("bash");
        shell.args(["-c", script]);
        let mut command = RunningCommand::start(shell, script, folder.path(), 1_000).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let told = reports.clone();
        command.report_output(move |end| lock(&told).push(end));
        let started = Instant::now();
        command.wait().await.unwrap();
        let most = started.elapsed().as_millis() / REPORT_INTERVAL.as_millis() + 1;
        let reports = lock(&reports);
        assert!(reports.len() > 1 && reports.len() as u128 <= most);
        assert!(reports.last().unwrap().ends_with("99\n100\n"));
    }
}
