use std::fs;
use std::process::{Command, Output};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_console"))
            .current_dir(self.dir.path())
            .env_remove("CONSOLE_PASSWORD")
            .args(["--config", "config.toml"])
            .args(args)
            .output()
            .unwrap()
    }

    fn events(&self) -> String {
        fs::read_to_string(self.dir.path().join("events")).unwrap()
    }
}

#[test]
fn command_console_runs_between_hooks_and_preserves_its_status() {
    let fixture = Fixture::new(
        r#"
[consoles.desktop]
type = "command"
command = "echo open >> events; exit 7"
start_command = "echo start >> events"
stop_command = "echo stop >> events"
"#,
    );
    let output = fixture.run(&["desktop"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(fixture.events(), "start\nopen\nstop\n");
}

#[test]
fn failed_start_runs_cleanup_without_opening_the_console_or_printing_hook_output() {
    let fixture = Fixture::new(
        r#"
[consoles.desktop]
type = "command"
command = "echo open >> events"
start_command = "echo start >> events; echo fixture-marker >&2; exit 5"
stop_command = "echo stop >> events"
"#,
    );
    let output = fixture.run(&["desktop"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("start_command exited with status 5"));
    assert!(!stderr.contains("fixture-marker"));
    assert_eq!(fixture.events(), "start\nstop\n");
}
