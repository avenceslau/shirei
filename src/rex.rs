use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::Path;
use std::process::{Command, Output};

use crate::session::Session;

const TERMINAL_CREATOR: &str = "com.superlogical.terminal";

#[derive(Deserialize)]
struct ListResponse {
    sessions: Vec<SessionSummary>,
}

#[derive(Deserialize)]
struct SessionSummary {
    session_id: String,
    label: String,
}

#[derive(Deserialize)]
struct SessionView {
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    block_id: String,
    creator_name: String,
}

#[derive(Deserialize)]
struct ProcessResponse {
    foreground: Option<Process>,
    child: Option<Process>,
}

#[derive(Deserialize)]
struct Process {
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct CreateResponse {
    session_id: String,
}

#[derive(Deserialize)]
struct WindowResponse {
    block_ids: Vec<String>,
}

#[derive(Deserialize)]
struct BlockInspectResponse {
    session_id: String,
    block: InspectedBlock,
}

#[derive(Deserialize)]
struct InspectedBlock {
    owner: Option<String>,
}

pub fn list_sessions() -> Result<Vec<Session>> {
    let output = Command::new("rex")
        .args(["ls", "--json"])
        .output()
        .context("failed to run `rex ls`; is rex installed?")?;
    let response: ListResponse = parse_output(output, "rex ls")?;
    let current = current_session_id().ok().flatten();

    response
        .sessions
        .into_iter()
        .map(|summary| {
            let view = inspect_session(&summary.session_id)?;
            let path = session_path(&summary.session_id, &view);
            Ok(Session {
                attached: current.as_deref() == Some(summary.session_id.as_str()),
                id: summary.session_id,
                name: summary.label,
                path,
                units: view.windows.len().try_into().unwrap_or(u32::MAX),
            })
        })
        .collect()
}

pub fn current_session_id() -> Result<Option<String>> {
    session_id_for_block(current_block_id().as_deref())
}

/// Rex 1.0 sets only `REX_BLOCK` in its terminals. Older versions also set
/// `REX_SESSION`, which is used when the block cannot be inspected.
fn session_id_for_block(block: Option<&str>) -> Result<Option<String>> {
    let session_from_environment = std::env::var("REX_SESSION")
        .ok()
        .filter(|id| !id.is_empty());
    let Some(block) = block else {
        return Ok(session_from_environment);
    };

    match inspect_block(block) {
        Ok(response) => Ok(Some(response.session_id)),
        Err(error) => session_from_environment.map(Some).ok_or(error),
    }
}

fn current_block_id() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|id| !id.is_empty())
}

pub fn create_session(name: &str, path: &Path) -> Result<String> {
    let output = Command::new("rex")
        .args(["new", "--json", "--window", "Terminal", "--cwd"])
        .arg(path)
        .arg(name)
        .output()
        .context("failed to run `rex new`; is rex installed?")?;
    let response: CreateResponse = parse_output(output, "rex new")?;
    Ok(response.session_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    SplitRight,
    SplitBelow,
    Tab,
}

/// Open a shell in a split or a new tab of the current session; no Rex.app
/// action or Remote Control is needed.
pub fn open_directory(path: &Path, anchor_block: Option<&str>, placement: Placement) -> Result<()> {
    let anchor_block = anchor_block
        .filter(|block| !block.is_empty())
        .map(str::to_string)
        .or_else(current_block_id);
    let session = session_id_for_block(anchor_block.as_deref())?
        .context("rex_picker_split requires running Shirei inside a Rex terminal")?;
    let direction = match placement {
        Placement::SplitRight => "right",
        Placement::SplitBelow => "below",
        Placement::Tab => return open_window(&session, path),
    };

    let mut command = Command::new("rex");
    command.args(["split", "--session", &session]);
    if let Some(block) = &anchor_block {
        command.args(["--block", block]);
    }
    let output = command
        .args(["--split", direction])
        .arg("--cwd")
        .arg(path)
        .arg("--json")
        .output()
        .context("failed to run `rex split`; is rex installed?")?;
    ensure_success(output, "rex split")
}

fn open_window(session: &str, path: &Path) -> Result<()> {
    let output = Command::new("rex")
        .args(["window", "new", "--session", session, "--cwd"])
        .arg(path)
        .arg("--json")
        .output()
        .context("failed to run `rex window new`; is rex installed?")?;
    ensure_success(output, "rex window new")
}

/// Open a labelled window in `session` without focusing it and type `command`
/// into its shell, so the window stays open as a shell after `command` exits.
pub fn open_unfocused_window(
    session: &str,
    path: &Path,
    label: &str,
    command: Option<&str>,
) -> Result<()> {
    let output = Command::new("rex")
        .args(["window", "new", "--session", session, "--cwd"])
        .arg(path)
        .args(["--focus=false", "--json", label])
        .output()
        .context("failed to run `rex window new`; is rex installed?")?;
    let response: WindowResponse = parse_output(output, "rex window new")?;
    let Some(command) = command else {
        return Ok(());
    };
    let block = response
        .block_ids
        .first()
        .context("rex window new returned no block")?;

    for (subcommand, input) in [("send", command), ("send-key", "enter")] {
        let output = Command::new("rex")
            .args([subcommand, "--session", session, "--block", block, input])
            .output()
            .with_context(|| format!("failed to run `rex {subcommand}`"))?;
        ensure_success(output, &format!("rex {subcommand}"))?;
    }
    Ok(())
}

pub fn select_session(id: &str) -> Result<()> {
    let mut command = Command::new("rex");
    if let Some(client) = current_client() {
        command.args(["--client", &client]);
    }
    let output = command
        .args(["do", "session.select"])
        .arg(format!("session_id={id}"))
        .output()
        .context("failed to run `rex do session.select`; is rex installed?")?;
    ensure_success(output, "rex do session.select")
}

pub fn kill_session(id: &str) -> Result<()> {
    let output = Command::new("rex")
        .args(["kill", id])
        .output()
        .context("failed to run `rex kill`; is rex installed?")?;
    ensure_success(output, "rex kill")
}

pub fn run_in_new_window(session: &str, path: &Path, cmd: &str) -> Result<()> {
    let output = Command::new("rex")
        .args(["window", "new", "--session", session, "--cwd"])
        .arg(path)
        .args([
            "--keep-open",
            "--focus=false",
            "install",
            "--",
            "sh",
            "-lc",
            cmd,
        ])
        .output()
        .context("failed to run `rex window new`; is rex installed?")?;
    ensure_success(output, "rex window new")
}

fn inspect_session(id: &str) -> Result<SessionView> {
    let output = Command::new("rex")
        .args(["session", "inspect", id, "--json"])
        .output()
        .with_context(|| format!("failed to inspect Rex session {id}"))?;
    parse_output(output, "rex session inspect")
}

fn session_path(session: &str, view: &SessionView) -> String {
    view.windows
        .iter()
        .flat_map(|window| &window.layers)
        .flat_map(|layer| &layer.blocks)
        .filter(|block| block.creator_name == TERMINAL_CREATOR)
        .find_map(|block| block_path(session, &block.block_id))
        .unwrap_or_default()
}

fn block_path(session: &str, block: &str) -> Option<String> {
    let output = Command::new("rex")
        .args([
            "block",
            "call",
            "--session",
            session,
            "--block",
            block,
            "process",
        ])
        .output()
        .ok()?;
    let response: ProcessResponse = parse_output(output, "rex block call process").ok()?;
    response
        .foreground
        .and_then(|process| process.cwd)
        .or_else(|| response.child.and_then(|process| process.cwd))
}

fn current_client() -> Option<String> {
    inspect_block(&current_block_id()?).ok()?.block.owner
}

fn inspect_block(block: &str) -> Result<BlockInspectResponse> {
    let output = Command::new("rex")
        .args(["block", "inspect", block, "--json"])
        .output()
        .context("failed to run `rex block inspect`; is rex installed?")?;
    parse_output(output, "rex block inspect")
}

fn parse_output<T: serde::de::DeserializeOwned>(output: Output, command: &str) -> Result<T> {
    if !output.status.success() {
        return Err(command_error(&output, command));
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("invalid JSON from {command}"))
}

fn ensure_success(output: Output, command: &str) -> Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(&output, command))
    }
}

