use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

struct Git<'a> {
    root: &'a Path,
    index: Option<PathBuf>,
}

impl<'a> Git<'a> {
    fn new(root: &'a Path) -> Self {
        Self { root, index: None }
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "--no-replace-objects",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.splitIndex=false",
            ])
            .args(args);
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let output = cmd
            .output()
            .with_context(|| format!("running git {}", args[0]))?;
        ensure!(
            output.status.success(),
            "git {} failed: {}{}",
            args[0],
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        Ok(output.stdout)
    }

    fn text(&self, args: &[&str]) -> Result<String> {
        let mut value = String::from_utf8(self.run(args)?)?;
        if value.ends_with('\n') {
            value.pop();
        }
        Ok(value)
    }

    fn check_index(&self) -> Result<()> {
        let files = self.run(&["ls-files", "-v", "--stage", "-z"])?;
        for entry in files.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            ensure!(
                entry.starts_with(b"H "),
                "unmerged, skip-worktree or assume-unchanged index entry"
            );
            ensure!(
                !entry.starts_with(b"H 160000 "),
                "submodules and embedded repositories are unsupported"
            );
        }
        Ok(())
    }
}

fn check_oid(oid: &str) -> Result<()> {
    ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Git object ID"
    );
    Ok(())
}

fn check_idle(dir: &Path) -> Result<()> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "BISECT_START",
        "index.lock",
    ] {
        ensure!(
            !dir.join(marker).try_exists()?,
            "Git operation in progress ({marker})"
        );
    }
    Ok(())
}

// Avoid materializing two trees for a clean source. A status scan alone can
// hide assume-unchanged or skip-worktree entries; use the full snapshot checks there.
pub(crate) fn is_clean(repo: &git2::Repository, include_ignored: bool) -> Result<bool> {
    check_idle(repo.path())?;
    let flags = git2::IndexEntryFlag::VALID | git2::IndexEntryFlag::EXTENDED;
    if repo
        .index()?
        .iter()
        .any(|entry| entry.flags & flags.bits() != 0)
    {
        return Ok(false);
    }
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(include_ignored)
        .include_unreadable(true)
        .update_index(false);
    Ok(repo.statuses(Some(&mut opts))?.is_empty())
}

pub(crate) fn snapshot(root: &Path) -> Result<(String, String)> {
    let mut git = Git::new(root);
    let dir = PathBuf::from(git.text(&["rev-parse", "--absolute-git-dir"])?);
    check_idle(&dir)?;
    ensure!(
        git.text(&["config", "--bool", "--default=false", "core.sparseCheckout"])? == "false",
        "sparse checkout is unsupported"
    );

    // Even write-tree may rewrite the index to cache trees. Keep every such
    // operation on a private copy and preserve its racy-Git timestamp.
    let tmp = tempfile::tempdir_in(&dir)?;
    let copy = tmp.path().join("index");
    let mut source = fs::File::open(dir.join("index")).context("opening Git index")?;
    let mut target = fs::File::create(&copy)?;
    std::io::copy(&mut source, &mut target)?;
    target.set_modified(source.metadata()?.modified()?)?;
    drop(target);
    git.index = Some(copy);
    git.check_index()?;
    let index = git.text(&["write-tree"])?;
    ensure!(
        git.run(&[
            "diff-index",
            "--cached",
            "--ita-visible-in-index",
            "--name-only",
            &index,
            "--"
        ])?
        .is_empty(),
        "intent-to-add entries cannot be inherited"
    );
    git.run(&["add", "-A", "--", "."])?;
    git.check_index()?;
    let work = git.text(&["write-tree"])?;
    Ok((index, work))
}

pub(crate) fn inherit(root: &Path, index: &str, work: &str) -> Result<()> {
    check_oid(index)?;
    check_oid(work)?;
    ensure!(root.join(".git").is_file(), "expected a linked worktree");
    for entry in fs::read_dir(root)? {
        ensure!(entry?.file_name() == ".git", "worktree is not empty");
    }
    let git = Git::new(root);
    // Materialize the full work tree first, then restore staging without
    // touching files. checkout-index (without -f) refuses existing files.
    git.run(&["read-tree", work])?;
    git.run(&["checkout-index", "--all", "--index"])?;
    if index != work {
        git.run(&["read-tree", index])?;
    }
    Ok(())
}

