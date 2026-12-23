use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::git;

/// Directories that installs, builds, and tests write and can write again.
const GENERATED_DIRECTORY_NAMES: &[&str] = &[
    ".astro",
    ".cache",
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
    "build",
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
    let mut generated = Vec::new();
    // `--directory` prints a directory without tracked files as one path that
    // ends with a slash.
    for path in list_ignored(worktree, &["--directory"])? {
        let Some(path) = path.strip_suffix('/').map(PathBuf::from) else {
            continue;
        };
        if has_generated_name(&path) && !holds_git_repository(&worktree.join(&path))? {
            generated.push(path);
        }
    }
    Ok(generated)
}

/// An ignored file, relative to the worktree, that no build or install writes
/// again, such as local settings or test results. Files in generated
/// directories and at `disposable` Git glob pathspecs do not count.
pub fn irreplaceable_ignored_file(
    worktree: &Path,
    disposable: &[String],
) -> Result<Option<PathBuf>> {
    let excluded: Vec<String> = disposable
        .iter()
        .map(|pattern| format!(":(exclude,glob){pattern}"))
        .collect();
    let mut arguments = vec!["--", "."];
    arguments.extend(excluded.iter().map(String::as_str));

    for path in list_ignored(worktree, &arguments)? {
        let path = PathBuf::from(path);
        if path.ends_with(".DS_Store") || path.ancestors().any(has_generated_name) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(worktree.join(&path))
            .with_context(|| format!("read {}", path.display()))?;
        // Deleting a link keeps what it points to.
        if !metadata.is_symlink() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Untracked paths that Git ignores, relative to the worktree.
fn list_ignored(worktree: &Path, arguments: &[&str]) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])
        .args(arguments)
        .output()
        .context("failed to run git ls-files")?;
    if !output.status.success() {
        return Err(anyhow!(
            "git ls-files failed in {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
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

/// Some build scripts run `git init` in their output only to apply patches, which
/// leaves a repository without a single object. A `.git` file points to a
/// repository elsewhere, so it counts.
fn holds_git_objects(git_path: &Path) -> Result<bool> {
    if !std::fs::symlink_metadata(git_path)
        .with_context(|| format!("read {}", git_path.display()))?
        .is_dir()
    {
        return Ok(true);
    }
    let mut directories = vec![git_path.join("objects")];
    while let Some(directory) = directories.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read directory {}", directory.display()));
            }
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                return Ok(true);
            }
            directories.push(entry.path());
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
            if entry.file_name() == ".git" && holds_git_objects(&entry.path())? {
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
