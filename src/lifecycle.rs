use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::campaign;
use crate::errors::EstateError;
use crate::frontmatter::{self, Value};
use crate::herdrcli;
use crate::paths::expand;
use crate::progress;
use crate::worktree_sync;

const LAND_ATTEMPTS: usize = 4;
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const SKIP_DIRS: [&str; 3] = [".git", "node_modules", "target"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Retire,
    Flag,
    Keep,
}

impl Class {
    fn label(self) -> &'static str {
        match self {
            Class::Retire => "RETIRE",
            Class::Flag => "FLAG",
            Class::Keep => "KEEP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub address: String,
    pub class: Class,
    pub idle: Option<Duration>,
    pub reason: String,
}

#[derive(Debug)]
pub struct Estate {
    pub name: String,
    pub root: PathBuf,
    pub campaigns: PathBuf,
    pub rel: String,
    pub ref_name: String,
    pub branch: String,
}

#[derive(Debug)]
pub struct Sidecar {
    pub name: String,
    pub address: String,
    pub fm: BTreeMap<String, Value>,
    pub worktree: Option<PathBuf>,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = worktree_sync::git(dir, args, GIT_TIMEOUT)
        .ok_or_else(|| format!("git {} timed out or did not start", args.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn git_succeeds(dir: &Path, args: &[&str]) -> bool {
    git(dir, args).is_ok()
}

pub fn load_estate(estates: &toml::Table, name: &str) -> Result<Estate, EstateError> {
    let root = campaign::estate_root(estates, name)?;
    let campaigns = campaign::campaigns_dir(estates, name)?;
    let rel = campaigns
        .strip_prefix(&root)
        .map_err(|_| {
            EstateError::Config(format!(
                "estate '{name}': campaigns dir {} is not inside its root",
                campaigns.display()
            ))
        })?
        .to_string_lossy()
        .into_owned();
    let (ref_name, branch) = default_ref(&root).ok_or_else(|| {
        EstateError::Config(format!(
            "estate '{name}': {} has no origin default branch (origin/HEAD, origin/main or origin/master)",
            root.display()
        ))
    })?;
    Ok(Estate {
        name: name.to_string(),
        root,
        campaigns,
        rel,
        ref_name,
        branch,
    })
}

fn default_ref(root: &Path) -> Option<(String, String)> {
    if let Ok(head) = git(
        root,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        let r = head.trim().to_string();
        if let Some(b) = r.strip_prefix("origin/") {
            return Some((r.clone(), b.to_string()));
        }
    }
    ["main", "master"].into_iter().find_map(|b| {
        let r = format!("origin/{b}");
        git_succeeds(root, &["rev-parse", "--verify", "--quiet", &r]).then(|| (r, b.to_string()))
    })
}

pub fn fetch(est: &Estate) -> Result<(), EstateError> {
    git(&est.root, &["fetch", "origin"]).map_err(EstateError::Protocol)?;
    Ok(())
}

pub fn load_sidecar(est: &Estate, name: &str) -> Option<Sidecar> {
    let md = est.campaigns.join(name).join("campaign.md");
    let text = match worktree_sync::upstream_file(&est.root, &md, false) {
        Some((text, _)) => text,
        None => std::fs::read_to_string(md).ok()?,
    };
    let fm = frontmatter::parse_frontmatter(&text);
    if !campaign::is_sidecar(name, &fm) {
        return None;
    }
    let worktree = fm
        .get("worktree")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let p = expand(s);
            if p.is_absolute() {
                p
            } else {
                est.root.join(p)
            }
        })
        .or_else(|| Some(campaign::sidecar_worktree(&est.root, name)));
    Some(Sidecar {
        name: name.to_string(),
        address: format!("{}/{name}", est.name),
        fm,
        worktree,
    })
}

/// A sidecar launches in `<root>/.claude/worktrees/<name>`, cut from origin's
/// default branch when absent, so its writes never land in the shared root.
pub fn ensure_sidecar_worktree(campaign: &campaign::Campaign) -> Result<(), EstateError> {
    let wd = &campaign.workdir;
    let parts: Vec<_> = wd.components().rev().take(3).collect();
    let is_sidecar_dir = parts.len() == 3
        && parts[1].as_os_str() == "worktrees"
        && parts[2].as_os_str() == ".claude";
    if !is_sidecar_dir || wd.is_dir() {
        return Ok(());
    }
    let root = wd
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or_else(|| EstateError::Config(format!("no repo root above {}", wd.display())))?;
    let (ref_name, _) = default_ref(root).ok_or_else(|| {
        EstateError::Config(format!(
            "{}: no origin default branch to cut {} from",
            root.display(),
            wd.display()
        ))
    })?;
    let _ = git(root, &["fetch", "origin"]);
    let path = wd.to_string_lossy().into_owned();
    let branch = format!("sidecar/{}", campaign.name);
    let made = git(root, &["worktree", "add", "-b", &branch, &path, &ref_name])
        .or_else(|_| git(root, &["worktree", "add", &path, &branch]))
        .or_else(|_| git(root, &["worktree", "add", "--detach", &path, &ref_name]));
    made.map_err(EstateError::Protocol)?;
    progress::step(&format!(
        "{}: created worktree {path} from {ref_name}",
        campaign.address
    ));
    Ok(())
}

fn origin_campaign_names(est: &Estate) -> Vec<String> {
    let Ok(listing) = git(
        &est.root,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &est.ref_name,
            "--",
            &est.rel,
        ],
    ) else {
        return Vec::new();
    };
    listing
        .lines()
        .filter_map(|l| l.strip_prefix(&format!("{}/", est.rel)))
        .filter_map(|l| l.strip_suffix("/campaign.md"))
        .filter(|n| !n.contains('/'))
        .map(str::to_string)
        .collect()
}

fn campaign_exists(est: &Estate, name: &str) -> bool {
    est.campaigns.join(name).join("campaign.md").is_file()
        || on_origin(est, &format!("{}/campaign.md", rel_path(est, name)))
}

fn campaign_names(est: &Estate) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&est.campaigns)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("campaign.md").is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.extend(origin_campaign_names(est));
    names.sort();
    names.dedup();
    names
}