pub(crate) fn diff(root: &Path, baseline: &str) -> Result<Vec<u8>> {
    check_oid(baseline)?;
    let (_, work) = snapshot(root)?;
    Git::new(root).run(&[
        "diff",
        "--binary",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        baseline,
        &work,
        "--",
    ])
}

fn changed_paths(git: &Git<'_>, left: &str, right: &str) -> Result<HashSet<Vec<u8>>> {
    let paths = git.run(&[
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        left,
        right,
        "--",
    ])?;
    Ok(paths
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

pub(crate) fn integrate(
    worker: &crate::Workspace,
    destination: &str,
    apply: bool,
) -> Result<String> {
    let root = &worker.path;
    let baseline = worker.base_work.as_str();
    let inherited_index = worker.base_index.as_str();
    check_oid(baseline)?;
    check_oid(inherited_index)?;
    let git = Git::new(root);
    let branch = format!("refs/heads/{destination}");
    git.run(&["check-ref-format", &branch])?;
    // Match the stored spelling too: case-insensitive filesystems can
    // resolve aliases that would bypass the checked-out branch check.
    let reference = git.text(&[
        "for-each-ref",
        "--format=%(refname) %(objecttype) %(symref) %(objectname)",
        &branch,
    ])?;
    let repo = git2::Repository::open(root)?;
    let creating = reference.is_empty() && destination == crate::DEFAULT_DESTINATION;
    let tip = if creating {
        ensure!(
            matches!(repo.find_reference(&branch), Err(e) if e.code()==git2::ErrorCode::NotFound),
            "destination is not a missing direct branch"
        );
        worker.head.as_str()
    } else {
        reference
            .strip_prefix(&format!("{branch} commit  "))
            .context("destination must be an existing direct local branch")?
    };
    check_oid(tip)?;
    let target = git.text(&["rev-parse", "--verify", &format!("{tip}^{{tree}}")])?;
    let (index, work) = snapshot(root)?;
    // A staged version absent from the work tree must not be silently
    // discarded. Unchanged inherited staging and unstaged edits are fine.
    if index != inherited_index && index != work {
        let mut staged = changed_paths(&git, inherited_index, &index)?;
        let from_head = changed_paths(&git, "HEAD", &index)?;
        staged.retain(|path| from_head.contains(path));
        ensure!(
            staged.is_disjoint(&changed_paths(&git, &index, &work)?),
            "worker has staged changes not present in the work tree; resolve staging before integrating"
        );
    }

    let merge = git.text(&[
        "merge-tree",
        "--write-tree",
        &format!("--merge-base={baseline}"),
        &target,
        &work,
    ])?;
    let tree = merge.lines().next().context("missing merge result")?;
    check_oid(tree)?;
    if !apply {
        return Ok(tree.to_owned());
    }

    let common = repo.commondir();
    let mut admins = vec![common.to_owned()];
    for item in fs::read_dir(common.join("worktrees"))? {
        admins.push(item?.path());
    }
    for admin in admins {
        for name in [
            "rebase-apply/head-name",
            "rebase-merge/head-name",
            "BISECT_START",
        ] {
            let marker = admin.join(name);
            if marker.try_exists()? {
                let value = fs::read_to_string(marker)?;
                ensure!(
                    value.trim_end() != branch && value.trim_end() != destination,
                    "destination is in use by another Git operation"
                );
            }
        }
    }
    let checked_out = format!("branch {branch}");
    let worktrees = git.run(&["worktree", "list", "--porcelain", "-z"])?;
    ensure!(
        !worktrees
            .split(|&b| b == 0)
            .any(|line| line == checked_out.as_bytes()),
        "destination branch {destination} is checked out"
    );
    let commit = if tree == target {
        if !creating {
            return Ok(tip.to_owned());
        }
        tip.to_owned()
    } else {
        git.text(&[
            "commit-tree",
            tree,
            "-p",
            tip,
            "-m",
            "Integrate Graft workspace changes",
        ])?
    };
    // An empty expected value requires a missing ref. A failed preview or a
    // concurrent first merge must never leave a partially initialized branch.
    git.run(&[
        "update-ref",
        "--no-deref",
        "-m",
        "graft integrate",
        &branch,
        &commit,
        if creating { "" } else { tip },
    ])?;
    Ok(commit)
}
