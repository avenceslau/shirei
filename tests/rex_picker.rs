#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Picker {
    _temp: TempDir,
    root: PathBuf,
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

impl Picker {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let config = root.join("config.toml");
        let state = root.join("state");
        let bin = root.join("bin");
        let log = root.join("rex.log");
        let folder = root.join("project with spaces");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&folder).unwrap();
        // Any rex command other than these fails.
        executable(
            &bin.join("rex"),
            r#"#!/bin/sh
case "$1 $2 $3" in
  "block inspect block:picker") printf '{"session_id":"session:picker","block":{}}'; exit ;;
  "block inspect block:origin") printf '{"session_id":"session:origin","block":{}}'; exit ;;
  "block inspect "*) echo "block target not found" >&2; exit 3 ;;
  "ls --json ") printf '{"sessions":[{"session_id":"session:origin","label":"origin"},{"session_id":"session:picker","label":"picker"}]}'; exit ;;
  "session inspect "*) printf '{"windows":[]}'; exit ;;
  split*|window*) ;;
  *) exit 99 ;;
esac
printf '%s\n' "$@" >> "$SHIREI_TEST_REX_LOG"
exit "${SHIREI_TEST_REX_EXIT:-0}"
"#,
        );
        executable(
            &bin.join("fzf"),
            // Mimics `--expect`: the accepting key, empty for Enter, precedes the row.
            "#!/bin/sh\nif [ \"${SHIREI_TEST_CANCEL:-0}\" = 1 ]; then exit 130; fi\nprintf '%s\\n' \"$SHIREI_TEST_KEY\"\nhead -n 1\n",
        );
        let picker = Self {
            _temp: temp,
            root,
            config,
            state,
            bin,
            log,
            folder,
        };
        picker.write_config(&picker.folder.to_string_lossy());
        picker
    }

    fn write_config(&self, root: &str) {
        fs::write(
            &self.config,
            format!(
                "backend = \"rex\"\nrex_picker_split = true\nroots = [{}]\n",
                toml::Value::String(root.to_string())
            ),
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut command = self.shirei();
        command.arg("pick");
        command
    }

    /// Runs Shirei with the environment of a Rex 1.0 terminal, which has no
    /// `REX_SESSION`.
    fn shirei(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shirei"));
        command
            .current_dir(&self.root)
            .env("SHIREI_CONFIG", &self.config)
            .env("SHIREI_STATE_DIR", &self.state)
            .env("SHIREI_TEST_REX_LOG", &self.log)
            .env("SHIREI_TEST_REX_EXIT", "0")
            .env("SHIREI_TEST_CANCEL", "0")
            .env("SHIREI_TEST_KEY", "")
            .env_remove("REX_SESSION")
            .env("REX_BLOCK", "block:picker")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        command
    }

    fn assert_success(&self, output: &Output) {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn folder_selection_opens_a_split_without_switching_or_creating_sessions() {
    let picker = Picker::new();
    let output = picker.command().output().unwrap();
    picker.assert_success(&output);
    assert_eq!(
        fs::read_to_string(&picker.log).unwrap(),
        format!(
            "split\n--session\nsession:picker\n--block\nblock:picker\n--split\nright\n--cwd\n{}\n--json\n",
            picker.folder.display()
        )
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(picker.state.join("state.json")).unwrap()).unwrap();
    assert_eq!(state["recent"][0]["path"], picker.folder.to_str().unwrap());
}

#[test]
fn alt_enter_opens_the_split_below_the_given_block() {
    let picker = Picker::new();
    let output = picker
        .command()
        .args(["--split-beside", "block:origin"])
        .env("SHIREI_TEST_KEY", "alt-enter")
        .output()
        .unwrap();
    picker.assert_success(&output);
    assert_eq!(
        fs::read_to_string(&picker.log).unwrap(),
        format!(
            "split\n--session\nsession:origin\n--block\nblock:origin\n--split\nbelow\n--cwd\n{}\n--json\n",
            picker.folder.display()
        )
    );
}

#[test]
fn alt_t_opens_the_folder_in_a_new_tab() {
    let picker = Picker::new();
    let output = picker
        .command()
        .args(["--split-beside", "block:origin"])
        .env("SHIREI_TEST_KEY", "alt-t")
        .output()
        .unwrap();
    picker.assert_success(&output);
    assert_eq!(
        fs::read_to_string(&picker.log).unwrap(),
        format!(
            "window\nnew\n--session\nsession:origin\n--cwd\n{}\n--json\n",
            picker.folder.display()
        )
    );
}

#[test]
fn split_mode_requires_a_rex_terminal() {
    let picker = Picker::new();
    let output = picker.command().env_remove("REX_BLOCK").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("inside a Rex terminal"));
    assert!(!picker.log.exists());
}

#[test]
fn a_closed_anchor_block_is_reported() {
    let picker = Picker::new();
    let output = picker
        .command()
        .args(["--split-beside", "block:closed"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("block target not found"));
    assert!(!picker.log.exists());
}

#[test]
fn rex_session_is_used_when_the_block_cannot_be_inspected() {
    let picker = Picker::new();
    let output = picker
        .command()
        .env("REX_SESSION", "session:environment")
        .env("REX_BLOCK", "block:uninspectable")
        .output()
        .unwrap();
    picker.assert_success(&output);
    assert_eq!(
        fs::read_to_string(&picker.log).unwrap(),
        format!(
            "split\n--session\nsession:environment\n--block\nblock:uninspectable\n--split\nright\n--cwd\n{}\n--json\n",
            picker.folder.display()
        )
    );
}

#[test]
fn the_blocks_session_takes_precedence_over_rex_session() {
    let picker = Picker::new();
    let output = picker
        .command()
        .env("REX_SESSION", "session:environment")
        .output()
        .unwrap();
    picker.assert_success(&output);
    assert!(fs::read_to_string(&picker.log)
        .unwrap()
        .starts_with("split\n--session\nsession:picker\n"));
}

#[test]
fn sessions_marks_the_session_of_the_current_block() {
    let picker = Picker::new();
    let output = picker.shirei().arg("sessions").output().unwrap();
    picker.assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(lines[0].starts_with("  origin"), "{stdout}");
    assert!(lines[1].starts_with("* picker"), "{stdout}");
}

#[test]
fn sessions_are_listed_when_the_current_block_is_gone() {
    let picker = Picker::new();
    let output = picker
        .shirei()
        .arg("sessions")
        .env("REX_BLOCK", "block:closed")
        .output()
        .unwrap();
    picker.assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 2, "{stdout}");
    assert!(!stdout.contains('*'), "{stdout}");
}

#[test]
fn split_failure_does_not_record_the_directory_as_recent() {
    let picker = Picker::new();
    let output = picker
        .command()
        .env("SHIREI_TEST_REX_EXIT", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rex split"));
    assert!(!picker.state.join("state.json").exists());
}

#[test]
fn cancelling_the_picker_does_not_open_a_split() {
    let picker = Picker::new();
    let output = picker
        .command()
        .env("SHIREI_TEST_CANCEL", "1")
        .output()
        .unwrap();
    picker.assert_success(&output);
    assert!(!picker.log.exists());
    assert!(!picker.state.join("state.json").exists());
}

#[test]
fn cancelling_before_fzf_reads_every_row_is_not_an_error() {
    let picker = Picker::new();
    let projects = picker.root.join("projects");
    // More rows than a pipe buffer holds, so writing them outlives the cancelled fzf.
    for index in 0..2000 {
        fs::create_dir_all(projects.join(format!("project-{index:04}"))).unwrap();
    }
    picker.write_config(&format!("{}/*", projects.display()));

    let output = picker
        .command()
        .env("SHIREI_TEST_CANCEL", "1")
        .output()
        .unwrap();

    picker.assert_success(&output);
    assert!(!picker.log.exists());
}