fn rel_path(est: &Estate, name: &str) -> String {
    format!("{}/{name}", est.rel)
}

fn safe_relative(p: &str) -> bool {
    let path = Path::new(p);
    !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn on_origin(est: &Estate, path: &str) -> bool {
    git_succeeds(
        &est.root,
        &["cat-file", "-e", &format!("{}:{path}", est.ref_name)],
    )
}

fn worktree_live(sc: &Sidecar) -> Option<&Path> {
    sc.worktree.as_deref().filter(|p| p.is_dir())
}

/// Every failed retire check, as a printable reason. Empty means retirable.
pub fn retire_failures(
    est: &Estate,
    sc: &Sidecar,
    root_dirty: &BTreeMap<String, usize>,
) -> Vec<String> {
    let mut out = Vec::new();
    match campaign::deliverable(&sc.fm) {
        None => out.push("no deliverable in campaign.md".to_string()),
        Some(d) if !safe_relative(&d) => {
            out.push(format!("deliverable {d} is not a repo-relative path"))
        }
        Some(d) if !on_origin(est, &d) => {
            out.push(format!("deliverable {d} is not on {}", est.ref_name))
        }
        Some(_) => {}
    }
    let dir = rel_path(est, &sc.name);
    if !on_origin(est, &dir) {
        out.push(format!("{dir} is not on {}", est.ref_name));
    }
    if on_origin(est, &format!("{}/archive/{}", est.rel, sc.name)) {
        out.push(format!("{}/archive/{} already exists", est.rel, sc.name));
    }
    if let Some(wt) = worktree_live(sc) {
        match git(wt, &["status", "--porcelain", "--untracked-files=all"]) {
            Ok(s) if !s.trim().is_empty() => {
                out.push(format!("worktree {} has uncommitted changes", wt.display()))
            }
            Err(e) => out.push(format!("worktree {} unreadable: {e}", wt.display())),
            Ok(_) => {}
        }
        match git(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes"]) {
            Ok(n) if n.trim() != "0" => out.push(format!(
                "worktree {} has {} commit(s) not on any origin ref",
                wt.display(),
                n.trim()
            )),
            Err(e) => out.push(format!("worktree {} unreadable: {e}", wt.display())),
            Ok(_) => {}
        }
    }
    if let Some(n) = root_dirty.get(&sc.name) {
        out.push(format!(
            "{n} modified or untracked path(s) under {dir} at the root checkout"
        ));
    }
    out
}

/// Paths git reports dirty under the campaigns dir at the root, counted per campaign.
pub fn root_dirty(est: &Estate) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let Ok(text) = git(
        &est.root,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            &est.rel,
        ],
    ) else {
        return counts;
    };
    let prefix = format!("{}/", est.rel);
    for line in text.lines() {
        let raw = line.get(3..).unwrap_or("");
        let path = raw.rsplit(" -> ").next().unwrap_or(raw).trim_matches('"');
        if let Some(rest) = path.strip_prefix(&prefix) {
            if let Some(name) = rest.split('/').next() {
                *counts.entry(name.to_string()).or_insert(0) += 1;
            }
        }
    }
    counts
}

