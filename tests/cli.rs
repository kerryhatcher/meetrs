//! End-to-end tests of the `meetrs` binary for the commands that need no audio
//! device or model. Each test gets its own `HOME`, so nothing touches the real
//! `~/.meetrs`, and the environment is set on the child process only.

use assert_cmd::Command;
use std::path::Path;
use tempfile::TempDir;

fn meetrs(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_meetrs"));
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every failure must be a clean error, never a panic.
fn assert_no_panic(out: &std::process::Output) {
    let err = stderr(out);
    assert!(!err.contains("panicked at"), "panicked: {err}");
}

#[test]
fn help_prints_usage_and_succeeds() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path()).arg("--help").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--search"));
}

#[test]
fn version_matches_the_manifest() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path()).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("meetrs {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn unknown_flag_is_an_error_and_starts_nothing() {
    let home = TempDir::new().unwrap();
    for arg in ["--nope", "upload", ""] {
        let out = meetrs(home.path()).arg(arg).output().unwrap();
        assert!(!out.status.success(), "{arg:?} should fail");
        assert_no_panic(&out);
        assert!(stderr(&out).contains("unknown option"), "{arg:?}");
    }
    // Rejected before config::init, so nothing was created.
    assert!(!home.path().join(".meetrs").exists());
}

#[test]
fn search_on_a_fresh_home_creates_config_and_finds_nothing() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path())
        .args(["--search", "budget"])
        .output()
        .unwrap();
    assert_no_panic(&out);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(home.path().join(".meetrs/config.toml").is_file());
}

#[test]
fn malformed_search_query_is_an_error_not_a_panic() {
    let home = TempDir::new().unwrap();
    for query in ["\"unterminated", "AND", "NEAR(", "*"] {
        let out = meetrs(home.path())
            .args(["--search", query])
            .output()
            .unwrap();
        assert_no_panic(&out);
    }
}

#[test]
fn reindex_on_a_fresh_home_succeeds() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path()).arg("--reindex").output().unwrap();
    assert_no_panic(&out);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn reindex_skips_corrupt_session_metadata() {
    let home = TempDir::new().unwrap();
    let rec = home.path().join(".meetrs/recordings");
    for (name, body) in [
        ("2026-01-01T00-00-00", "{ not json"),
        ("2026-01-02T00-00-00", ""),
        ("2026-01-03T00-00-00", "{\"channels\": \"two\"}"),
        ("2026-01-04T00-00-00", "[]"),
    ] {
        std::fs::create_dir_all(rec.join(name)).unwrap();
        std::fs::write(rec.join(name).join("meta.json"), body).unwrap();
    }
    let out = meetrs(home.path()).arg("--reindex").output().unwrap();
    assert_no_panic(&out);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn malformed_config_is_reported_and_left_untouched() {
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".meetrs");
    std::fs::create_dir_all(&dir).unwrap();
    let bad = "this is = = not toml\n[[[";
    std::fs::write(dir.join("config.toml"), bad).unwrap();

    let out = meetrs(home.path())
        .args(["--search", "x"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_no_panic(&out);
    assert_eq!(
        std::fs::read_to_string(dir.join("config.toml")).unwrap(),
        bad
    );
}

#[test]
fn missing_home_is_an_error_not_a_panic() {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_meetrs"));
    let out = cmd.env_clear().args(["--search", "x"]).output().unwrap();
    assert!(!out.status.success());
    assert_no_panic(&out);
}

#[test]
fn compress_with_no_sessions_succeeds() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path()).arg("--compress").output().unwrap();
    assert_no_panic(&out);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn help_text_snapshot() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path()).arg("--help").output().unwrap();
    insta::assert_snapshot!(String::from_utf8_lossy(&out.stdout));
}

#[test]
fn generated_config_template_snapshot() {
    let home = TempDir::new().unwrap();
    let out = meetrs(home.path())
        .args(["--search", "x"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let template = std::fs::read_to_string(home.path().join(".meetrs/config.toml")).unwrap();
    insta::assert_snapshot!(template);
}
