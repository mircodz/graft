use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const GRAFT: &str = env!("CARGO_BIN_EXE_graft");

fn run(dir: &Path, cmd: &str, args: &[&str]) -> Output {
    Command::new(cmd)
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap()
}
fn ok(dir: &Path, cmd: &str, args: &[&str]) -> String {
    let out = run(dir, cmd, args);
    assert!(
        out.status.success(),
        "{cmd} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}
fn git(dir: &Path, args: &[&str]) -> String {
    ok(dir, "git", args)
}
fn graft(dir: &Path, args: &[&str]) -> String {
    ok(dir, GRAFT, args)
}
fn reject(dir: &Path, args: &[&str]) {
    let out = run(dir, GRAFT, args);
    assert!(!out.status.success(), "should reject {args:?}");
    assert!(!out.stderr.is_empty());
}
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("with spaces");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    for (key, val) in [
        ("user.name", "Graft Test"),
        ("user.email", "test@example.invalid"),
        ("core.autocrlf", "false"),
    ] {
        git(&root, &["config", key, val]);
    }
    fs::write(root.join("a"), "base\n").unwrap();
    fs::write(root.join("b"), "other\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "seed"]);
    git(&root, &["branch", "integration"]);
    (tmp, root)
}

#[test]
fn batch_is_clean_ordered_and_independent() {
    let (_tmp, r) = fixture();
    fs::write(r.join("a"), "private").unwrap();
    fs::write(r.join("ignored"), "private").unwrap();
    fs::write(r.join("local"), "private").unwrap();
    let paths = graft(&r, &["create", "--clean", "one", "two", "three"]);
    assert_eq!(paths.lines().count(), 3);
    for (name, path) in ["one", "two", "three"].into_iter().zip(paths.lines()) {
        let w = Path::new(path);
        assert_eq!(
            git(w, &["branch", "--show-current"]),
            format!("graft/{name}")
        );
        assert_eq!(fs::read(w.join("a")).unwrap(), b"base\n");
        assert!(!w.join("ignored").exists() && !w.join("local").exists());
        assert!(git(w, &["status", "--porcelain"]).is_empty());
        assert!(graft(&r, &["status", name]).contains(name));
    }
    let w = Path::new(paths.lines().next().unwrap());
    fs::write(w.join("a"), "worker").unwrap();
    git(w, &["add", "a"]);
    assert!(git(&r, &["diff", "--cached"]).is_empty());
    assert_eq!(fs::read(r.join("a")).unwrap(), b"private");
    reject(&r, &["remove", "one"]);
    graft(&r, &["remove", "--discard", "one", "two"]);
    graft(&r, &["remove", "three"]);
    assert!(graft(&r, &["list"]).is_empty());
    assert!(git(&r, &["branch", "--list", "graft/*"]).is_empty());
    git(&r, &["fsck", "--no-dangling"]);
}

#[test]
fn inherit_preserves_index_and_only_integrates_worker_patch() {
    let (_tmp, r) = fixture();
    fs::write(r.join("a"), "staged\n").unwrap();
    git(&r, &["add", "a"]);
    fs::write(r.join("a"), "working\n").unwrap();
    fs::write(r.join("new"), "private").unwrap();
    fs::write(r.join("ignored"), "secret").unwrap();
    let index = fs::read(r.join(".git/index")).unwrap();
    let w = PathBuf::from(graft(&r, &["create", "one"]));
    assert_eq!(git(&w, &["show", ":a"]), "staged");
    assert_eq!(fs::read(w.join("a")).unwrap(), b"working\n");
    assert_eq!(fs::read(w.join("new")).unwrap(), b"private");
    assert!(!w.join("ignored").exists());
    assert!(graft(&r, &["diff", "one"]).is_empty());
    fs::write(w.join("binary"), [0, 1, 2]).unwrap();
    let diff = graft(&r, &["diff", "one"]);
    assert!(diff.contains("GIT binary patch") && !diff.contains("private"));
    let tree = graft(&r, &["conflicts", "one", "--into", "integration"]);
    assert_eq!(
        git(&r, &["rev-parse", "integration"]),
        git(&r, &["rev-parse", "HEAD"])
    );
    let id = graft(&r, &["merge", "one", "--into", "integration"]);
    assert_eq!(git(&r, &["rev-parse", "integration^{tree}"]), tree);
    assert_eq!(git(&r, &["rev-parse", "integration"]), id);
    assert_eq!(
        git(&r, &["diff", "--name-only", "HEAD", "integration"]),
        "binary"
    );
    assert_eq!(fs::read(r.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(r.join("a")).unwrap(), b"working\n");
    reject(&r, &["merge", "one", "--into", "main"]);
    graft(&r, &["remove", "one", "--discard"]);
    assert!(git(&r, &["for-each-ref", "refs/graft/"]).is_empty());
}

#[test]
fn divergence_is_merged_and_conflicts_leave_refs_unchanged() {
    let (_tmp, r) = fixture();
    let paths = graft(&r, &["create", "--portable", "left", "right", "bad"]);
    for (w, (file, text)) in paths
        .lines()
        .zip([("a", "left"), ("b", "right"), ("a", "other")])
    {
        fs::write(Path::new(w).join(file), text).unwrap();
    }
    graft(&r, &["merge", "left", "--into", "integration"]);
    let tip = graft(&r, &["merge", "right", "--into", "integration"]);
    assert_eq!(git(&r, &["show", "integration:a"]), "left");
    assert_eq!(git(&r, &["show", "integration:b"]), "right");
    for op in ["conflicts", "merge"] {
        reject(&r, &[op, "bad", "--into", "integration"]);
    }
    assert_eq!(git(&r, &["rev-parse", "integration"]), tip);
    assert_eq!(git(&r, &["show", "HEAD:a"]), "base");
}

#[test]
fn nested_workers_keep_parent_and_unmerged_commits() {
    let (_tmp, r) = fixture();
    let w = PathBuf::from(graft(&r, &["create", "p"]));
    fs::write(w.join("a"), "parent").unwrap();
    let child = PathBuf::from(graft(&w, &["create", "c"]));
    assert_eq!(fs::read(child.join("a")).unwrap(), b"parent");
    assert_eq!(graft(&r, &["tree"]), "p\n  c");
    reject(&r, &["remove", "--discard", "p"]);
    reject(&r, &["remove", "c"]);
    graft(&r, &["remove", "--discard", "c"]);
    git(&w, &["commit", "-qam", "worker"]);
    let tip = git(&w, &["rev-parse", "HEAD"]);
    reject(&r, &["remove", "p"]);
    graft(&r, &["remove", "--discard", "p"]);
    assert_eq!(git(&r, &["rev-parse", "graft/p"]), tip);
    reject(&r, &["create", "p"]);
}

#[test]
fn safety_checks_do_not_destroy_unowned_or_ignored_files() {
    let (_tmp, r) = fixture();
    for arg in ["../escape", "a/b", ".", "--invalid"] {
        reject(&r, &["create", arg]);
    }
    reject(&r, &["create", "one", "ONE"]);
    reject(&r, &["create", "--jobs", "2", "one"]);
    let w = PathBuf::from(graft(&r, &["create", "one"]));
    fs::write(w.join("ignored"), "keep").unwrap();
    reject(&r, &["remove", "one"]);
    let moved = w.with_file_name("original");
    fs::rename(&w, &moved).unwrap();
    fs::create_dir(&w).unwrap();
    fs::copy(moved.join(".git"), w.join(".git")).unwrap();
    fs::write(w.join("unrelated"), "keep").unwrap();
    reject(&r, &["remove", "--discard", "one"]);
    assert!(graft(&r, &["gc"]).contains("manually"));
    assert!(w.join("unrelated").exists() && moved.join("ignored").exists());
}

#[test]
fn portable_workspace_path_is_usable_by_git() {
    let (_tmp, r) = fixture();
    let path = graft(&r, &["create", "--portable", "worker"]);
    assert!(Path::new(&path).is_absolute());
    #[cfg(windows)]
    for link in [
        Path::new(&path).join(".git"),
        r.join(".git/worktrees/graft-worker/gitdir"),
    ] {
        assert!(!fs::read_to_string(link).unwrap().contains('\\'));
    }
    assert_eq!(
        git(&r, &["-C", &path, "branch", "--show-current"]),
        "graft/worker"
    );
    assert!(graft(&r, &["status", "worker"]).contains("graft/worker"));
    graft(&r, &["remove", "worker"]);
    assert!(!Path::new(&path).exists());
}

#[test]
fn portable_checkout_uses_the_selected_parent_and_has_an_independent_index() {
    let (_tmp, r) = fixture();
    let parent = PathBuf::from(graft(&r, &["create", "--portable", "parent"]));
    fs::write(parent.join("a"), "parent\n").unwrap();
    git(&parent, &["commit", "-qam", "parent commit"]);
    fs::write(parent.join("b"), "local\n").unwrap();
    let child = PathBuf::from(graft(
        &parent,
        &["create", "--clean", "--portable", "child"],
    ));
    assert_eq!(fs::read(child.join("a")).unwrap(), b"parent\n");
    assert_eq!(fs::read(child.join("b")).unwrap(), b"other\n");
    assert!(git(&child, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        git(&child, &["rev-parse", "HEAD"]),
        git(&parent, &["rev-parse", "HEAD"])
    );
    assert!(
        git(&r, &["worktree", "list", "--porcelain"]).contains("branch refs/heads/graft/child")
    );
    graft(&r, &["remove", "child"]);
    assert_eq!(fs::read(parent.join("b")).unwrap(), b"local\n");
}

#[test]
fn checked_removal_preserves_hidden_and_untracked_changes() {
    let (_tmp, r) = fixture();
    let w = PathBuf::from(graft(&r, &["create", "--clean", "--portable", "worker"]));
    for flag in ["assume-unchanged", "skip-worktree"] {
        git(&w, &["update-index", &format!("--{flag}"), "a"]);
        fs::write(w.join("a"), "edit\n").unwrap();
        reject(&r, &["remove", "worker"]);
        assert_eq!(fs::read(w.join("a")).unwrap(), b"edit\n");
        git(&w, &["update-index", &format!("--no-{flag}"), "a"]);
        fs::write(w.join("a"), "base\n").unwrap();
    }
    fs::create_dir(w.join("sub")).unwrap();
    for file in ["sub/new", "sub/ignored"] {
        fs::write(w.join(file), "keep").unwrap();
        reject(&r, &["remove", "worker"]);
        assert_eq!(fs::read(w.join(file)).unwrap(), b"keep");
        fs::remove_file(w.join(file)).unwrap();
    }
    graft(&r, &["remove", "worker"]);
}

#[cfg(target_os = "macos")]
#[test]
fn identical_config_replacement_keeps_the_template_but_new_settings_do_not() {
    let (_tmp, r) = fixture();
    graft(&r, &["create", "--clean", "first"]);
    let config = r.join(".git/config");
    let copy = config.with_extension("copy");
    fs::copy(&config, &copy).unwrap();
    fs::rename(copy, config).unwrap();
    graft(&r, &["create", "--clean", "second"]);
    assert!(graft(&r, &["inspect", "second"]).contains("\"accelerated\": true"));
    git(&r, &["config", "core.autocrlf", "true"]);
    let path = PathBuf::from(graft(&r, &["create", "--clean", "third"]));
    assert!(graft(&r, &["inspect", "third"]).contains("\"accelerated\": false"));
    assert_eq!(fs::read(path.join("a")).unwrap(), b"base\r\n");
}

#[test]
fn external_removal_is_reconciled_without_deleting_branches() {
    let (_tmp, r) = fixture();
    let w = graft(&r, &["create", "--portable", "one"]);
    git(&r, &["worktree", "remove", &w]);
    assert!(graft(&r, &["gc"]).contains("forgot one"));
    assert!(graft(&r, &["list"]).is_empty());
    assert_eq!(
        git(&r, &["rev-parse", "graft/one"]),
        git(&r, &["rev-parse", "HEAD"])
    );
}

#[test]
fn staged_only_edits_are_not_silently_merged() {
    let (_tmp, r) = fixture();
    let w = PathBuf::from(graft(&r, &["create", "one"]));
    fs::write(w.join("a"), "staged").unwrap();
    git(&w, &["add", "a"]);
    fs::write(w.join("a"), "base\n").unwrap();
    reject(&r, &["merge", "one", "--into", "integration"]);
    reject(&r, &["remove", "one"]);
    assert_eq!(git(&w, &["show", ":a"]), "staged");
}

#[cfg(target_os = "macos")]
#[test]
fn template_changes_fall_back_and_cache_is_isolated() {
    let (_tmp, r) = fixture();
    for file in ["Cargo.toml", "Cargo.lock"] {
        fs::write(r.join(file), "data").unwrap();
    }
    fs::write(r.join(".gitignore"), "ignored\ntarget/\n").unwrap();
    git(&r, &["add", "."]);
    git(&r, &["commit", "-qm", "manifest"]);
    fs::create_dir(r.join("target")).unwrap();
    fs::write(r.join("target/artifact"), "initial").unwrap();
    let w = PathBuf::from(graft(&r, &["create", "one", "--cache-target"]));
    assert!(graft(&r, &["inspect", "one"]).contains("\"accelerated\": true"));
    fs::write(w.join("target/artifact"), "independent").unwrap();
    assert_eq!(fs::read(r.join("target/artifact")).unwrap(), b"initial");
    fs::write(w.join(".gitignore"), "").unwrap();
    reject(&r, &["diff", "one"]);
    let template = r
        .join(".git/graft/templates-v3")
        .join(git(&r, &["rev-parse", "HEAD"]));
    fs::write(template.join("files/a"), "tampered").unwrap();
    let next = PathBuf::from(graft(&r, &["create", "next"]));
    assert_eq!(fs::read(next.join("a")).unwrap(), b"base\n");
    assert!(graft(&r, &["inspect", "next"]).contains("\"accelerated\": false"));
}

#[test]
fn interrupted_creation_keeps_unrecognized_work_and_allows_explicit_recovery() {
    let (_tmp, r) = fixture();
    let path = PathBuf::from(graft(&r, &["create", "task"]));
    let record = r.join(".git/graft/records/task.json");
    let mut row: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    row["phase"] = "creating".into();
    fs::write(&record, serde_json::to_vec(&row).unwrap()).unwrap();
    fs::write(path.join("unfinished"), "keep").unwrap();
    assert!(graft(&r, &["gc"]).contains("manually"));
    reject(&r, &["remove", "task"]);
    reject(&r, &["create", "child", "--from", "task"]);
    assert!(path.join("unfinished").exists());
    graft(&r, &["remove", "--discard", "task"]);
    assert!(!record.exists());
}

#[test]
fn destination_may_not_be_checked_out_elsewhere_or_mid_rebase() {
    let (tmp, r) = fixture();
    let w = PathBuf::from(graft(&r, &["create", "worker"]));
    fs::write(w.join("changed"), "work").unwrap();
    let other = tmp.path().join("foreign");
    git(
        &r,
        &["worktree", "add", other.to_str().unwrap(), "integration"],
    );
    reject(&r, &["merge", "worker", "--into", "integration"]);
    git(&other, &["switch", "--detach"]);
    let dir = PathBuf::from(git(&other, &["rev-parse", "--absolute-git-dir"])).join("rebase-merge");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("head-name"), "refs/heads/integration\n").unwrap();
    reject(&r, &["merge", "worker", "--into", "integration"]);
    assert_eq!(
        git(&r, &["rev-parse", "main"]),
        git(&r, &["rev-parse", "integration"])
    );
}

#[test]
fn simultaneous_creators_cannot_claim_the_same_name() {
    let (_tmp, r) = fixture();
    std::thread::scope(|scope| {
        let create = || run(&r, GRAFT, &["create", "duplicate"]).status.success();
        let a = scope.spawn(create);
        let b = scope.spawn(create);
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
    assert_eq!(graft(&r, &["list"]).lines().count(), 1);
    assert!(graft(&r, &["status", "duplicate"]).contains("graft/duplicate"));
}

#[test]
fn reject_assume_unchanged_and_locked_indexes() {
    let (_tmp, r) = fixture();
    git(&r, &["update-index", "--assume-unchanged", "a"]);
    fs::write(r.join("a"), "modified").unwrap();
    reject(&r, &["create", "task"]);
    git(&r, &["update-index", "--no-assume-unchanged", "a"]);
    fs::write(r.join(".git/index.lock"), "busy").unwrap();
    reject(&r, &["create", "task"]);
    assert_eq!(fs::read(r.join("a")).unwrap(), b"modified");
    assert!(graft(&r, &["list"]).is_empty());
}

#[test]
fn checked_batch_preflights_later_groups_and_preserves_unrelated_worktrees() {
    let (_tmp, r) = fixture();
    let keep = graft(&r, &["create", "keep"]);
    let paths = graft(&r, &["create", "a", "b", "c", "d", "e", "f"]);
    let last = Path::new(paths.lines().last().unwrap());
    fs::write(last.join("ignored"), "keep").unwrap();
    let remove = ["remove", "a", "b", "c", "d", "e", "f"];
    reject(&r, &remove);
    assert!(paths.lines().all(|path| Path::new(path).exists()));
    assert_eq!(fs::read(last.join("ignored")).unwrap(), b"keep");
    fs::remove_file(last.join("ignored")).unwrap();
    graft(&r, &remove);
    assert!(paths.lines().all(|path| !Path::new(path).exists()));
    assert!(Path::new(&keep).exists());
    assert_eq!(graft(&r, &["list"]).lines().count(), 1);
    assert_eq!(
        git(
            &r,
            &["branch", "--format=%(refname:short)", "--list", "graft/*"]
        ),
        "graft/keep"
    );
    assert_eq!(git(&r, &["worktree", "list"]).lines().count(), 2);
    git(&r, &["fsck", "--no-dangling"]);
}

#[cfg(unix)]
#[test]
fn failed_git_removal_keeps_the_failed_worker_ready_and_finishes_siblings() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, r) = fixture();
    let paths = graft(&r, &["create", "one", "two", "three"]);
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let git = bin.join("git");
    fs::write(
        &git,
        r#"#!/bin/sh
case "$1 $2 $3" in
    'worktree remove '*/graft-two) exit 42 ;;
esac
PATH="$ORIGINAL_PATH" exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(git, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let output = Command::new(GRAFT)
        .current_dir(&r)
        .env("ORIGINAL_PATH", &path)
        .env(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        )
        .args(["remove", "one", "two", "three"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("removing two"));
    assert_eq!(
        paths
            .lines()
            .map(|p| Path::new(p).exists())
            .collect::<Vec<_>>(),
        [false, true, false]
    );
    assert_eq!(graft(&r, &["list"]).lines().count(), 1);
    graft(&r, &["status", "two"]);
    graft(&r, &["remove", "two"]);
    assert!(graft(&r, &["list"]).is_empty());
}

#[test]
fn batch_remove_preflights_members_before_deleting_any() {
    let (_tmp, r) = fixture();
    let paths = graft(&r, &["create", "a", "b", "c", "d", "e"]);
    reject(&r, &["remove", "--discard", "a", "b", "c", "d", "missing"]);
    reject(&r, &["remove", "--discard", "a", "a"]);
    assert!(paths.lines().all(|path| Path::new(path).exists()));
    graft(&r, &["remove", "--discard", "a", "b", "c", "d", "e"]);
    assert!(graft(&r, &["list"]).is_empty());
    assert_eq!(git(&r, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn short_commands_integrate_only_the_child_delta() {
    let (_tmp, r) = fixture();
    let parent = PathBuf::from(graft(&r, &["create", "auth"]));
    fs::write(parent.join("draft"), "private draft").unwrap();
    let child = PathBuf::from(graft(&r, &["create", "login", "--from", "auth"]));
    assert_eq!(fs::read(child.join("draft")).unwrap(), b"private draft");
    assert_eq!(graft(&r, &["tree"]), "auth\n  login");
    fs::write(child.join("login"), "worker").unwrap();
    let tree = graft(&r, &["conflicts", "login"]);
    assert!(git(&r, &["branch", "--list", "graft-integration"]).is_empty());
    let commit = graft(&r, &["merge", "login"]);
    assert_eq!(git(&r, &["rev-parse", "graft-integration^{tree}"]), tree);
    assert_eq!(
        git(&r, &["diff", "--name-only", "main", "graft-integration"]),
        "login"
    );
    assert_eq!(graft(&r, &["merge", "login"]), commit);
    assert!(!r.join("login").exists() && !parent.join("login").exists());
    assert!(parent.join("draft").exists());
    let sibling = PathBuf::from(graft(
        &r,
        &["create", "signup", "--from", "auth", "--clean"],
    ));
    assert!(!sibling.join("draft").exists());
    fs::write(sibling.join("signup"), "second").unwrap();
    graft(&r, &["merge", "signup"]);
    assert_eq!(
        git(&r, &["diff", "--name-only", "main", "graft-integration"]),
        "login\nsignup"
    );
}

#[test]
fn implicit_destination_guards_existing_branches_and_conflicts() {
    let (_tmp, r) = fixture();
    fs::write(r.join("a"), "parent").unwrap();
    let child = PathBuf::from(graft(&r, &["create", "task"]));
    fs::write(child.join("a"), "worker").unwrap();
    reject(&r, &["conflicts", "task"]);
    reject(&r, &["merge", "task"]);
    reject(&r, &["merge", "task", "--into", "missing"]);
    assert!(git(&r, &["branch", "--list", "graft-integration", "missing"]).is_empty());
    fs::write(child.join("a"), "parent").unwrap();
    fs::write(child.join("b"), "worker").unwrap();
    git(&r, &["switch", "-c", "graft-integration"]);
    reject(&r, &["merge", "task"]);
    assert_eq!(
        git(&r, &["rev-parse", "HEAD"]),
        git(&r, &["rev-parse", "main"])
    );
}

#[test]
fn clean_default_uses_no_inheritance_pins_and_gc_keeps_live_workers() {
    let (_tmp, r) = fixture();
    let w = PathBuf::from(graft(&r, &["create", "task"]));
    assert!(git(&r, &["for-each-ref", "refs/graft/"]).is_empty());
    graft(&r, &["gc"]);
    assert_eq!(git(&w, &["branch", "--show-current"]), "graft/task");
    assert_eq!(fs::read(w.join("a")).unwrap(), b"base\n");
    graft(&r, &["remove", "task"]);
}
