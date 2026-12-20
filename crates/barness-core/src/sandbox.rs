use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use tokio::process::Command;

use crate::commands::RunningCommand;
use crate::config::SandboxConfig;

pub const OUTPUT_FOLDER: &str = "/output";
const SAVED_OUTPUTS: &str = ".local/share/barness/output";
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
pub enum Access {
    ReadOnly,
    Full,
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    project: PathBuf,
    home: PathBuf,
    outputs: PathBuf,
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
            outputs: home.join(SAVED_OUTPUTS),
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

    pub fn for_session(&self, session: i64) -> Self {
        Self {
            outputs: self.outputs.join(session.to_string()),
            ..self.clone()
        }
    }

    pub fn outputs(&self) -> &Path {
        &self.outputs
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub fn start(&self, script: &str, max_shown_bytes: usize) -> io::Result<RunningCommand> {
        fs::create_dir_all(&self.outputs)?;
        RunningCommand::start(self.command(script), &self.outputs, max_shown_bytes)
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
        command
            .arg("--ro-bind")
            .arg(&self.outputs)
            .arg(OUTPUT_FOLDER);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::wait_until;
    use crate::commands::Exit;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    const MAX_OUTPUT_BYTES: usize = 12_000;

    fn fixture() -> (tempfile::TempDir, Sandbox) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let sandbox = Sandbox::new(&home.join("project"), &home, SandboxConfig::default()).unwrap();
        (root, sandbox)
    }

    async fn run(sandbox: &Sandbox, script: &str) -> (String, Exit) {
        let mut command = sandbox.start(script, MAX_OUTPUT_BYTES).unwrap();
        let exit = command.wait().await.unwrap();
        (command.shown_output(), exit)
    }

    #[tokio::test]
    async fn project_is_writable_and_both_streams_are_captured() {
        let (_root, sandbox) = fixture();
        let script = "echo hi > made.txt; echo out; echo err >&2; exit 3";
        let expected = ("out\nerr\n".into(), Exit::Code(3));
        assert_eq!(run(&sandbox, script).await, expected);
        let made = fs::read_to_string(sandbox.project().join("made.txt")).unwrap();
        assert_eq!(made, "hi\n");
    }

    #[tokio::test]
    async fn host_files_are_hidden_or_read_only() {
        let (_root, sandbox) = fixture();
        let script = "for path in ../secret /mnt/c /run/docker.sock; do \
                      test -e $path && echo visible $path; done; \
                      for path in /usr/x /etc/x /output/x; do \
                      touch $path 2>/dev/null && echo writable $path; done; \
                      echo changed > ../secret; echo checked";
        assert_eq!(run(&sandbox, script).await.0, "checked\n");
        let secret = fs::read_to_string(sandbox.home.join("secret")).unwrap();
        assert_eq!(secret, "secret");
    }

    #[tokio::test]
    async fn dropping_a_command_stops_it() {
        let (_root, sandbox) = fixture();
        let script = "touch started; sleep 1; echo late > late.txt";
        let command = sandbox.start(script, MAX_OUTPUT_BYTES).unwrap();
        let started = sandbox.project().join("started");
        wait_until(|| started.exists()).await;
        drop(command);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!sandbox.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn a_command_stopped_while_it_starts_does_not_escape() {
        let (_root, sandbox) = fixture();
        for delay in (0..50_000).step_by(400) {
            let command = sandbox.start("sleep 1; touch escaped", MAX_OUTPUT_BYTES);
            std::thread::sleep(Duration::from_micros(delay));
            drop(command.unwrap());
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!sandbox.project().join("escaped").exists());
    }

    #[tokio::test]
    async fn commands_have_no_terminal() {
        let (_root, sandbox) = fixture();
        let script = "(: < /dev/tty) 2>/dev/null || echo none";
        assert_eq!(run(&sandbox, script).await.0, "none\n");
    }

    #[tokio::test]
    async fn background_processes_end_with_the_command() {
        let (_root, sandbox) = fixture();
        let expected = ("done\n".into(), Exit::Code(0));
        assert_eq!(run(&sandbox, "sleep 60 & echo done").await, expected);
    }

    #[tokio::test]
    async fn huge_output_is_cut_in_the_middle_but_saved_in_full_for_its_session() {
        let (_root, sandbox) = fixture();
        let sandbox = sandbox.for_session(7);
        let (shown, _) = run(&sandbox, "seq 1 1000000").await;
        assert!(shown.starts_with("1\n2\n") && shown.ends_with("\n1000000\n"));
        assert!(shown.contains("all output is in /output/1.txt"));
        assert!(shown.len() < MAX_OUTPUT_BYTES + 100);

        let script = "wc -l < /output/1.txt";
        assert_eq!(run(&sandbox, script).await.0, "1000000\n");
        let (elsewhere, _) = run(&sandbox.for_session(8), "cat /output/1.txt").await;
        assert_eq!(elsewhere, "");
    }

    #[tokio::test]
    async fn configured_folders_are_readable_and_on_the_path() {
        let (_root, mut sandbox) = fixture();
        let folder = sandbox.home.join("tools");
        fs::create_dir(&folder).unwrap();
        symlink("/usr/bin/echo", folder.join("my-tool")).unwrap();
        let script = "my-tool works; touch ~/tools/x 2>/dev/null || echo read-only";
        let (hidden, _) = run(&sandbox, script).await;
        assert!(hidden.contains("command not found"));

        sandbox.config.read_only = vec![folder.clone()];
        sandbox.config.path = vec![folder];
        assert_eq!(run(&sandbox, script).await.0, "works\nread-only\n");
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