fn newest_mtime(dir: &Path, budget: &mut usize) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            if *budget == 0 {
                return newest;
            }
            *budget -= 1;
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !SKIP_DIRS.iter().any(|s| e.file_name() == *s) {
                    stack.push(e.path());
                }
            } else if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                newest = Some(newest.map_or(m, |n| n.max(m)));
            }
        }
    }
    newest
}

/// Idle is the time since the latest of two signals: the newest commit on
/// origin's default branch touching the campaign dir, and the newest file
/// mtime in the sidecar's worktree. A sidecar with neither falls back to the
/// newest file mtime in its campaign dir at the root.
pub fn idle_since(est: &Estate, sc: &Sidecar) -> Option<SystemTime> {
    let mut latest: Option<SystemTime> = None;
    let dir = rel_path(est, &sc.name);
    if let Ok(t) = git(
        &est.root,
        &["log", "-1", "--format=%ct", &est.ref_name, "--", &dir],
    ) {
        if let Ok(secs) = t.trim().parse::<u64>() {
            latest = Some(UNIX_EPOCH + Duration::from_secs(secs));
        }
    }
    if let Some(wt) = worktree_live(sc) {
        let mut budget = 200_000;
        if let Some(m) = newest_mtime(wt, &mut budget) {
            latest = Some(latest.map_or(m, |l| l.max(m)));
        }
    }
    if latest.is_none() {
        let mut budget = 50_000;
        latest = newest_mtime(&est.campaigns.join(&sc.name), &mut budget);
    }
    latest
}

fn parent_gap(est: &Estate, sc: &Sidecar) -> Option<String> {
    let parent = sc.fm.get("parent").and_then(|v| v.as_str())?;
    let parent = parent.rsplit('/').next().unwrap_or(parent);
    if campaign_exists(est, parent) {
        None
    } else if est.campaigns.join("archive").join(parent).is_dir() {
        Some(format!("parent campaign {parent} is archived"))
    } else {
        Some(format!("parent campaign {parent} is absent"))
    }
}

