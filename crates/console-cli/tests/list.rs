use std::process::Command;

#[test]
fn table_colors_do_not_reach_json_or_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.toml");
    std::fs::write(
        &path,
        "[consoles.web]\ntype = \"openstack\"\nread_only = true\n",
    )
    .unwrap();
    let listing = |format: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_console"))
            .args(["--config", path.to_str().unwrap(), "ls"])
            .args(format)
            .env("FORCE_COLOR", "1")
            .env("CONSOLE_ICONS", "1")
            .env_remove("NO_COLOR")
            .env_remove("NO_NERD_FONTS")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };

    assert!(listing(&[]).contains("\x1b[94m\u{e856} openstack"));
    assert!(listing(&[]).contains("\x1b[33m (ro)"));
    assert_eq!(listing(&["--names"]), "web\n");
    let json = listing(&["--json"]);
    assert!(json.starts_with("{\"name\":\"web\",\"type\":\"openstack\","));
    assert!(!json.contains(['\x1b', '\u{e856}']));
}
