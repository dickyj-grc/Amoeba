//! `amoeba --check-config` runs the real binary: it accepts a good config,
//! refuses a broken one with the reason, and never starts the server.

use std::process::Command;

fn amoeba(config: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_amoeba"))
        .arg("--check-config")
        .env("AMOEBA_CONFIG", config)
        .env(
            "AMOEBA_SERVICES_FILE",
            config.with_file_name("services.json"),
        )
        .env_remove("AMOEBA_BOOTSTRAP")
        .output()
        .expect("runs")
}

// @lat: [[ops#Upgrade#Gateway check flag]]
#[test]
fn check_config_accepts_good_and_refuses_broken_configs() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let users = dir.path().join("users.json");
    std::fs::write(
        &config,
        format!(
            "[auth]\nmode = \"local_jwt\"\njwt_secret = \"0123456789abcdef0123456789abcdef\"\nusers_file = \"{}\"\n",
            users.display()
        ),
    )
    .unwrap();
    let out = amoeba(&config);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("config ok"));

    std::fs::write(&config, "[auth]\nmode = \"bogus\"\n").unwrap();
    let out = amoeba(&config);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("config error"));
}

#[test]
fn unknown_arguments_are_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_amoeba"))
        .arg("--chek-config")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