pub fn classify(
    est: &Estate,
    sc: &Sidecar,
    now: SystemTime,
    dirty: &BTreeMap<String, usize>,
) -> (Class, Option<Duration>, String) {
    let missing = campaign::missing_contract(&sc.name, &sc.fm);
    if !missing.is_empty() {
        return (
            Class::Flag,
            None,
            format!("no birth contract: missing {}", missing.join(", ")),
        );
    }
    let limit = campaign::idle_limit(&sc.fm).unwrap_or_default();
    let idle = idle_since(est, sc).map(|t| now.duration_since(t).unwrap_or_default());
    let Some(idle_for) = idle else {
        return (
            Class::Flag,
            None,
            "no activity signal to measure idle".to_string(),
        );
    };
    if idle_for < limit {
        return (Class::Keep, idle, "within idle limit".to_string());
    }
    let failures = retire_failures(est, sc, dirty);
    let deliverable_missing = failures
        .iter()
        .any(|f| f.starts_with("deliverable") || f.starts_with("no deliverable"));
    if deliverable_missing {
        return (
            Class::Flag,
            idle,
            "deliverable missing past idle limit".to_string(),
        );
    }
    let mut reasons: Vec<String> = failures;
    if let Some(p) = parent_gap(est, sc) {
        reasons.push(p);
    }
    if reasons.is_empty() {
        (
            Class::Retire,
            idle,
            "deliverable landed, idle past limit".to_string(),
        )
    } else {
        let tag = if reasons.iter().any(|r| r.contains("worktree")) {
            "unpushed work"
        } else if reasons.iter().any(|r| r.contains("root checkout")) {
            "root leftovers"
        } else {
            "blocked"
        };
        (Class::Flag, idle, format!("{tag}: {}", reasons.join("; ")))
    }
}

pub fn sweep_rows(est: &Estate, live: &[String], now: SystemTime) -> Vec<Row> {
    let dirty = root_dirty(est);
    let mut rows = Vec::new();
    let mut on_disk = Vec::new();
    for name in campaign_names(est) {
        let Some(sc) = load_sidecar(est, &name) else {
            continue;
        };
        on_disk.push(sc.address.clone());
        let (class, idle, reason) = classify(est, &sc, now, &dirty);
        rows.push(Row {
            address: sc.address.clone(),
            class,
            idle,
            reason,
        });
    }
    for label in live {
        let Some(name) = label.strip_prefix(&format!("{}/", est.name)) else {
            continue;
        };
        let sidecar_named = campaign::SIDECAR_PREFIXES
            .iter()
            .any(|p| name.starts_with(p));
        if sidecar_named && !on_disk.contains(label) {
            rows.push(Row {
                address: label.clone(),
                class: Class::Flag,
                idle: None,
                reason: "live workspace without a campaign dir".to_string(),
            });
        }
    }
    rows
}

fn fmt_idle(d: Option<Duration>) -> String {
    match d {
        None => "-".to_string(),
        Some(d) => {
            let h = d.as_secs() / 3600;
            if h >= 48 {
                format!("{}d", h / 24)
            } else {
                format!("{h}h")
            }
        }
    }
}

