use std::process::Command;

#[test]
fn table_presents_provider_colors_and_view_labels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.toml");
    std::fs::write(
        &path,
        r#"
[consoles.web]
type = "openstack"
read_only = true

[consoles.z-kvm]
type = "pikvm"
url = "https://kvm.example.test"
username = "operator"
password_command = "false"
"#,
    )
    .unwrap();
    let listing = |format: &[&str], icons: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_console"))
            .args(["--config", path.to_str().unwrap(), "ls"])
            .args(format)
            .env("FORCE_COLOR", "1")
            .env("CONSOLE_ICONS", icons)
            .env_remove("NO_COLOR")
            .env_remove("NO_NERD_FONTS")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };

    let table = listing(&[], "1");
    assert!(table.starts_with("\x1b[1mNAME"));
    assert!(table.contains("\x1b[2mmjpeg\x1b[0m"));
    assert!(table.contains("\x1b[38;2;236;25;68m\u{e856}\x1b[0m openstack"));
    assert!(table.contains("\x1b[33m (ro)"));
    let without_icons = listing(&[], "0");
    assert!(without_icons.contains("  openstack  "));
    assert!(!without_icons.contains("\x1b[38;2;236;25;68m"));
    assert_eq!(listing(&["--names"], "1"), "web\nz-kvm\n");
    let json = listing(&["--json"], "1");
    assert!(json.starts_with("{\"name\":\"web\",\"type\":\"openstack\","));
    assert!(!json.contains(['\x1b', '\u{e856}']));
}
