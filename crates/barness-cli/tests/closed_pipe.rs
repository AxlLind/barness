use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_closed_pipe_ends_the_command_quietly() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let barness = |action: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_barness"));
        command
            .arg(action)
            .env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .current_dir(&project)
            .stdin(Stdio::null());
        command
    };
    let _server = Server(barness("serve").spawn().unwrap());
    let started = Instant::now();
    while UnixStream::connect(home.path().join("barness.sock")).is_err() {
        assert!(started.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(5));
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = barness("sessions").stdout(writer).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}
