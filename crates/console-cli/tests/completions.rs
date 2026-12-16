use std::process::Command;

fn complete(words: &[&str], index: usize) -> Vec<String> {
    complete_in("bash", words, index)
}

fn complete_in(shell: &str, words: &[&str], index: usize) -> Vec<String> {
    complete_with(shell, &[], words, index)
}

fn complete_with(shell: &str, env: &[(&str, &str)], words: &[&str], index: usize) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_console"))
        .env_remove("OS_CLOUD")
        .envs(env.iter().copied())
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
    for provider in [
        "command",
        "oci",
        "openstack",
        "pikvm",
        "rdp",
        "scrcpy",
        "vnc",
    ] {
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
        complete(&["open", "--config", path, "web", "--mode", ""], 6),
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

#[test]
fn a_view_flag_limits_the_names_to_consoles_with_that_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.toml");
    std::fs::write(
        &path,
        "[consoles.lab]\ntype = \"vnc\"\n\
         [consoles.web]\ntype = \"openstack\"\nviews = [\"log\"]\n\
         [consoles.shell]\ntype = \"ssh\"\nhost = \"shell.example.com\"\n\
         [consoles.kvm]\ntype = \"pikvm\"\nurl = \"https://kvm.example.com\"\npassword_command = \"false\"\n",
    )
    .unwrap();
    let path = path.to_str().unwrap();
    let names = |flags: &[&str]| {
        let mut words = vec!["--config", path];
        words.extend(flags);
        words.push("");
        complete(&words, words.len())
            .into_iter()
            .map(|line| line.split('\t').next().unwrap_or_default().to_string())
            .filter(|name| ["lab", "web", "shell", "kvm"].contains(&name.as_str()))
            .collect::<Vec<_>>()
    };
    // A PiKVM's graphical view is not VNC.
    assert_eq!(names(&["--vnc"]), ["lab"]);
    assert_eq!(names(&["--pikvm"]), ["kvm"]);
    assert_eq!(names(&["--mode", "pikvm"]), ["kvm"]);
    assert_eq!(names(&["--logs"]), ["web"]);
    assert_eq!(names(&["--mode", "ssh"]), ["shell"]);
    assert_eq!(names(&[]).len(), 4);
}

#[test]
fn os_cloud_completes_the_clouds_of_clouds_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let clouds = dir.path().join("clouds.yaml");
    std::fs::write(
        &clouds,
        "clouds:\n  example-prod:\n    auth:\n      password: secret\n  example-staging:\n    region_name: a\n",
    )
    .unwrap();
    let config = dir.path().join("console.toml");
    std::fs::write(
        &config,
        format!("[defaults]\nclouds_file = \"{}\"\n", clouds.display()),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let words = [
        "tui",
        "--config",
        config,
        "--os-project",
        "lab",
        "--os-cloud",
        "example-",
    ];
    // Names that a real clouds.yaml of the machine will not have.
    assert_eq!(
        complete(&words, words.len()),
        ["example-prod", "example-staging"]
    );
    assert_eq!(
        complete(&["--config", config, "-o", "cloud=example-s"], 4),
        ["cloud=example-staging"]
    );
}

#[test]
fn os_project_completes_the_projects_of_the_last_search() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("console")).unwrap();
    std::fs::write(
        dir.path().join("console/search.json"),
        r#"{"projects":[
            {"cloud":"prod","id":"p1","name":"infra"},
            {"cloud":"prod","id":"p2","name":"lab"},
            {"cloud":"dev","id":"p3","name":"lab"},
            {"cloud":"dev","id":"p4","name":"intern"}]}"#,
    )
    .unwrap();
    let cache = dir.path().to_str().unwrap();
    let names = |cloud: Option<&str>, words: &[&str]| {
        let mut env = vec![("XDG_CACHE_HOME", cache)];
        env.extend(cloud.map(|cloud| ("OS_CLOUD", cloud)));
        complete_with("bash", &env, words, words.len())
            .into_iter()
            .map(|line| line.split('\t').next().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    // Every cloud's, each name once.
    assert_eq!(
        names(None, &["tui", "--os-project", "in"]),
        ["infra", "intern"]
    );
    assert_eq!(names(None, &["--os-project", ""]).len(), 3);
    // Of the --os-cloud cloud, else of $OS_CLOUD.
    assert_eq!(
        names(None, &["--os-cloud", "dev", "--os-project", ""]),
        ["lab", "intern"]
    );
    assert_eq!(names(Some("prod"), &["--os-project", ""]), ["infra", "lab"]);
}

/// An adb server that lists one device to every client, for as long as the
/// test runs. Returns the address the adb client variables name.
fn fake_adb_server() -> [(&'static str, String); 2] {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = [0u8; 64];
            let _ = stream.read(&mut request);
            let body = "SER123 device product:x model:Pixel_8 device:y transport_id:1\n";
            let _ = stream.write_all(format!("OKAY{:04x}{body}", body.len()).as_bytes());
        }
    });
    [
        ("ANDROID_ADB_SERVER_ADDRESS", "127.0.0.1".to_string()),
        ("ANDROID_ADB_SERVER_PORT", port.to_string()),
    ]
}

#[test]
fn android_serials_complete_from_the_adb_server() {
    let env = fake_adb_server();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let names = complete_with("bash", &env, &["--type", "scrcpy", "SER"], 3);
    assert_eq!(names, ["SER123"]);
}

#[test]
fn devices_lists_what_the_adb_server_knows() {
    let env = fake_adb_server();
    let out = Command::new(env!("CARGO_BIN_EXE_console"))
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .arg("devices")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("SERIAL"), "{text}");
    assert!(text.contains("SER123") && text.contains("device") && text.contains("Pixel_8"));
}