pub fn format_table(rows: &[Row]) -> String {
    let w = rows
        .iter()
        .map(|r| r.address.len())
        .max()
        .unwrap_or(0)
        .max(7);
    let mut out = format!("{:<6}  {:<w$}  {:>5}  REASON\n", "CLASS", "ADDRESS", "IDLE");
    for r in rows {
        out.push_str(&format!(
            "{:<6}  {:<w$}  {:>5}  {}\n",
            r.class.label(),
            r.address,
            fmt_idle(r.idle),
            r.reason
        ));
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn live_labels() -> Vec<String> {
    match herdrcli::workspace_list() {
        Ok(ws) => ws.into_iter().map(|w| w.label).collect(),
        Err(e) => {
            progress::step(&format!("sweep: could not list herdr workspaces: {e}"));
            Vec::new()
        }
    }
}

pub fn sweep(estates: &toml::Table, only: Option<&str>, apply: bool) -> Result<i32, EstateError> {
    let names: Vec<String> = match only {
        Some(n) => vec![n.to_string()],
        None => estates.keys().cloned().collect(),
    };
    let live = live_labels();
    let mut failed = false;
    let mut printed = false;
    for name in names {
        let est = match load_estate(estates, &name) {
            Ok(e) => e,
            Err(e) if only.is_none() => {
                progress::step(&format!("sweep: skipping {name}: {e}"));
                continue;
            }
            Err(e) => return Err(e),
        };
        fetch(&est)?;
        let rows = sweep_rows(&est, &live, SystemTime::now());
        if rows.is_empty() {
            continue;
        }
        printed = true;
        print!("{}", format_table(&rows));
        if apply {
            for r in rows.iter().filter(|r| r.class == Class::Retire) {
                match retire_one(estates, &r.address, false) {
                    Ok(0) => {}
                    Ok(_) | Err(_) => failed = true,
                }
            }
        }
    }
    if !printed {
        println!("no sidecars found");
    }
    Ok(if failed { 1 } else { 0 })
}

pub fn retire(estates: &toml::Table, address: &str, dry_run: bool) -> Result<i32, EstateError> {
    retire_one(estates, address, dry_run)
}

fn retire_one(estates: &toml::Table, address: &str, dry_run: bool) -> Result<i32, EstateError> {
    let (estate_name, name) = crate::config::parse_address(address)?;
    let est = load_estate(estates, &estate_name)?;
    fetch(&est)?;
    let sc = load_sidecar(&est, &name).ok_or_else(|| {
        EstateError::Config(format!("{address} is not a sidecar campaign on disk"))
    })?;
    let failures = retire_failures(&est, &sc, &root_dirty(&est));
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("herdr-estate: {address}: refused: {f}");
        }
        return Ok(1);
    }
    if dry_run {
        println!(
            "{address}: would archive {} and retire",
            rel_path(&est, &name)
        );
        return Ok(0);
    }
    land_archive(&est, &sc)?;
    progress::step(&format!("{address}: archived on {}", est.ref_name));
    if let Err(e) = git(&est.root, &["fetch", "origin"]) {
        progress::step(&format!("{address}: fetch after landing failed: {e}"));
    }
    fast_forward_root(&est);
    remove_worktree(&sc);
    close_workspace(address)?;
    Ok(0)
}

fn fast_forward_root(est: &Estate) {
    let on = git(&est.root, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    if on.trim() == est.branch {
        if let Err(e) = git(&est.root, &["merge", "--ff-only", &est.ref_name]) {
            progress::step(&format!("root checkout not fast-forwarded: {e}"));
        }
    }
}

struct TempWorktree<'a> {
    repo: &'a Path,
    path: PathBuf,
}

impl Drop for TempWorktree<'_> {
    fn drop(&mut self) {
        let p = self.path.to_string_lossy().into_owned();
        let _ = git(self.repo, &["worktree", "remove", "--force", &p]);
        let _ = std::fs::remove_dir_all(&self.path);
        let _ = git(self.repo, &["worktree", "prune"]);
    }
}

