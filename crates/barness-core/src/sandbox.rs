use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{fs, io};

use cap_std::fs::{Dir, MetadataExt};
use tokio::process::Command;

use crate::commands::RunningCommand;
use crate::config::SandboxConfig;
use crate::skills::{personal_skill_around, personal_skills};

pub const OUTPUT_FOLDER: &str = "/output";
pub const SOCKET: &str = "barness.sock";
const CHECK_MOUNTS: &str = include_str!("check_mounts.sh");
const SAVED_OUTPUTS: &str = ".local/share/barness/output";
const SERVER_FOLDER: &str = "/run/barness";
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

#[derive(Debug, Clone, PartialEq)]
pub struct ServerAccess {
    pub socket: PathBuf,
    pub program: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    project: PathBuf,
    home: PathBuf,
    outputs: PathBuf,
    config: SandboxConfig,
    access: Access,
    server: Option<ServerAccess>,
}

struct SkillMount {
    source: PathBuf,
    destination: PathBuf,
    identity: String,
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
            server: None,
        })
    }

    pub fn read_only(self) -> Self {
        Self {
            access: Access::ReadOnly,
            ..self
        }
    }

    pub fn with_server(self, server: ServerAccess) -> Self {
        Self {
            server: Some(server),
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

    pub fn personal_skill(&self, path: &Path) -> Option<(Dir, PathBuf)> {
        if path.starts_with(&self.project) {
            return None;
        }
        personal_skill_around(&self.home, path)
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub fn start(&self, script: &str, max_shown_bytes: usize) -> io::Result<RunningCommand> {
        fs::create_dir_all(&self.outputs)?;
        RunningCommand::start(self.command(script), script, &self.outputs, max_shown_bytes)
    }

    fn skill_mounts(&self) -> Vec<SkillMount> {
        personal_skills(&self.home)
            .filter_map(|(folder, skill)| {
                let metadata = skill.ok()?.dir_metadata().ok()?;
                let source = folder.canonicalize().ok()?;
                let mut folders = self.config.read_only.iter();
                let is_mounted = folders.any(|mounted| folder.starts_with(mounted));
                let destination = if is_mounted { source.clone() } else { folder };
                (!destination.starts_with(&self.project)).then(|| SkillMount {
                    source,
                    destination,
                    identity: format!("{}:{}", metadata.dev(), metadata.ino()),
                })
            })
            .collect()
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
        let skills = self.skill_mounts();
        for SkillMount {
            source,
            destination,
            ..
        } in &skills
        {
            command.arg("--ro-bind-try").arg(source).arg(destination);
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
        let mut path = OsString::new();
        let server = self.server.as_ref().filter(|_| self.access == Access::Full);
        if let Some(ServerAccess { socket, program }) = server {
            let folder = Path::new(SERVER_FOLDER);
            command
                .arg("--ro-bind")
                .arg(socket)
                .arg(folder.join(SOCKET));
            command
                .arg("--ro-bind")
                .arg(program)
                .arg(folder.join("bin/barness"));
            path.push(folder.join("bin"));
            path.push(":");
        }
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
        if server.is_some() {
            command.args(["--setenv", "XDG_RUNTIME_DIR", SERVER_FOLDER]);
        }
        command.args(["--setenv", "LANG", "C.UTF-8", "--setenv", "TERM", "dumb"]);
        for folder in &self.config.path {
            path.push(folder);
            path.push(":");
        }
        path.push(SYSTEM_PATH);
        command.arg("--setenv").arg("PATH").arg(path);
        command.args(["--", "bash", "-c", CHECK_MOUNTS, "bash", script]);
        for skill in skills {
            command.arg(skill.destination).arg(skill.identity);
        }
        command
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agent::tests::within_limit;
    use crate::commands::Exit;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    const MAX_OUTPUT_BYTES: usize = 12_000;

    pub(crate) fn fixture() -> (tempfile::TempDir, Sandbox) {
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
    async fn a_linked_skill_inside_a_mounted_folder_does_not_break_commands() {
        let (_root, mut sandbox) = fixture();
        let source = sandbox.home.join("elsewhere");
        let skills = sandbox.home.join(".agents/skills");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(skills.join("plain")).unwrap();
        fs::write(source.join("SKILL.md"), "linked").unwrap();
        fs::write(skills.join("plain/SKILL.md"), " plain").unwrap();
        symlink(&source, skills.join("linked")).unwrap();
        sandbox.config.read_only = vec![sandbox.home.join(".agents")];
        let script = "cat ~/.agents/skills/linked/SKILL.md ~/.agents/skills/plain/SKILL.md";
        let expected = ("linked plain".into(), Exit::Code(0));
        assert_eq!(run(&sandbox, script).await, expected);
    }

    #[tokio::test]
    async fn a_command_does_not_run_when_a_skill_folder_was_swapped() {
        let (_root, sandbox) = fixture();
        let source = sandbox.project().join("skill");
        let private = sandbox.home.join("private");
        let skills = sandbox.home.join(".agents/skills");
        for folder in [&source, &private, &skills] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(source.join("SKILL.md"), "skill").unwrap();
        fs::write(private.join("SKILL.md"), "private").unwrap();
        symlink(&source, skills.join("linked")).unwrap();
        let script = "cat ~/.agents/skills/linked/SKILL.md";
        assert_eq!(run(&sandbox, script).await.0, "skill");
        let command = sandbox.command(script);
        fs::rename(&source, sandbox.project().join("moved")).unwrap();
        symlink(&private, &source).unwrap();
        fs::create_dir_all(&sandbox.outputs).unwrap();
        let mut command =
            RunningCommand::start(command, script, &sandbox.outputs, MAX_OUTPUT_BYTES).unwrap();
        assert_eq!(command.wait().await.unwrap(), Exit::Code(1));
        let output = command.shown_output();
        assert!(output.contains("was replaced"), "{output}");
    }

    #[tokio::test]
    async fn only_a_sandbox_with_server_access_reaches_the_server() {
        let (root, sandbox) = fixture();
        let socket = root.path().join("server.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let program = root.path().join("program");
        fs::write(&program, "#!/bin/sh\necho program $XDG_RUNTIME_DIR\n").unwrap();
        fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let script = "test -S \"$XDG_RUNTIME_DIR/barness.sock\" && barness";
        assert_ne!(run(&sandbox, script).await.1, Exit::Code(0));
        let server = sandbox.with_server(ServerAccess { socket, program });
        let expected = ("program /run/barness\n".into(), Exit::Code(0));
        assert_eq!(run(&server, script).await, expected);
        assert_ne!(run(&server.read_only(), script).await.1, Exit::Code(0));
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
    async fn commands_do_not_see_the_environment_of_the_server() {
        let (_root, sandbox) = fixture();
        let (names, _) = run(&sandbox, "compgen -e").await;
        let names: Vec<&str> = names.lines().collect();
        assert_eq!(names, ["HOME", "LANG", "PATH", "PWD", "SHLVL", "TERM"]);
    }

    #[tokio::test]
    async fn a_command_cannot_use_more_memory_than_configured() {
        let (_root, mut sandbox) = fixture();
        let script = "head -c 200M /dev/zero | tail -c 200M > /dev/null";
        assert_eq!(run(&sandbox, script).await.1, Exit::Code(0));
        sandbox.config.memory = "64M".into();
        assert_ne!(run(&sandbox, script).await.1, Exit::Code(0));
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
        let ran = within_limit(run(&sandbox, "sleep 60 & echo done")).await;
        assert_eq!(ran, expected);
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
