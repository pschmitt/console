use std::fs;
use std::os::unix::fs::PermissionsExt;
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
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.dir.path().to_owned()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_console"))
            .current_dir(self.dir.path())
            .env("PATH", path)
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
fn rdp_opens_between_hooks_and_preserves_the_client_status() {
    let fixture = Fixture::new(
        r#"
[consoles.desktop]
type = "rdp"
host = "::1"
username = "operator"
start_command = "echo start >> events"
stop_command = "echo stop >> events"
"#,
    );
    let client = fixture.dir.path().join("xfreerdp");
    fs::write(
        &client,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> events\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
    let output = fixture.run(&["desktop", "--read-only"]);
    assert!(!output.status.success());
    assert!(!fixture.dir.path().join("events").exists());

    let output = fixture.run(&["desktop", "--view", "rdp"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        fixture.events(),
        "start\n/v:[::1]:3389\n/from-stdin\n/u:operator\nstop\n",
    );

    fs::remove_file(fixture.dir.path().join("events")).unwrap();
    let output = fixture.run(&["rdp://operator@[::1]:13389"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        fixture.events(),
        "/v:[::1]:13389\n/from-stdin\n/u:operator\n",
    );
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
