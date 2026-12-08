#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Tab {
    _root_dir: TempDir,
    config: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    folder: PathBuf,
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const LOG_ARGS: &str =
    "printf '%s|' \"$@\" >> \"$SHIREI_TEST_LOG\"\necho >> \"$SHIREI_TEST_LOG\"\n";

impl Tab {
    fn new(backend: &str) -> Self {
        let root_dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root_dir.path()).unwrap();
        let config = root.join("config.toml");
        let bin = root.join("bin");
        let folder = root.join("feature-worktree");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(&config, format!("backend = \"{backend}\"\nroots = []\n")).unwrap();
        executable(
            &bin.join("rex"),
            &format!(
                "#!/bin/sh\n{LOG_ARGS}case \"$1\" in window) printf '%s' '{{\"window_id\":\"window:1\",\"block_ids\":[\"block:7\"],\"revision\":2}}' ;; block) printf '%s' '{{\"session_id\":\"session:from-block\",\"block\":{{\"owner\":null}}}}' ;; esac\n"
            ),
        );
        executable(
            &bin.join("tmux"),
            &format!(
                "#!/bin/sh\n{LOG_ARGS}case \"$1\" in display-message) echo work ;; new-window) echo %5 ;; esac\n"
            ),
        );
        executable(
            &bin.join("herdr"),
            &format!(
                "#!/bin/sh\n{LOG_ARGS}case \"$1\" in tab) printf '%s' '{{\"result\":{{\"root_pane\":{{\"pane_id\":\"p3\"}}}}}}' ;; esac\n"
            ),
        );
        Self {
            _root_dir: root_dir,
            config,
            state: root.join("state"),
            bin,
            log: root.join("calls.log"),
            folder,
        }
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_shirei"))
            .arg("tab")
            .arg(&self.folder)
            .args(args)
            .env("SHIREI_CONFIG", &self.config)
            .env("SHIREI_STATE_DIR", &self.state)
            .env("SHIREI_TEST_LOG", &self.log)
            .env("PATH", path)
            .env_remove("TMUX")
            .env_remove("HERDR_WORKSPACE_ID")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn rex_opens_an_unfocused_window_in_the_current_session_and_types_the_command() {
    let tab = Tab::new("rex");
    let output = tab.run(
        &[("REX_SESSION", "session:test")],
        &["--label", "ABC-1 fix", "--", "pi", "--name", "ABC-1 fix"],
    );

    assert_success(&output);
    let folder = tab.folder.display();
    assert_eq!(
        tab.calls(),
        [
            format!(
                "window|new|--session|session:test|--cwd|{folder}|--focus=false|--json|ABC-1 fix|"
            ),
            "send|--session|session:test|--block|block:7|pi --name 'ABC-1 fix'|".to_string(),
            "send-key|--session|session:test|--block|block:7|enter|".to_string(),
        ]
    );
}

#[test]
fn rex_finds_the_current_session_from_the_block_when_rex_session_is_unset() {
    let tab = Tab::new("rex");
    let output = tab.run(&[("REX_BLOCK", "block:1")], &[]);

    assert_success(&output);
    let calls = tab.calls();
    assert_eq!(calls[0], "block|inspect|block:1|--json|");
    assert!(
        calls[1].starts_with("window|new|--session|session:from-block|"),
        "{calls:?}"
    );
}

#[test]
fn rex_without_a_command_only_opens_the_window() {
    let tab = Tab::new("rex");
    let output = tab.run(&[("REX_SESSION", "session:test")], &[]);

    assert_success(&output);
    let calls = tab.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].ends_with("|--focus=false|--json|feature-worktree|"),
        "{calls:?}"
    );
}

#[test]
fn tmux_opens_a_detached_window_in_the_current_session_and_types_the_command() {
    let tab = Tab::new("tmux");
    let output = tab.run(&[("TMUX", "/tmp/tmux-test,1,0")], &["--", "pi"]);

    assert_success(&output);
    let folder = tab.folder.display();
    assert_eq!(
        tab.calls(),
        [
            "display-message|-p|#{session_name}|".to_string(),
            format!("new-window|-d|-P|-F|#{{pane_id}}|-t|work:|-n|feature-worktree|-c|{folder}|"),
            "send-keys|-t|%5|-l|--|pi|".to_string(),
            "send-keys|-t|%5|Enter|".to_string(),
        ]
    );
}

#[test]
fn herdr_opens_an_unfocused_tab_in_the_current_workspace_and_runs_the_command() {
    let tab = Tab::new("herdr");
    let output = tab.run(
        &[("HERDR_WORKSPACE_ID", "w1")],
        &["--label", "fix", "--", "pi", "--name", "fix"],
    );

    assert_success(&output);
    let folder = tab.folder.display();
    assert_eq!(
        tab.calls(),
        [
            format!("tab|create|--workspace|w1|--cwd|{folder}|--label|fix|--no-focus|"),
            "pane|run|p3|pi --name fix|".to_string(),
        ]
    );
}

#[test]
fn outside_a_session_of_the_configured_backend_it_fails_without_calling_it() {
    let tab = Tab::new("rex");
    let output = tab.run(&[], &["--", "pi"]);

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("must run inside a rex session"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(tab.calls().is_empty());
}
