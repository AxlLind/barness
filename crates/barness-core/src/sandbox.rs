use std::collections::VecDeque;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::Command;

const RESOURCE_LIMITS: [&str; 3] = ["MemoryMax=8G", "MemorySwapMax=0", "TasksMax=512"];

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("cannot open the project directory: {0}")]
    Project(#[from] io::Error),
    #[error("refusing to use {0} as a project because it contains your home directory")]
    ContainsHome(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    TimedOut,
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
}

impl Sandbox {
    pub fn new(project: &Path, home: &Path) -> Result<Self, SandboxError> {
        let project = project.canonicalize()?;
        let home = home.canonicalize()?;
        if home.starts_with(&project) {
            return Err(SandboxError::ContainsHome(project));
        }
        Ok(Self { project, home })
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub async fn run(
        &self,
        script: &str,
        timeout: Duration,
        max_output_bytes: usize,
    ) -> io::Result<ShellResult> {
        let (reader, writer) = io::pipe()?;
        let mut child = self
            .command(script)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .kill_on_drop(true)
            .spawn()?;
        let mut reader = Receiver::from_owned_fd(reader.into())?;
        let mut output = BoundedOutput::new(max_output_bytes);

        let finished = tokio::time::timeout(timeout, async {
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer).await? {
                    0 => break child.wait().await,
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
                child.kill().await?;
                Exit::TimedOut
            }
        };
        Ok(ShellResult {
            output: output.render(),
            exit,
        })
    }

    fn command(&self, script: &str) -> Command {
        let mut command = Command::new("systemd-run");
        command.args(["--user", "--scope", "--quiet", "--collect"]);
        for limit in RESOURCE_LIMITS {
            command.args(["-p", limit]);
        }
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

        let mut read_only = vec![self.home.join(".cargo/bin"), self.home.join(".rustup")];
        read_only.extend(Path::new("/etc/resolv.conf").canonicalize());
        for path in read_only {
            command.arg("--ro-bind-try").arg(&path).arg(&path);
        }
        command.arg("--bind").arg(&self.project).arg(&self.project);
        command.arg("--chdir").arg(&self.project);
        command.args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
        ]);
        command.arg("--setenv").arg("HOME").arg(&self.home);
        command.args(["--setenv", "LANG", "C.UTF-8", "--setenv", "TERM", "dumb"]);
        command.arg("--setenv").arg("PATH").arg(format!(
            "{}/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            self.home.display()
        ));
        command.args(["--", "bash", "-c", script]);
        command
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
    use std::time::Instant;

    const MAX_OUTPUT_BYTES: usize = 12_000;
    const TIMEOUT: Duration = Duration::from_secs(20);

    fn fixture() -> (tempfile::TempDir, Sandbox) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let sandbox = Sandbox::new(&home.join("project"), &home).unwrap();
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
        assert_eq!(result.exit, Exit::TimedOut);
        assert_eq!(result.output, "before\n");
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!sandbox.project().join("late.txt").exists());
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

    #[test]
    fn a_project_containing_home_is_refused() {
        let (root, sandbox) = fixture();
        for project in [root.path(), sandbox.home.as_path(), Path::new("/")] {
            assert!(matches!(
                Sandbox::new(project, &sandbox.home),
                Err(SandboxError::ContainsHome(_))
            ));
        }
    }
}
