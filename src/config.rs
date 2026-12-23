use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Tmux,
    Herdr,
    Rex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub backend: BackendKind,
    /// Open picker directories in the current Rex session instead of switching sessions.
    #[serde(default)]
    pub rex_picker_split: bool,
    #[serde(default = "default_roots")]
    pub roots: Vec<String>,
    #[serde(default = "default_recent_cap")]
    pub recent_cap: usize,
    #[serde(default = "default_worktree_root")]
    pub worktree_root: String,
    #[serde(default = "default_worktree_exclude_prefixes")]
    pub worktree_exclude_prefixes: Vec<String>,
    #[serde(default = "default_run_install_on_create")]
    pub run_install_on_create: bool,
    /// gitignore-style patterns that new worktrees never check out, through a
    /// non-cone sparse checkout.
    #[serde(default)]
    pub checkout_exclude: Vec<String>,
    /// Git glob pathspecs of ignored files, such as generated docs, that
    /// `worktrees prune --merged` may delete with a worktree.
    #[serde(default)]
    pub disposable_ignored_paths: Vec<String>,
    #[serde(default)]
    pub review: ReviewConfig,
}

/// Rules `shirei pr create` applies to review titles and descriptions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    /// Forge hosts whose reviews are private. Reviews on any other host are
    /// public and are checked against the public denylist.
    pub private_hosts: Vec<String>,
    /// Internal names rejected in reviews on public hosts.
    pub public_denylist: Vec<String>,
    /// A change with at most this many changed lines is small.
    pub small_max_changed_lines: usize,
    /// A change with more changed lines than this is large.
    pub large_above_changed_lines: usize,
    /// A change touching at least this many top-level directories is large.
    pub large_min_top_level_dirs: usize,
    /// Prose word budgets of review bodies by change size.
    pub small_max_words: usize,
    pub medium_max_words: usize,
    pub large_max_words: usize,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            private_hosts: Vec::new(),
            public_denylist: Vec::new(),
            small_max_changed_lines: 100,
            large_above_changed_lines: 800,
            large_min_top_level_dirs: 3,
            small_max_words: 80,
            medium_max_words: 200,
            large_max_words: 350,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: BackendKind::default(),
            rex_picker_split: false,
            roots: default_roots(),
            recent_cap: default_recent_cap(),
            worktree_root: default_worktree_root(),
            worktree_exclude_prefixes: default_worktree_exclude_prefixes(),
            run_install_on_create: default_run_install_on_create(),
            checkout_exclude: Vec::new(),
            disposable_ignored_paths: Vec::new(),
            review: ReviewConfig::default(),
        }
    }
}

fn default_roots() -> Vec<String> {
    vec!["~/projects/*".into(), "~".into(), "~/.config".into()]
}

fn default_recent_cap() -> usize {
    20
}

fn default_worktree_root() -> String {
    "~/.local/share/shirei/worktrees".into()
}

fn default_worktree_exclude_prefixes() -> Vec<String> {
    vec!["~/Library/Caches".into()]
}

fn default_run_install_on_create() -> bool {
    true
}

pub fn config_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("SHIREI_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("shirei").join("config.toml"));
        }
    }
    let home = dirs::home_dir().context("could not resolve home dir")?;
    Ok(home.join(".config").join("shirei").join("config.toml"))
}

pub fn load() -> Result<Config> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(Config::default());
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    if input == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_defaults_to_tmux() {
        let config: Config = toml::from_str("").unwrap();
        assert!(matches!(config.backend, BackendKind::Tmux));
    }

    #[test]
    fn backend_accepts_herdr() {
        let config: Config = toml::from_str("backend = \"herdr\"").unwrap();
        assert!(matches!(config.backend, BackendKind::Herdr));
    }

    #[test]
    fn backend_accepts_rex() {
        let config: Config = toml::from_str("backend = \"rex\"").unwrap();
        assert!(matches!(config.backend, BackendKind::Rex));
        assert!(!config.rex_picker_split);
    }

    #[test]
    fn rex_picker_split_is_opt_in() {
        let config: Config = toml::from_str("backend = \"rex\"\nrex_picker_split = true").unwrap();
        assert!(config.rex_picker_split);
    }
}
