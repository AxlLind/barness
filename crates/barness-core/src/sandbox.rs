use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::{Child, Command};

use crate::config::SandboxConfig;

const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("cannot open the project directory: {0}")]
    Project(#[from] io::Error),
    #[error("sandbox folder {0} in config.toml does not exist")]
    MissingFolder(PathBuf),
    #[error("refusing to use {0} as a project because it contains your home directory")]
    ContainsHome(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    TimedOut(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    Full,
}

#[derive(Debug)]
pub struct ShellResult {
    pub output: String,
    pub exit: Exit,
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    project: PathBuf,
    home: PathBuf,
    config: SandboxConfig,
    access: Access,
}

pub fn find_project(start: &Path, home: &Path) -> PathBuf {
    start
        .ancestors()
        .take_while(|folder| !home.starts_with(folder))
        .find(|folder| folder.join(".git").exists())
        .unwrap_or(start)
        .into()
}

impl Sandbox {
    pub fn new(project: &Path, home: &Path, config: SandboxConfig) -> Result<Self, SandboxError> {
        let project = project.canonicalize()?;
        let home = home.canonicalize()?;
        if home.starts_with(&project) {
            return Err(SandboxError::ContainsHome(project));
        }
        if let Some(missing) = config.read_only.iter().find(|folder| !folder.exists()) {
            return Err(SandboxError::MissingFolder(missing.clone()));
        }
        Ok(Self {
            project,
            home,
            config,
            access: Access::Full,
        })
    }

    pub fn read_only(self) -> Self {
        Self {
            access: Access::ReadOnly,
            ..self
        }
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub async fn run(
        &self,
        script: &str,
        requested_timeout: Duration,
        max_output_bytes: usize,
    ) -> io::Result<ShellResult> {
        let timeout = requested_timeout.min(Duration::from_secs(self.config.max_command_seconds));
        let (reader, writer) = io::pipe()?;
        let child = self
            .command(script)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .kill_on_drop(true)
            .spawn()?;
        let mut group = ProcessGroup(child);
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut output = BoundedOutput::new(max_output_bytes);

        let finished = tokio::time::timeout(timeout, async {
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer).await? {
                    0 => break group.0.wait().await,
                    count => output.push(&buffer[..count]),
                }
            }
        })
        .await;

        let exit = match finished {
            Ok(status) => {
                let status = status?;
                status.code().map_or_else(
                    || Exit::Signal(status.signal().unwrap_or_default()),
                    Exit::Code,
                )
            }
            Err(_) => {
                group.kill();
                group.0.wait().await?;
                Exit::TimedOut(timeout)
            }
        };
        Ok(ShellResult {
            output: output.render(),
            exit,
        })
    }

    fn command(&self, script: &str) -> Command {
        let mut command = Command::new("setsid");
        command.args(["systemd-run", "--user", "--scope", "--quiet", "--collect"]);
        command.arg(format!("--property=MemoryMax={}", self.config.memory));
        command.args(["--property=MemorySwapMax=0", "--property=TasksMax=512"]);
        command.args(["--", "bwrap", "--ro-bind", "/usr", "/usr"]);
        for (target, link) in [
            ("usr/bin", "/bin"),
            ("usr/sbin", "/sbin"),
            ("usr/lib", "/lib"),
            ("usr/lib64", "/lib64"),
        ] {
            command.args(["--symlink", target, link]);
        }
        command.args(["--ro-bind", "/etc", "/etc"]);
        command.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
        command.arg("--dir").arg(&self.home);

        let name_servers = Path::new("/etc/resolv.conf").canonicalize();
        for path in self.config.read_only.iter().chain(name_servers.iter()) {
            command.arg("--ro-bind").arg(path).arg(path);
        }
        let bind = match self.access {
            Access::ReadOnly => "--ro-bind",
            Access::Full => "--bind",
        };
        command.arg(bind).arg(&self.project).arg(&self.project);
        command.arg("--chdir").arg(&self.project);
        command.args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--clearenv",
        ]);
        command.arg("--setenv").arg("HOME").arg(&self.home);
        command.args(["--setenv", "LANG", "C.UTF-8", "--setenv", "TERM", "dumb"]);
        let mut path = OsString::new();
        for folder in &self.config.path {
            path.push(folder);
            path.push(":");
        }
        path.push(SYSTEM_PATH);
        command.arg("--setenv").arg("PATH").arg(path);
        command.args(["--", "bash", "-c", script]);
        command
    }
}

struct ProcessGroup(Child);

