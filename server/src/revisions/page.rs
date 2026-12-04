//! Page-only history for agent tooling. Exact paths prevent old names or
//! hidden rename sources from being followed into the caller's result.
use super::{git, read, RevisionStore};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const RESULT_BYTES: usize = 100_000;
const BLOB_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Error {
    Unavailable,
    InvalidPath,
    Missing,
    TooLarge,
    Backend,
}

pub(crate) enum Operation {
    List {
        before: Option<String>,
        limit: usize,
    },
    Read {
        revision: String,
    },
    Diff {
        from: String,
        to: String,
    },
}

struct PageRepo {
    root: PathBuf,
    head: String,
    deadline: Instant,
}

impl PageRepo {
    fn open(store: &RevisionStore) -> Result<Self, Error> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let root = store.repo_root().ok_or(Error::Unavailable)?;
        // Shared ancestor repositories and linked worktrees have a broader
        // object and commit-message scope than this space.
        if root != store.root()
            || root.join(".git/commondir").symlink_metadata().is_ok()
            || root
                .join(".git/objects/info/alternates")
                .symlink_metadata()
                .is_ok()
            || !std::fs::symlink_metadata(root.join(".git"))
                .is_ok_and(|meta| meta.file_type().is_dir())
        {
            return Err(Error::Unavailable);
        }
        let (code, output, _) = git_call(
            &root,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            64,
            deadline,
        )?;
        if code != Some(0) {
            return Err(Error::Unavailable);
        }
        let head = String::from_utf8(output).map_err(|_| Error::Backend)?;
        Ok(Self {
            root,
            head: head.trim().to_owned(),
            deadline,
        })
    }

    fn git_call(&self, args: &[&str], cap: usize) -> Result<(Option<i32>, Vec<u8>, bool), Error> {
        git_call(&self.root, args, cap, self.deadline)
    }

    fn check_revision(&self, revision: &str) -> Result<(), Error> {
        if revision.len() != 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Missing);
        }
        let spec = format!("{revision}^{{commit}}");
        let (code, output, _) = self.git_call(&["rev-parse", "--verify", "--quiet", &spec], 64)?;
        // Refuse tags (including their raw object IDs) and non-commit objects.
        if code != Some(0)
            || !String::from_utf8_lossy(&output)
                .trim()
                .eq_ignore_ascii_case(revision)
        {
            return Err(Error::Missing);
        }
        match self
            .git_call(&["merge-base", "--is-ancestor", revision, &self.head], 16)?
            .0
        {
            Some(0) => Ok(()),
            Some(1) => Err(Error::Missing),
            _ => Err(Error::Backend),
        }
    }

    // A symlink's blob is its target string, which is not page Markdown.
    fn page_exists(&self, path: &str, revision: &str) -> Result<bool, Error> {
        let (code, output, truncated) =
            self.git_call(&["ls-tree", "-z", revision, "--", path], 1024)?;
        if code != Some(0) || truncated {
            return Err(Error::Backend);
        }
        if output.is_empty() {
            return Ok(false);
        }
        match output.split(|b| *b == b' ').next() {
            Some(b"100644" | b"100755") => Ok(true),
            _ => Err(Error::Missing),
        }
    }

    fn history(&self, path: &str, before: Option<&str>, limit: usize) -> Result<Value, Error> {
        let start = match before {
            None => self.head.clone(),
            Some(revision) => {
                self.check_revision(revision)?;
                let parent = format!("{revision}^");
                let (code, _, _) =
                    self.git_call(&["rev-parse", "--verify", "--quiet", &parent], 64)?;
                if code == Some(1) {
                    return Ok(json!({"revisions": [], "next_before": null}));
                }
                if code != Some(0) {
                    return Err(Error::Backend);
                }
                parent
            }
        };
        let count = format!("-n{}", limit + 1);
        let format = "--format=%H%x1f%ct%x1f%an";
        let (code, bytes, truncated) = self.git_call(
            &[
                "log",
                &count,
                format,
                "-z",
                "--first-parent",
                "--no-renames",
                &start,
                "--",
                path,
            ],
            RESULT_BYTES,
        )?;
        if truncated {
            return Err(Error::TooLarge);
        }
        if code != Some(0) {
            return Err(Error::Backend);
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut revisions: Vec<_> = text
            .split('\0')
            .filter_map(|record| read::parse_entry(record))
            .collect();
        let more = revisions.len() > limit;
        revisions.truncate(limit);
        let next = more
            .then(|| revisions.last().map(|row| row.rev.clone()))
            .flatten();
        let rows: Vec<_> = revisions
            .into_iter()
            .map(|entry| {
                json!({
                    "revision": entry.rev,
                    "timestamp": entry.timestamp,
                    "author": entry.author.chars().filter(|ch| !ch.is_control()).take(256).collect::<String>(),
                })
            })
            .collect();
        Ok(json!({"revisions": rows, "next_before": next}))
    }

    fn read(&self, path: &str, revision: &str) -> Result<Value, Error> {
        self.check_revision(revision)?;
        if !self.page_exists(path, revision)? {
            return Err(Error::Missing);
        }
        let spec = format!("{revision}:{path}");
        let (code, bytes, truncated) = self.git_call(&["cat-file", "blob", &spec], BLOB_BYTES)?;
        if truncated {
            return Err(Error::TooLarge);
        }
        if code != Some(0) {
            return Err(Error::Backend);
        }
        let text = String::from_utf8(bytes).map_err(|_| Error::Missing)?;
        Ok(json!({"text": text}))
    }

    fn diff(&self, path: &str, from: &str, to: &str) -> Result<Value, Error> {
        self.check_revision(from)?;
        self.check_revision(to)?;
        let exists_from = self.page_exists(path, from)?;
        let exists_to = self.page_exists(path, to)?;
        if !exists_from && !exists_to {
            return Err(Error::Missing);
        }
        let (code, bytes, truncated) = self.git_call(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--unified=3",
                from,
                to,
                "--",
                path,
            ],
            RESULT_BYTES,
        )?;
        if !truncated && code != Some(0) {
            return Err(Error::Backend);
        }
        let diff = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error) if truncated && error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| Error::Missing)?
            }
            Err(_) => return Err(Error::Missing),
        };
        Ok(json!({"diff": diff, "truncated": truncated}))
    }
}

fn git_call(
    root: &Path,
    args: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<(Option<i32>, Vec<u8>, bool), Error> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(Error::Backend)?;
    git::page_output(root, args, cap, remaining.min(Duration::from_secs(2)))
        .map_err(|_| Error::Backend)
}

pub(crate) fn query(
    store: &RevisionStore,
    path: &str,
    operation: Operation,
) -> Result<Value, Error> {
    if path.len() > 512
        || !path.ends_with(".md")
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.'))
    {
        return Err(Error::InvalidPath);
    }
    let repo = PageRepo::open(store)?;
    match operation {
        Operation::List { before, limit } => repo.history(path, before.as_deref(), limit),
        Operation::Read { revision } => repo.read(path, &revision),
        Operation::Diff { from, to } => repo.diff(path, &from, &to),
    }
}
