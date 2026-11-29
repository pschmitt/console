use std::process::Command;

#[test]
fn provider_colors_apply_only_to_icons_in_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.toml");
    std::fs::write(
        &path,
        "[consoles.web]\ntype = \"openstack\"\nread_only = true\n",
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

    assert!(listing(&[], "1").contains("\x1b[38;2;236;25;68m\u{e856}\x1b[0m openstack"));
    assert!(listing(&[], "1").contains("\x1b[33m (ro)"));
    let without_icons = listing(&[], "0");
    assert!(without_icons.contains("  openstack  "));
    assert!(!without_icons.contains("\x1b[38;2;236;25;68m"));
    assert_eq!(listing(&["--names"], "1"), "web\n");
    let json = listing(&["--json"], "1");
    assert!(json.starts_with("{\"name\":\"web\",\"type\":\"openstack\","));
    assert!(!json.contains(['\x1b', '\u{e856}']));
}
