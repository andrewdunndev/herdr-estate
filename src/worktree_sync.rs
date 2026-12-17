use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const READ_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    NotAWorktree,
    UpToDate,
    FastForwarded(u64),
    Skipped(String),
}

pub(crate) fn git(dir: &Path, args: &[&str], timeout: Duration) -> Option<Output> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(dir, args, Duration::from_secs(30))?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn target_ref(dir: &Path) -> Option<String> {
    if let Some(up) = git_ok(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]) {
        return Some(up);
    }
    if let Some(head) = git_ok(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        return Some(head);
    }
    ["origin/main", "origin/master"]
        .into_iter()
        .find(|r| git_ok(dir, &["rev-parse", "--verify", "--quiet", r]).is_some())
        .map(str::to_string)
}

fn fast_forward_in_place(dir: &Path, fetch: bool) -> Outcome {
    if git_ok(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return Outcome::NotAWorktree;
    }
    if fetch {
        match git(dir, &["fetch", "origin"], FETCH_TIMEOUT) {
            Some(o) if o.status.success() => {}
            _ => return Outcome::Skipped("fetch origin failed".to_string()),
        }
    }
    let Some(target) = target_ref(dir) else {
        return Outcome::Skipped("no upstream or origin default branch".to_string());
    };
    match git_ok(dir, &["status", "--porcelain", "--untracked-files=no"]) {
        Some(s) if s.is_empty() => {}
        Some(_) => return Outcome::Skipped("tracked changes, not fast-forwarding".to_string()),
        None => return Outcome::Skipped("could not read status".to_string()),
    }
    let range = format!("HEAD...{target}");
    let counts = git_ok(dir, &["rev-list", "--left-right", "--count", &range]);
    let Some((ahead, behind)) = counts.as_deref().and_then(|c| {
        let mut it = c.split_whitespace().map(|n| n.parse::<u64>().ok());
        Some((it.next()??, it.next()??))
    }) else {
        return Outcome::Skipped(format!("could not compare with {target}"));
    };
    if ahead > 0 {
        return Outcome::Skipped(format!("ahead of {target}, not fast-forwarding"));
    }
    if behind == 0 {
        return Outcome::UpToDate;
    }
    if !fetch {
        return Outcome::FastForwarded(behind);
    }
    match git(
        dir,
        &["merge", "--ff-only", &target],
        Duration::from_secs(60),
    ) {
        Some(o) if o.status.success() => Outcome::FastForwarded(behind),
        Some(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            Outcome::Skipped(format!("fast-forward refused: {}", first.trim()))
        }
        None => Outcome::Skipped("fast-forward did not finish".to_string()),
    }
}

fn describe(dir: &Path, outcome: &Outcome, dry_run: bool) -> Option<String> {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| dir.display().to_string());
    match (outcome, dry_run) {
        (Outcome::NotAWorktree, _) => None,
        (Outcome::UpToDate, false) => None,
        (Outcome::UpToDate, true) => Some(format!(
            "{name}: up to date as of the last fetch; would fetch origin first"
        )),
        (Outcome::FastForwarded(n), false) => Some(format!("{name}: fast-forwarded {n} commits")),
        (Outcome::FastForwarded(n), true) => Some(format!(
            "{name}: would fetch origin and fast-forward {n} commits"
        )),
        (Outcome::Skipped(why), _) => Some(format!("{name}: not updated, {why}")),
    }
}

// A file the working tree has not touched is read from the upstream ref, so a
// change landed elsewhere takes effect without fast-forwarding the root. A
// file that is modified, untracked, or absent from the ref reads from disk.
pub(crate) fn upstream_file(root: &Path, file: &Path, fetch: bool) -> Option<(String, String)> {
    if git_ok(root, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return None;
    }
    let upstream = git_ok(root, &["rev-parse", "--abbrev-ref", "@{upstream}"])?;
    let prefix = git_ok(root, &["rev-parse", "--show-prefix"])?;
    let rel = format!("{prefix}{}", file.strip_prefix(root).ok()?.to_str()?);
    if fetch {
        let _ = git(root, &["fetch", "--quiet"], READ_FETCH_TIMEOUT);
    }
    if file.is_file() {
        git_ok(root, &["cat-file", "-e", &format!("HEAD:{rel}")])?;
        let status = git_ok(root, &["status", "--porcelain", "--", &rel])?;
        if !status.is_empty() {
            return None;
        }
    }
    let shown = git(
        root,
        &["show", &format!("{upstream}:{rel}")],
        Duration::from_secs(30),
    )?;
    if !shown.status.success() {
        return None;
    }
    Some((String::from_utf8(shown.stdout).ok()?, upstream))
}