fn command_error(output: &Output, command: &str) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        anyhow!(
            "{command} exited with status {}",
            output.status.code().unwrap_or(-1)
        )
    } else {
        anyhow!("{command} failed: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_contract_deserializes() {
        let response: ListResponse = serde_json::from_str(
            r#"{
                "sessions": [{
                    "session_id": "session:1",
                    "label": "shirei"
                }]
            }"#,
        )
        .unwrap();

        assert_eq!(response.sessions[0].session_id, "session:1");
        assert_eq!(response.sessions[0].label, "shirei");
    }

    #[test]
    fn inspect_contract_deserializes() {
        let view: SessionView = serde_json::from_str(
            r#"{
                "revision": 1,
                "session_id": "session:1",
                "label": "shirei",
                "windows": [{
                    "window_id": "window:1",
                    "layers": [{
                        "layer_id": "layer:1",
                        "kind": "tiled",
                        "blocks": [{
                            "block_id": "block:1",
                            "creator_name": "com.superlogical.terminal",
                            "label": "shell"
                        }]
                    }]
                }]
            }"#,
        )
        .unwrap();

        assert_eq!(view.windows.len(), 1);
        assert_eq!(view.windows[0].layers[0].blocks[0].block_id, "block:1");
    }

    #[test]
    fn block_inspect_contract_deserializes() {
        let response: BlockInspectResponse = serde_json::from_str(
            r#"{
                "session_id": "session:1",
                "block": {
                    "block_id": "block:1",
                    "label": "shell",
                    "window_id": "window:1",
                    "owner": "client:1"
                },
                "api": {}
            }"#,
        )
        .unwrap();

        assert_eq!(response.session_id, "session:1");
        assert_eq!(response.block.owner.as_deref(), Some("client:1"));
    }

    #[test]
    fn window_new_contract_deserializes() {
        let response: WindowResponse = serde_json::from_str(
            r#"{
                "window_id": "window:1",
                "block_ids": ["block:1"],
                "revision": 2
            }"#,
        )
        .unwrap();

        assert_eq!(response.block_ids, ["block:1"]);
    }

    #[test]
    fn process_contract_prefers_foreground_cwd() {
        let response: ProcessResponse = serde_json::from_str(
            r#"{
                "last_exit": null,
                "child": {"name": "login", "cwd": "/tmp/child"},
                "foreground": {"name": "zsh", "cwd": "/tmp/project"}
            }"#,
        )
        .unwrap();

        let path = response
            .foreground
            .and_then(|process| process.cwd)
            .or_else(|| response.child.and_then(|process| process.cwd));
        assert_eq!(path.as_deref(), Some("/tmp/project"));
    }
}
