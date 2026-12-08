//! Git dependencies (Document 15 §8.9, §8.10; Phase 14 M5).
//!
//! The system `git` is called as a subprocess; nothing from a fetched package is ever run. A git dependency
//! resolves to one exact commit and is kept in a cache of per-commit checkouts:
//!
//! ```text
//! $MTN_HOME/git/checkouts/<slug>-<hash of the url>/<40-hex commit>/     (the files of that commit, no .git)
//!                                                   `-- .mountain-commit (the commit id; written last)
//! $MTN_HOME/git/tmp/                                (work directories, unique per process and call)
//! ```
//!
//! `MTN_HOME` defaults to `$HOME/.mountain`. A checkout that exists and whose marker names its commit needs no
//! git call at all, so a build that is pinned by the lock works offline. Checkouts are made in a unique temporary
//! directory and moved into place with one `rename`; a destination that appeared meanwhile (another `mtnc`) is
//! fine. A checkout without a valid marker (half written, damaged) is removed and rebuilt.
//!
//! Safety: the URL is passed after `--` and may not start with `-`; `GIT_TERMINAL_PROMPT=0` so git never asks
//! for a password; hooks are switched off (`core.hooksPath=/dev/null`); submodules are not fetched.

use crate::package::GitRef;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub const MARKER: &str = ".mountain-commit";

/// Where the cache lives: `$MTN_HOME/git`, default `$HOME/.mountain/git`.
pub fn cache_root() -> Result<PathBuf, String> {
    if let Some(h) = std::env::var_os("MTN_HOME") {
        if !h.is_empty() {
            return Ok(PathBuf::from(h).join("git"));
        }
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h).join(".mountain").join("git")),
        _ => Err("cannot find a place for the git cache: neither MTN_HOME nor HOME is set; set MTN_HOME to a directory".to_string()),
    }
}

fn hash_url(url: &str) -> String {
    // FNV-1a, 64 bit: stable across runs and machines
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn slug(url: &str) -> String {
    let tail = url.trim_end_matches('/').rsplit(|c| c == '/' || c == ':' || c == '\\').next().unwrap_or("repo");
    let tail = tail.trim_end_matches(".git");
    let s: String = tail.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let s: String = s.chars().take(40).collect();
    if s.is_empty() {
        "repo".to_string()
    } else {
        s
    }
}

fn checkouts_dir(cache: &Path, url: &str) -> PathBuf {
    cache.join("checkouts").join(format!("{}-{}", slug(url), hash_url(url)))
}

/// Is `dir` a complete checkout of `commit`?
fn checkout_valid(dir: &Path, commit: &str) -> bool {
    match std::fs::read_to_string(dir.join(MARKER)) {
        Ok(t) => t.trim() == commit && dir.join("mountain.toml").is_file(),
        Err(_) => false,
    }
}

fn is_full_commit(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<Output, String> {
    let mut c = Command::new("git");
    c.arg("-c").arg("core.hooksPath=/dev/null").arg("-c").arg("advice.detachedHead=false").arg("-c").arg("protocol.ext.allow=never");
    c.args(args);
    c.env("GIT_TERMINAL_PROMPT", "0");
    c.env("GIT_ASKPASS", "true");
    c.env("GCM_INTERACTIVE", "never");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        c.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.stdin(std::process::Stdio::null());
    match c.output() {
        Ok(o) => Ok(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("the `git` program was not found; install git (or put it on PATH) to use git dependencies".to_string())
        }
        Err(e) => Err(format!("could not run `git`: {}", e)),
    }
}

fn stderr_text(o: &Output) -> String {
    let t = String::from_utf8_lossy(&o.stderr).trim().to_string();
    let lines: Vec<&str> = t.lines().filter(|l| !l.trim().is_empty()).collect();
    let shown: Vec<&str> = lines.iter().take(4).cloned().collect();
    let mut s = shown.join(" / ");
    if lines.len() > 4 {
        s.push_str(" / ...");
    }
    if s.is_empty() {
        "no message".to_string()
    } else {
        s
    }
}

/// `git ls-remote`: the commit a name points to (the peeled commit of an annotated tag).
fn ls_remote(url: &str, pattern: &str) -> Result<Vec<(String, String)>, String> {
    let o = run_git(&["ls-remote", "--", url, pattern], None)?;
    if !o.status.success() {
        return Err(format!("`git ls-remote` failed: {}", stderr_text(&o)));
    }
    Ok(String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (c, r) = (it.next()?, it.next()?);
            Some((c.to_string(), r.to_string()))
        })
        .collect())
}

fn find_commit(url: &str, reference: &GitRef) -> Result<Option<String>, String> {
    match reference {
        GitRef::Default => {
            let v = ls_remote(url, "HEAD")?;
            Ok(v.into_iter().find(|(_, r)| r == "HEAD").map(|(c, _)| c))
        }
        GitRef::Branch(b) => {
            let want = format!("refs/heads/{}", b);
            Ok(ls_remote(url, &want)?.into_iter().find(|(_, r)| *r == want).map(|(c, _)| c))
        }
        GitRef::Tag(t) => {
            let want = format!("refs/tags/{}", t);
            let peeled = format!("{}^{{}}", want);
            let v = ls_remote(url, &format!("{}*", want))?;
            if let Some((c, _)) = v.iter().find(|(_, r)| *r == peeled) {
                return Ok(Some(c.clone()));
            }
            Ok(v.into_iter().find(|(_, r)| *r == want).map(|(c, _)| c))
        }
        GitRef::Rev(_) => Ok(None),
    }
}