fn land_archive(est: &Estate, sc: &Sidecar) -> Result<(), EstateError> {
    let proto = |e: String| EstateError::Protocol(e);
    let tmp = std::env::temp_dir().join(format!(
        "herdr-estate-retire-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let tmp_s = tmp.to_string_lossy().into_owned();
    git(
        &est.root,
        &["worktree", "add", "--detach", &tmp_s, &est.ref_name],
    )
    .map_err(proto)?;
    let guard = TempWorktree {
        repo: &est.root,
        path: tmp.clone(),
    };
    let from = rel_path(est, &sc.name);
    let to = format!("{}/archive/{}", est.rel, sc.name);
    std::fs::create_dir_all(tmp.join(&est.rel).join("archive"))
        .map_err(|e| proto(e.to_string()))?;
    git(&tmp, &["mv", &from, &to]).map_err(proto)?;
    git(
        &tmp,
        &[
            "commit",
            "-m",
            &format!("Archive sidecar campaign {}", sc.name),
        ],
    )
    .map_err(proto)?;
    let refspec = format!("HEAD:refs/heads/{}", est.branch);
    let mut last = String::new();
    for _ in 0..LAND_ATTEMPTS {
        match git(&tmp, &["push", "origin", &refspec]) {
            Ok(_) => {
                drop(guard);
                return Ok(());
            }
            Err(e) => last = e,
        }
        git(&tmp, &["fetch", "origin"]).map_err(proto)?;
        if let Err(e) = git(&tmp, &["rebase", &est.ref_name]) {
            let _ = git(&tmp, &["rebase", "--abort"]);
            return Err(proto(format!(
                "rebase onto {} conflicted, aborted: {e}",
                est.ref_name
            )));
        }
    }
    Err(proto(format!(
        "push did not land after {LAND_ATTEMPTS} attempts: {last}"
    )))
}

fn remove_worktree(sc: &Sidecar) {
    let Some(wt) = worktree_live(sc) else { return };
    let common = git(wt, &["rev-parse", "--git-common-dir"]).unwrap_or_default();
    let gitdir = git(wt, &["rev-parse", "--git-dir"]).unwrap_or_default();
    let abs = |p: &str| std::fs::canonicalize(wt.join(p.trim())).unwrap_or_default();
    if abs(&common) == abs(&gitdir) {
        progress::step(&format!(
            "{}: {} is a main checkout, not a linked worktree; left in place",
            sc.address,
            wt.display()
        ));
        return;
    }
    let branch = git(wt, &["symbolic-ref", "--short", "HEAD"])
        .map(|b| b.trim().to_string())
        .ok();
    let repo = abs(&common);
    let repo_dir = repo.parent().map(Path::to_path_buf).unwrap_or(repo);
    let wt_s = wt.to_string_lossy().into_owned();
    match git(&repo_dir, &["worktree", "remove", &wt_s]) {
        Ok(_) => progress::step(&format!("{}: removed worktree {wt_s}", sc.address)),
        Err(e) => {
            progress::step(&format!("{}: worktree not removed: {e}", sc.address));
            return;
        }
    }
    if let Some(b) = branch {
        match git(&repo_dir, &["branch", "-D", &b]) {
            Ok(_) => progress::step(&format!("{}: removed branch {b}", sc.address)),
            Err(e) => progress::step(&format!("{}: branch not removed: {e}", sc.address)),
        }
    }
}

fn close_workspace(address: &str) -> Result<(), EstateError> {
    let ws = herdrcli::workspace_list()?;
    match ws.iter().find(|w| w.label == address) {
        Some(w) => {
            herdrcli::call_herdr(
                &[
                    "workspace".to_string(),
                    "close".to_string(),
                    w.workspace_id.clone(),
                ],
                true,
            )?;
            progress::step(&format!("{address}: closed workspace {}", w.workspace_id));
        }
        None => progress::step(&format!("{address}: no live workspace to close")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::process::Command;

    const OLD: &str = "2020-01-01T00:00:00Z";

    fn sh(dir: &Path, args: &[&str], date: &str) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Rig {
        _tmp: TempDir,
        root: PathBuf,
        est: Estate,
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn commit_all(root: &Path, date: &str) {
        sh(root, &["add", "-A"], date);
        sh(root, &["commit", "-qm", "x"], date);
        sh(root, &["push", "-q", "origin", "main"], date);
    }

    fn contract(deliverable: &str, limit: &str) -> String {
        format!("---\nparent: boss\ndeliverable: {deliverable}\nidle_limit: {limit}\n---\n")
    }

    fn rig() -> Rig {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin.git");
        let root = tmp.path().join("root");
        sh(
            tmp.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
            OLD,
        );
        sh(tmp.path(), &["clone", "-q", "origin.git", "root"], OLD);
        // retire's own commit takes its identity from the repo; CI has no global one.
        sh(&root, &["config", "user.name", "t"], OLD);
        sh(&root, &["config", "user.email", "t@example.com"], OLD);
        sh(&root, &["checkout", "-q", "-b", "main"], OLD);
        write(&root, "campaigns/boss/campaign.md", "---\n---\n");
        commit_all(&root, OLD);
        let _ = origin;
        let est = Estate {
            name: "home".into(),
            root: root.clone(),
            campaigns: root.join("campaigns"),
            rel: "campaigns".into(),
            ref_name: "origin/main".into(),
            branch: "main".into(),
        };
        Rig {
            _tmp: tmp,
            root,
            est,
        }
    }

    fn add_sidecar(r: &Rig, name: &str, fm: &str, date: &str) {
        write(&r.root, &format!("campaigns/{name}/campaign.md"), fm);
        commit_all(&r.root, date);
    }

    fn sc(r: &Rig, name: &str) -> Sidecar {
        load_sidecar(&r.est, name).unwrap()
    }

    fn failures(r: &Rig, name: &str) -> Vec<String> {
        retire_failures(&r.est, &sc(r, name), &root_dirty(&r.est))
    }

    #[test]
    fn retire_refuses_a_deliverable_not_on_origin() {
        let r = rig();
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        let f = failures(&r, "zz-sidecar-a");
        assert!(
            f.iter()
                .any(|m| m.contains("out/result.md is not on origin/main")),
            "{f:?}"
        );
    }

    #[test]
    fn retire_refuses_a_dirty_worktree() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        let fm = format!(
            "{}worktree: {}\n",
            contract("out/result.md", "1h").trim_end_matches("---\n"),
            r.root.display()
        );
        add_sidecar(&r, "zz-sidecar-a", &format!("{fm}---\n"), OLD);
        write(&r.root, "scratch.txt", "wip");
        let f = failures(&r, "zz-sidecar-a");
        assert!(f.iter().any(|m| m.contains("uncommitted changes")), "{f:?}");
    }

    #[test]
    fn retire_refuses_a_worktree_ahead_of_origin() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        let fm = format!(
            "{}worktree: {}\n---\n",
            contract("out/result.md", "1h").trim_end_matches("---\n"),
            r.root.display()
        );
        add_sidecar(&r, "zz-sidecar-a", &fm, OLD);
        write(&r.root, "more.txt", "m");
        sh(&r.root, &["add", "-A"], OLD);
        sh(&r.root, &["commit", "-qm", "local"], OLD);
        let f = failures(&r, "zz-sidecar-a");
        assert!(
            f.iter().any(|m| m.contains("not on any origin ref")),
            "{f:?}"
        );
    }

    #[test]
    fn retire_refuses_root_leftovers() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        write(&r.root, "campaigns/zz-sidecar-a/notes.md", "stray");
        let f = failures(&r, "zz-sidecar-a");
        assert!(
            f.iter().any(|m| m.contains("at the root checkout")),
            "{f:?}"
        );
    }

    #[test]
    fn retire_lands_the_archive_move_on_origin() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        assert!(failures(&r, "zz-sidecar-a").is_empty());
        land_archive(&r.est, &sc(&r, "zz-sidecar-a")).unwrap();
        sh(&r.root, &["fetch", "-q", "origin"], OLD);
        assert!(on_origin(
            &r.est,
            "campaigns/archive/zz-sidecar-a/campaign.md"
        ));
        assert!(!on_origin(&r.est, "campaigns/zz-sidecar-a/campaign.md"));
    }

    fn land_from_elsewhere(r: &Rig, name: &str, fm: &str) {
        let other = r._tmp.path().join("other");
        sh(r._tmp.path(), &["clone", "-q", "origin.git", "other"], OLD);
        write(&other, &format!("campaigns/{name}/campaign.md"), fm);
        write(&other, "out/result.md", "done");
        sh(&other, &["add", "-A"], OLD);
        sh(&other, &["commit", "-qm", "x"], OLD);
        sh(&other, &["push", "-q", "origin", "main"], OLD);
        sh(&r.root, &["branch", "--set-upstream-to=origin/main"], OLD);
        sh(&r.root, &["fetch", "-q", "origin"], OLD);
        write(&r.root, &format!("campaigns/{name}/sessions.log"), "");
        assert!(!r
            .root
            .join(format!("campaigns/{name}/campaign.md"))
            .exists());
    }

    #[test]
    fn retire_finds_a_sidecar_present_on_origin_but_absent_from_the_root_tree() {
        let r = rig();
        land_from_elsewhere(&r, "zz-sidecar-a", &contract("out/result.md", "1h"));
        let found = sc(&r, "zz-sidecar-a");
        assert!(failures_of(&r, &found)
            .iter()
            .all(|f| !f.contains("not on origin/main")));
    }

    fn failures_of(r: &Rig, sc: &Sidecar) -> Vec<String> {
        retire_failures(&r.est, sc, &BTreeMap::new())
    }

    #[test]
    fn sweep_lists_a_sidecar_present_on_origin_but_absent_from_the_root_tree() {
        let r = rig();
        land_from_elsewhere(&r, "zz-sidecar-a", &contract("out/result.md", "1h"));
        let rows = sweep_rows(&r.est, &[], SystemTime::now());
        assert!(rows.iter().any(|x| x.address == "home/zz-sidecar-a"));
    }

    fn class_of(r: &Rig, name: &str) -> (Class, String) {
        let dirty = root_dirty(&r.est);
        let (c, _, reason) = classify(&r.est, &sc(r, name), SystemTime::now(), &dirty);
        (c, reason)
    }

    #[test]
    fn sweep_retires_a_landed_idle_sidecar() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        assert_eq!(class_of(&r, "zz-sidecar-a").0, Class::Retire);
    }

    #[test]
    fn sweep_flags_a_sidecar_with_no_contract() {
        let r = rig();
        add_sidecar(&r, "zz-sidecar-a", "---\nparent: boss\n---\n", OLD);
        let (c, reason) = class_of(&r, "zz-sidecar-a");
        assert_eq!(c, Class::Flag);
        assert!(reason.contains("no birth contract"), "{reason}");
    }

    #[test]
    fn sweep_flags_root_leftovers_on_an_idle_sidecar() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        write(&r.root, "campaigns/zz-sidecar-a/stray.md", "x");
        let (c, reason) = class_of(&r, "zz-sidecar-a");
        assert_eq!(c, Class::Flag);
        assert!(reason.starts_with("root leftovers"), "{reason}");
    }

    #[test]
    fn sweep_keeps_a_sidecar_within_its_idle_limit() {
        let r = rig();
        write(&r.root, "out/result.md", "done");
        let now = "2099-01-01T00:00:00Z";
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "9999d"), now);
        assert_eq!(class_of(&r, "zz-sidecar-a").0, Class::Keep);
    }

    #[test]
    fn a_sidecar_launches_in_a_worktree_cut_from_origin_and_a_plain_campaign_in_the_root() {
        let r = rig();
        let state = r._tmp.path().join("state");
        let _g = crate::test_support::EnvGuard::set(&[(
            "HERDR_PLUGIN_STATE_DIR",
            state.to_str().unwrap(),
        )]);
        add_sidecar(&r, "zz-sidecar-a", &contract("out/result.md", "1h"), OLD);
        add_sidecar(&r, "plain", "---\n---\n", OLD);
        let estates: toml::Table =
            toml::from_str(&format!("[home]\nroot = {:?}\n", r.root.to_string_lossy())).unwrap();
        let plain = campaign::resolve(&estates, "home/plain").unwrap();
        assert_eq!(plain.workdir, r.root);
        let c = campaign::resolve(&estates, "home/zz-sidecar-a").unwrap();
        let wt = r.root.join(".claude/worktrees/zz-sidecar-a");
        assert_eq!(c.workdir, wt);
        ensure_sidecar_worktree(&c).unwrap();
        assert!(wt.join("campaigns/boss/campaign.md").is_file());
        let head = git(&wt, &["rev-parse", "HEAD"]).unwrap();
        let origin = git(&r.root, &["rev-parse", "origin/main"]).unwrap();
        assert_eq!(head, origin);
    }
}
