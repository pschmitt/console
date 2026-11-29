use std::process::Command;

fn complete(words: &[&str], index: usize) -> Vec<String> {
    complete_in("bash", words, index)
}

fn complete_in(shell: &str, words: &[&str], index: usize) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_console"))
        .env("CONSOLE_COMPLETE", shell)
        .env("CONSOLE_ICONS", "1")
        .env_remove("NO_NERD_FONTS")
        .env("_CLAP_COMPLETE_INDEX", index.to_string())
        .env("_CLAP_IFS", "\n")
        .args(["--", "console"])
        .args(words)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn provider_types_complete_without_a_config_file() {
    let names = complete(&["--type", ""], 2);
    for provider in ["command", "oci", "openstack", "pikvm", "rdp", "vnc"] {
        assert!(names.iter().any(|name| name == provider), "{names:?}");
    }
}

#[test]
fn named_consoles_limit_views_and_provider_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.toml");
    std::fs::write(
        &path,
        "[consoles.web]\ntype = \"openstack\"\nviews = [\"log\"]\n",
    )
    .unwrap();
    let path = path.to_str().unwrap();
    assert_eq!(
        complete(&["open", "--config", path, "web", "--view", ""], 6),
        ["log"]
    );
    assert_eq!(
        complete(&["--type", "oci", "--option", "cl"], 4),
        ["cli_rc_file=", "close_others="]
    );
}

#[test]
fn zsh_provider_completion_keeps_the_insertion_value_plain() {
    let candidates = complete_in("zsh", &["--type", "open"], 2);
    assert_eq!(candidates, ["openstack:\u{e856} openstack"]);
}
