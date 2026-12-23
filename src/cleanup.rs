use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::git;

/// Directories that installs, builds, and tests write and can write again.
const GENERATED_DIRECTORY_NAMES: &[&str] = &[
    ".astro",
    ".mypy_cache",
    ".next",
    ".nuxt",
    ".nyc_output",
    ".output",
    ".parcel-cache",
    ".pytest_cache",
    ".ruff_cache",
    ".svelte-kit",
    ".turbo",
    ".venv",
    ".vite",
    ".wrangler",
    "__pycache__",
    "coverage",
    "dist",
    "node_modules",
    "target",
];

/// Working directories and open files of the current user's processes. A
/// terminal tab counts through its shell, whose working directory is listed.
pub struct PathsInUse(Vec<PathBuf>);

impl PathsInUse {
    pub fn read() -> Result<Self> {
        let user = Command::new("id")
            .arg("-u")
            .output()
            .context("failed to run id -u")?;
        let output = Command::new("lsof")
            .args(["-n", "-P", "-F", "n", "-u"])
            .arg(String::from_utf8_lossy(&user.stdout).trim())
            // Other locales make lsof escape non-ASCII characters in paths.
            .env("LC_ALL", "C.UTF-8")
            .output()
            .context("failed to run lsof, which shows the worktrees that are in use")?;
        // lsof exits with 1 when it cannot read some process, so only its
        // output tells whether it worked: it starts with a process id.
        if !output.stdout.starts_with(b"p") {
            return Err(anyhow!(
                "lsof listed no processes: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(Self(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| line.strip_prefix("n/"))
                .map(|path| Path::new("/").join(path))
                .collect(),
        ))
    }

    /// `directory` must be canonical, as the paths lsof prints are.
    pub fn any_inside(&self, directory: &Path) -> bool {
        self.0.iter().any(|path| path.starts_with(directory))
    }
}

/// Whether the worktree had no commit, checkout, or file change for `period`.
/// Generated directories are not searched; only their own timestamps count.
pub fn is_idle_for(worktree: &Path, period: Duration) -> Result<bool> {
    let Some(cutoff) = SystemTime::now().checked_sub(period) else {
        return Ok(false);
    };
    if last_head_change(worktree)?.is_some_and(|changed| changed >= cutoff) {
        return Ok(false);
    }

    let mut directories = vec![worktree.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let entries = std::fs::read_dir(&directory)
            .with_context(|| format!("read directory {}", directory.display()))?;
        for entry in entries {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let path = entry.path();
            if metadata.is_dir() && !has_generated_name(&path) {
                directories.push(path);
            } else if metadata.modified()? >= cutoff {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// When a commit, checkout, or reset last moved HEAD, or `None` when Git's
/// garbage collection expired every reflog entry. The time comes from the entry
/// because garbage collection also rewrites the reflog file.
fn last_head_change(worktree: &Path) -> Result<Option<SystemTime>> {
    let entries = git::run_git_lines(
        worktree,
        &[
            "log",
            "--walk-reflogs",
            "--max-count=1",
            "--date=unix",
            "--format=%gd",
            "HEAD",
        ],
    )?;
    let Some(entry) = entries.first() else {
        return Ok(None);
    };
    // `HEAD@{1766450000}`
    let seconds = entry
        .trim_start_matches("HEAD@{")
        .trim_end_matches('}')
        .parse()
        .with_context(|| format!("parse reflog time {entry:?}"))?;
    Ok(Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)))
}

/// Generated directories Git ignores and that hold no tracked file, relative to
/// the worktree. One inside another ignored directory, such as test results,
/// is left out, and so is one that holds a clone, whose commits may exist
/// nowhere else.
pub fn generated_directories(worktree: &Path) -> Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])
        .output()
        .context("failed to run git ls-files")?;
    if !output.status.success() {
        return Err(anyhow!(
            "git ls-files failed in {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut generated = Vec::new();
    for path in String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|path| path.strip_suffix('/'))
        .map(PathBuf::from)
        .filter(|path| has_generated_name(path))
    {
        if !holds_git_repository(&worktree.join(&path))? {
            generated.push(path);
        }
    }
    Ok(generated)
}

/// Whether another repository was cloned inside the worktree, where its commits
/// may exist nowhere else.
pub fn holds_nested_repository(worktree: &Path) -> Result<bool> {
    let entries = std::fs::read_dir(worktree)
        .with_context(|| format!("read directory {}", worktree.display()))?;
    for entry in entries {
        let entry = entry?;
        // The worktree's own `.git` is a file.
        if entry.file_type()?.is_dir() && holds_git_repository(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn holds_git_repository(directory: &Path) -> Result<bool> {
    let mut directories = vec![directory.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let entries = std::fs::read_dir(&directory)
            .with_context(|| format!("read directory {}", directory.display()))?;
        for entry in entries {
            let entry = entry?;
            if entry.file_name() == ".git" {
                return Ok(true);
            }
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(false)
}

fn has_generated_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        GENERATED_DIRECTORY_NAMES
            .iter()
            .any(|generated| name == *generated)
    })
}