pub(crate) fn sync(dir: &Path, dry_run: bool) -> Option<String> {
    let outcome = fast_forward_in_place(dir, !dry_run);
    describe(dir, &outcome, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn run(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn commit(dir: &Path, file: &str, body: &str) {
        std::fs::write(dir.join(file), body).unwrap();
        run(dir, &["add", file]);
        run(dir, &["commit", "-q", "-m", body]);
    }

    struct Rig {
        _tmp: TempDir,
        origin: std::path::PathBuf,
        clone: std::path::PathBuf,
    }

    fn rig() -> Rig {
        let tmp = TempDir::new();
        let origin = tmp.path().join("origin");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-q", "-b", "main"]);
        commit(&origin, "a", "one");
        run(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        Rig {
            _tmp: tmp,
            origin,
            clone,
        }
    }

    fn head(dir: &Path) -> String {
        git_ok(dir, &["rev-parse", "HEAD"]).unwrap()
    }

    #[test]
    fn a_clean_tree_behind_its_upstream_fast_forwards() {
        let r = rig();
        commit(&r.origin, "b", "two");
        commit(&r.origin, "c", "three");
        assert!(sync(&r.clone, false)
            .unwrap()
            .ends_with("fast-forwarded 2 commits"));
        assert_eq!(head(&r.clone), head(&r.origin));
        assert_eq!(sync(&r.clone, false), None);
    }

    #[test]
    fn a_tree_with_a_tracked_modification_is_left_alone() {
        let r = rig();
        commit(&r.origin, "b", "two");
        let before = head(&r.clone);
        std::fs::write(r.clone.join("a"), "edited").unwrap();
        let line = sync(&r.clone, false).unwrap();
        assert!(line.contains("tracked changes"), "{line}");
        assert_eq!(head(&r.clone), before);
    }

    #[test]
    fn a_tree_ahead_of_its_upstream_is_left_alone() {
        let r = rig();
        commit(&r.origin, "b", "two");
        commit(&r.clone, "local", "mine");
        let before = head(&r.clone);
        let line = sync(&r.clone, false).unwrap();
        assert!(line.contains("ahead of"), "{line}");
        assert_eq!(head(&r.clone), before);
    }

    #[test]
    fn an_untracked_file_does_not_count_as_dirty() {
        let r = rig();
        commit(&r.origin, "b", "two");
        std::fs::write(r.clone.join("scratch"), "x").unwrap();
        assert!(sync(&r.clone, false)
            .unwrap()
            .contains("fast-forwarded 1 commits"));
        assert_eq!(head(&r.clone), head(&r.origin));
    }

    #[test]
    fn an_untracked_file_in_the_way_reports_and_changes_nothing() {
        let r = rig();
        commit(&r.origin, "b", "two");
        std::fs::write(r.clone.join("b"), "in the way").unwrap();
        let before = head(&r.clone);
        let line = sync(&r.clone, false).unwrap();
        assert!(line.contains("fast-forward refused"), "{line}");
        assert_eq!(head(&r.clone), before);
        assert_eq!(
            std::fs::read_to_string(r.clone.join("b")).unwrap(),
            "in the way"
        );
    }

    #[test]
    fn a_dry_run_reports_without_fetching_or_moving() {
        let r = rig();
        commit(&r.origin, "b", "two");
        let before = head(&r.clone);
        let line = sync(&r.clone, true).unwrap();
        assert!(line.contains("up to date as of the last fetch"), "{line}");
        git_ok(&r.clone, &["fetch", "origin"]).unwrap();
        let line = sync(&r.clone, true).unwrap();
        assert!(
            line.contains("would fetch origin and fast-forward 1 commits"),
            "{line}"
        );
        assert_eq!(head(&r.clone), before);
    }

    #[test]
    fn a_directory_outside_any_worktree_is_ignored() {
        let tmp = TempDir::new();
        assert_eq!(sync(tmp.path(), false), None);
    }

    fn commit_in(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        commit(dir, rel, body);
    }

    #[test]
    fn an_untouched_file_reads_from_the_upstream_after_a_fetch() {
        let r = rig();
        commit_in(&r.origin, "c/campaign.md", "old");
        run(&r.clone, &["pull", "-q"]);
        commit_in(&r.origin, "c/campaign.md", "new");
        let file = r.clone.join("c/campaign.md");
        let (text, target) = upstream_file(&r.clone, &file, true).unwrap();
        assert_eq!((text.as_str(), target.as_str()), ("new", "origin/main"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
    }

    #[test]
    fn without_a_fetch_the_last_fetched_ref_is_read() {
        let r = rig();
        commit_in(&r.origin, "c/campaign.md", "old");
        run(&r.clone, &["pull", "-q"]);
        commit_in(&r.origin, "c/campaign.md", "new");
        let file = r.clone.join("c/campaign.md");
        let (text, _) = upstream_file(&r.clone, &file, false).unwrap();
        assert_eq!(text, "old");
    }

    #[test]
    fn a_file_absent_from_the_tree_but_on_the_upstream_is_read_from_it() {
        let r = rig();
        commit_in(&r.origin, "c/campaign.md", "landed");
        let file = r.clone.join("c/campaign.md");
        assert!(!file.exists());
        let (text, _) = upstream_file(&r.clone, &file, true).unwrap();
        assert_eq!(text, "landed");
    }

    #[test]
    fn a_modified_or_untracked_file_reads_from_the_tree() {
        let r = rig();
        commit_in(&r.origin, "c/campaign.md", "old");
        run(&r.clone, &["pull", "-q"]);
        commit_in(&r.origin, "c/campaign.md", "new");
        let file = r.clone.join("c/campaign.md");
        std::fs::write(&file, "edited").unwrap();
        assert_eq!(upstream_file(&r.clone, &file, true), None);
        let fresh = r.clone.join("d/campaign.md");
        std::fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        std::fs::write(&fresh, "mine").unwrap();
        assert_eq!(upstream_file(&r.clone, &fresh, true), None);
    }

    #[test]
    fn a_repo_without_an_upstream_or_outside_git_reads_nothing() {
        let tmp = TempDir::new();
        let file = tmp.path().join("campaign.md");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(upstream_file(tmp.path(), &file, false), None);
        run(tmp.path(), &["init", "-q", "-b", "main"]);
        commit(tmp.path(), "campaign.md", "x");
        assert_eq!(upstream_file(tmp.path(), &file, false), None);
    }
}