/// A build that was interrupted (Ctrl-C, a killed process) leaves its work directory in `tmp/`. Directories that
/// have not been touched for an hour cannot belong to a running build and are removed; younger ones are left alone
/// (another process may be using them).
fn sweep_stale(cache: &Path) {
    let Ok(rd) = std::fs::read_dir(cache.join("tmp")) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() > 3600).unwrap_or(false);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn unique_tmp(cache: &Path) -> Result<PathBuf, String> {
    sweep_stale(cache);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let d = cache.join("tmp").join(format!("{}-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst), nanos));
    std::fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {}", d.display(), e))?;
    Ok(d)
}

/// Clones `url`, checks out `target` (a commit id, abbreviated or full; resolved to the full id), removes `.git`,
/// writes the marker and moves the result to `dest_parent/<full commit>`. Returns the full commit.
fn fetch_checkout(cache: &Path, url: &str, target: &str, dest_parent: &Path) -> Result<String, String> {
    let tmp = unique_tmp(cache)?;
    let result = (|| -> Result<String, String> {
        let work = tmp.join("clone");
        let o = run_git(&["clone", "--quiet", "--no-checkout", "--no-hardlinks", "--", url, &work.to_string_lossy()], None)?;
        if !o.status.success() {
            return Err(format!("`git clone` of {} failed: {}", url, stderr_text(&o)));
        }
        let spec = format!("{}^{{commit}}", target);
        let o = run_git(&["rev-parse", "--verify", "--quiet", &spec], Some(&work))?;
        let full = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !o.status.success() || !is_full_commit(&full) {
            return Err(format!("the repository {} has no commit `{}`", url, target));
        }
        let dest = dest_parent.join(&full);
        if checkout_valid(&dest, &full) {
            return Ok(full);
        }
        let o = run_git(&["checkout", "--quiet", "--detach", &full], Some(&work))?;
        if !o.status.success() {
            return Err(format!("`git checkout` of {} failed: {}", &full[..8], stderr_text(&o)));
        }
        std::fs::remove_dir_all(work.join(".git")).map_err(|e| format!("cannot clean the checkout: {}", e))?;
        std::fs::write(work.join(MARKER), format!("{}\n", full)).map_err(|e| format!("cannot write the checkout marker: {}", e))?;
        std::fs::create_dir_all(dest_parent).map_err(|e| format!("cannot create {}: {}", dest_parent.display(), e))?;
        if dest.exists() && !checkout_valid(&dest, &full) {
            let _ = std::fs::remove_dir_all(&dest);
        }
        match std::fs::rename(&work, &dest) {
            Ok(()) => {}
            Err(e) => {
                // another mtnc was faster: fine if its checkout is complete
                if !checkout_valid(&dest, &full) {
                    return Err(format!("cannot move the checkout into the cache ({}): {}", dest.display(), e));
                }
            }
        }
        Ok(full)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// A resolved git dependency.
#[derive(Debug, Clone)]
pub struct Checkout {
    pub commit: String,
    pub dir: PathBuf,
}

/// Resolves `url` + `reference` to one exact commit and makes sure its checkout is in the cache. `pinned` is the
/// commit recorded in `mountain.lock` for an unchanged manifest entry: it is used as is (no question to the
/// remote). Errors are plain sentences (the caller adds the dependency and manifest line).
pub fn resolve(url: &str, reference: &GitRef, pinned: Option<&str>) -> Result<Checkout, String> {
    if url.is_empty() || url.starts_with('-') {
        return Err(format!("the git URL `{}` is not valid (it may not be empty or start with `-`)", url));
    }
    let cache = cache_root()?;
    let parent = checkouts_dir(&cache, url);
    // 1. the commit is known (lock, or a full `rev`) and already checked out: no git call at all
    let known: Option<String> = match (pinned, reference) {
        (Some(c), _) if is_full_commit(c) => Some(c.to_string()),
        (_, GitRef::Rev(r)) if is_full_commit(r) => Some(r.clone()),
        _ => None,
    };
    if let Some(c) = &known {
        let dir = parent.join(c);
        if checkout_valid(&dir, c) {
            return Ok(Checkout { commit: c.clone(), dir });
        }
        if dir.exists() {
            // half written or damaged: rebuild
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    // 2. which commit?
    let target: String = match (&known, reference) {
        (Some(c), _) => c.clone(),
        (None, GitRef::Rev(r)) => {
            // an abbreviation: an existing checkout of this repository may answer without the network
            let mut hits: Vec<String> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&parent) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().to_string();
                    if n.starts_with(r.as_str()) && checkout_valid(&e.path(), &n) {
                        hits.push(n);
                    }
                }
            }
            if hits.len() == 1 {
                let c = hits.remove(0);
                let dir = parent.join(&c);
                return Ok(Checkout { commit: c, dir });
            }
            r.clone()
        }
        (None, _) => match find_commit(url, reference)? {
            Some(c) => c,
            None => {
                let what = match reference {
                    GitRef::Default => "default branch (HEAD)".to_string(),
                    GitRef::Branch(b) => format!("branch `{}`", b),
                    GitRef::Tag(t) => format!("tag `{}`", t),
                    GitRef::Rev(r) => format!("commit `{}`", r),
                };
                return Err(format!("the repository {} has no {}", url, what));
            }
        },
    };
    // 3. fetch it
    std::fs::create_dir_all(&cache).map_err(|e| format!("cannot create the git cache {}: {}", cache.display(), e))?;
    let full = fetch_checkout(&cache, url, &target, &parent)?;
    Ok(Checkout { dir: parent.join(&full), commit: full })
}