impl ProcessGroup {
    fn kill(&self) {
        let leader = self.0.id().and_then(|id| Pid::from_raw(id as i32));
        if let Some(leader) = leader {
            let _ = kill_process_group(leader, Signal::KILL);
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

struct BoundedOutput {
    half: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

impl BoundedOutput {
    fn new(max_bytes: usize) -> Self {
        Self {
            half: max_bytes / 2,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let (head, rest) = bytes.split_at(bytes.len().min(self.half - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..excess);
        self.omitted += excess;
    }

    fn render(mut self) -> String {
        if self.omitted == 0 {
            self.head.extend(self.tail);
            return String::from_utf8_lossy(&self.head).into_owned();
        }
        format!(
            "{}\n[{} bytes omitted]\n{}",
            String::from_utf8_lossy(&self.head),
            self.omitted,
            String::from_utf8_lossy(self.tail.make_contiguous())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::time::Instant;

    const MAX_OUTPUT_BYTES: usize = 12_000;
    const TIMEOUT: Duration = Duration::from_secs(20);

    fn fixture() -> (tempfile::TempDir, Sandbox) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let sandbox = Sandbox::new(&home.join("project"), &home, SandboxConfig::default()).unwrap();
        (root, sandbox)
    }

    #[tokio::test]
    async fn project_is_writable_and_both_streams_are_captured() {
        let (_root, sandbox) = fixture();
        let result = sandbox
            .run(
                "echo hi > made.txt; echo out; echo err >&2; exit 3",
                TIMEOUT,
                MAX_OUTPUT_BYTES,
            )
            .await
            .unwrap();
        assert_eq!(result.output, "out\nerr\n");
        assert_eq!(result.exit, Exit::Code(3));
        let made = fs::read_to_string(sandbox.project().join("made.txt")).unwrap();
        assert_eq!(made, "hi\n");
    }

    #[tokio::test]
    async fn host_files_are_hidden_or_read_only() {
        let (_root, sandbox) = fixture();
        let script = "for path in ../secret /mnt/c /run/docker.sock; do \
                      test -e $path && echo visible $path; done; \
                      for path in /usr/x /etc/x; do \
                      touch $path 2>/dev/null && echo writable $path; done; \
                      echo changed > ../secret; echo checked";
        let result = sandbox
            .run(script, TIMEOUT, MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        assert_eq!(result.output, "checked\n");
        let secret = fs::read_to_string(sandbox.home.join("secret")).unwrap();
        assert_eq!(secret, "secret");
    }

    #[tokio::test]
    async fn timeout_stops_the_command_and_keeps_its_output() {
        let (_root, sandbox) = fixture();
        let script = "echo before; sleep 3; echo late > late.txt";
        let started = Instant::now();
        let result = sandbox
            .run(script, Duration::from_secs(1), MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        assert_eq!(result.exit, Exit::TimedOut(Duration::from_secs(1)));
        assert_eq!(result.output, "before\n");
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!sandbox.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn the_configured_maximum_limits_the_requested_time() {
        let (_root, mut sandbox) = fixture();
        sandbox.config.max_command_seconds = 1;
        let result = sandbox.run("sleep 5", TIMEOUT, MAX_OUTPUT_BYTES).await;
        assert_eq!(result.unwrap().exit, Exit::TimedOut(Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn a_command_stopped_while_it_starts_does_not_escape() {
        let (_root, sandbox) = fixture();
        for delay in (0..50_000).step_by(400) {
            let mut work = Box::pin(sandbox.run("sleep 1; touch escaped", TIMEOUT, 100));
            assert!(futures_util::poll!(&mut work).is_pending());
            std::thread::sleep(Duration::from_micros(delay));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!sandbox.project().join("escaped").exists());
    }

    #[tokio::test]
    async fn commands_have_no_terminal() {
        let (_root, sandbox) = fixture();
        let script = "(: < /dev/tty) 2>/dev/null || echo none";
        let result = sandbox.run(script, TIMEOUT, MAX_OUTPUT_BYTES).await;
        assert_eq!(result.unwrap().output, "none\n");
    }

    #[tokio::test]
    async fn background_processes_end_with_the_command() {
        let (_root, sandbox) = fixture();
        let result = sandbox
            .run("sleep 60 & echo done", TIMEOUT, MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        assert_eq!(result.exit, Exit::Code(0));
        assert_eq!(result.output, "done\n");
    }

    #[tokio::test]
    async fn huge_output_keeps_the_start_and_the_end() {
        let (_root, sandbox) = fixture();
        let result = sandbox
            .run("seq 1 1000000", TIMEOUT, MAX_OUTPUT_BYTES)
            .await
            .unwrap();
        assert!(result.output.starts_with("1\n2\n"));
        assert!(result.output.ends_with("\n1000000\n"));
        assert!(result.output.contains("bytes omitted"));
        assert!(result.output.len() < MAX_OUTPUT_BYTES + 100);
    }

    #[tokio::test]
    async fn configured_folders_are_readable_and_on_the_path() {
        let (_root, mut sandbox) = fixture();
        let folder = sandbox.home.join("tools");
        fs::create_dir(&folder).unwrap();
        symlink("/usr/bin/echo", folder.join("my-tool")).unwrap();
        let script = "my-tool works; touch ~/tools/x 2>/dev/null || echo read-only";
        let hidden = sandbox.run(script, TIMEOUT, MAX_OUTPUT_BYTES).await;
        assert!(hidden.unwrap().output.contains("command not found"));

        sandbox.config.read_only = vec![folder.clone()];
        sandbox.config.path = vec![folder];
        let shown = sandbox.run(script, TIMEOUT, MAX_OUTPUT_BYTES).await;
        assert_eq!(shown.unwrap().output, "works\nread-only\n");
    }

    #[test]
    fn the_project_is_the_repository_unless_that_contains_home() {
        let (_root, sandbox) = fixture();
        let home = &sandbox.home;
        let start = sandbox.project.join("src/deep");
        fs::create_dir_all(&start).unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        assert_eq!(find_project(&start, home), start);
        fs::write(sandbox.project.join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(find_project(&start, home), sandbox.project);
        assert_eq!(find_project(&sandbox.project, home), sandbox.project);
    }

    #[test]
    fn a_missing_configured_folder_is_refused() {
        let (_root, sandbox) = fixture();
        let config = SandboxConfig {
            read_only: vec![sandbox.home.join("missing")],
            ..SandboxConfig::default()
        };
        assert!(matches!(
            Sandbox::new(&sandbox.project, &sandbox.home, config),
            Err(SandboxError::MissingFolder(_))
        ));
    }

    #[test]
    fn a_project_containing_home_is_refused() {
        let (root, sandbox) = fixture();
        for project in [root.path(), sandbox.home.as_path(), Path::new("/")] {
            assert!(matches!(
                Sandbox::new(project, &sandbox.home, SandboxConfig::default()),
                Err(SandboxError::ContainsHome(_))
            ));
        }
    }
}
