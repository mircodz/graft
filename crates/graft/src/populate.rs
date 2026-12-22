use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::{directory, run};

#[cfg(target_os = "macos")]
fn clone_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let src = CString::new(from.as_os_str().as_bytes())?;
    let dst = CString::new(to.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: u32 = 0x0001; // sys/clonefile.h
    // Both C strings live through the call. clonefile requires a new destination.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clone_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::{fs::symlink, io::AsRawFd};
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            clone_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if meta.is_symlink() {
        symlink(fs::read_link(from)?, to)?;
    } else if meta.is_file() {
        let src = fs::File::open(from)?;
        let dst = fs::File::create_new(to)?;
        // FICLONE takes two live file descriptors and no userspace buffer.
        if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    } else {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    if !meta.is_symlink() {
        fs::set_permissions(to, meta.permissions())?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clone_tree(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn walk(path: &Path, hash: &mut DefaultHasher) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    path.file_name().hash(hash);
    meta.len().hash(hash);
    meta.modified()?.hash(hash);
    meta.file_type().hash(hash);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.mode(), meta.ctime(), meta.ctime_nsec()).hash(hash);
    }
    if meta.is_dir() {
        let mut paths = fs::read_dir(path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort_unstable();
        for child in paths {
            walk(&child, hash)?;
        }
    }
    Ok(())
}

fn config_stamp(config: &Path) -> Result<u64> {
    let mut hash = DefaultHasher::new();
    // Git can replace config with identical bytes when deleting an unrelated branch.
    ensure!(
        fs::symlink_metadata(config)?.is_file(),
        "not a regular config"
    );
    fs::read(config)?.hash(&mut hash);
    for name in ["info/attributes", "config.worktree"] {
        let path = config.parent().context("missing git directory")?.join(name);
        if path.try_exists()? {
            walk(&path, &mut hash)?;
        }
    }
    let config = git2::Config::open_default()?;
    config.entries(None)?.for_each(|entry| {
        if let Some(key) = entry.name()
            && (key.starts_with("core.") || key.starts_with("filter."))
        {
            key.hash(&mut hash);
            entry.value().hash(&mut hash);
        }
    })?;
    Ok(hash.finish())
}

// Bind the checkout to its commit and original settings. A config change
// invalidates reuse, but we can still verify an untouched checkout for GC.
fn stamp(root: &Path, head: &str, config: u64) -> Result<String> {
    let mut hash = DefaultHasher::new();
    head.hash(&mut hash);
    config.hash(&mut hash);
    walk(&root.join("index"), &mut hash)?;
    walk(&root.join("files"), &mut hash)?;
    Ok(format!("graft-v2 {config} {}", hash.finish()))
}

fn verified(root: &Path, current_config: Option<u64>) -> Result<bool> {
    let head = root
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid template name")?;
    if git2::Oid::from_str(head)?.to_string() != head || !fs::symlink_metadata(root)?.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        match entry.file_name().to_str() {
            Some("files") if kind.is_dir() => (),
            Some("index" | "stamp") if kind.is_file() => (),
            _ => return Ok(false),
        }
    }
    let saved = fs::read_to_string(root.join("stamp"))?;
    let Some((config, _)) = saved
        .strip_prefix("graft-v2 ")
        .and_then(|s| s.split_once(' '))
    else {
        return Ok(false);
    };
    let config = config.parse()?;
    Ok(current_config.is_none_or(|value| value == config) && saved == stamp(root, head, config)?)
}

fn prune(templates: &Path, current: Option<&Path>) -> Result<Vec<String>> {
    if crate::vacant(templates)? || !fs::symlink_metadata(templates)?.is_dir() {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(templates)? {
        let entry = entry?;
        let path = entry.path();
        if current != Some(path.as_path()) && entry.file_type()?.is_dir() {
            candidates.push((entry.metadata()?.modified()?, path));
        }
    }
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    let keep = if current.is_some() { 2 } else { 0 };
    let mut report = Vec::new();
    for (_, path) in candidates.into_iter().skip(keep) {
        if verified(&path, None).unwrap_or(false) {
            fs::remove_dir_all(path.join("files"))?;
            fs::remove_file(path.join("index"))?;
            fs::remove_file(path.join("stamp"))?;
            fs::remove_dir(&path)?;
            report.push(format!("removed template {}", path.display()));
        }
    }
    Ok(report)
}

pub(crate) fn gc_templates(state: &Path) -> Result<Vec<String>> {
    let mut report = prune(&state.join("templates-v3"), None)?;
    report.extend(prune(&state.join("templates-v2"), None)?);
    Ok(report)
}

pub(crate) fn check_tree(tree: &git2::Tree<'_>) -> Result<()> {
    let mut unsupported = false;
    tree.walk(git2::TreeWalkMode::PreOrder, |_, entry| {
        if entry.filemode() == 0o160000 {
            unsupported = true;
        }
        git2::TreeWalkResult::Ok
    })?;
    ensure!(!unsupported, "submodules are unsupported");
    Ok(())
}

pub(crate) struct Template {
    pub root: PathBuf,
    validation: std::sync::OnceLock<bool>,
}

impl Template {
    fn valid(&self, common: &Path) -> bool {
        *self.validation.get_or_init(|| {
            let check = || -> Result<bool> {
                verified(&self.root, Some(config_stamp(&common.join("config"))?))
            };
            check().unwrap_or(false)
        })
    }
}

fn checkout(common: &Path, files: &Path, index: &Path, head: &str) -> Result<()> {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        let config = git2::Repository::open(common)?.config()?;
        if config
            .get_entry("checkout.workers")
            .is_err_and(|e| e.code() == git2::ErrorCode::NotFound)
        {
            cmd.args(["-c", "checkout.workers=4"]);
            if config
                .get_entry("checkout.thresholdForParallelism")
                .is_err_and(|e| e.code() == git2::ErrorCode::NotFound)
            {
                cmd.args(["-c", "checkout.thresholdForParallelism=500"]);
            }
        }
    }
    run(cmd
        .current_dir(files)
        .env("GIT_DIR", common)
        .env("GIT_WORK_TREE", files)
        .env("GIT_INDEX_FILE", index)
        .args([
            "-c",
            "core.splitIndex=false",
            "-c",
            "core.fsmonitor=false",
            "read-tree",
            "--reset",
            "-u",
            head,
        ]))?;
    Ok(())
}

pub(crate) fn checkout_source(common: &Path, dst: &Path, index: &Path, head: &str) -> Result<()> {
    // Only reset a private, empty directory, never an existing worker path.
    let tmp = tempfile::tempdir_in(dst.parent().context("missing worker parent")?)?;
    let files = tmp.path().join("files");
    fs::create_dir(&files)?;
    checkout(common, &files, index, head)?;
    ensure!(crate::vacant(dst)?, "workspace path in use");
    fs::rename(files, dst)?;
    Ok(())
}

pub(crate) fn template(common: &Path, state: &Path, head: &str) -> Result<Template> {
    let templates = state.join("templates-v3");
    directory(&templates)?;
    let dest = templates.join(head);
    prune(&templates, Some(&dest))?;
    let config = common.join("config");
    if dest.try_exists()? {
        ensure!(
            fs::symlink_metadata(&dest)?.is_dir()
                && fs::symlink_metadata(dest.join("files"))?.is_dir(),
            "invalid template"
        );
        return Ok(Template {
            root: dest,
            validation: Default::default(),
        });
    }
    let repo = git2::Repository::open(common)?;
    check_tree(&repo.find_commit(git2::Oid::from_str(head)?)?.tree()?)?;
    let tmp = tempfile::tempdir_in(&templates)?;
    let files = tmp.path().join("files");
    fs::create_dir(&files)?;
    checkout(common, &files, &tmp.path().join("index"), head)?;
    fs::write(
        tmp.path().join("stamp"),
        stamp(tmp.path(), head, config_stamp(&config)?)?,
    )?;
    fs::rename(tmp.path(), &dest)?;
    Ok(Template {
        root: dest,
        validation: std::sync::OnceLock::from(true),
    })
}

pub(crate) fn clone_source(
    template: &Template,
    common: &Path,
    parent: &Path,
    dst: &Path,
) -> Result<()> {
    let temp = tempfile::tempdir_in(parent)?;
    let source = temp.path().join("source");
    // Validate once per batch while the first clone is still private.
    if template.validation.get().is_none() {
        std::thread::scope(|scope| -> Result<()> {
            let checked = scope.spawn(|| template.valid(common));
            clone_tree(&template.root.join("files"), &source)?;
            ensure!(
                checked.join().expect("template check panicked"),
                "template changed"
            );
            Ok(())
        })?;
    } else {
        ensure!(template.valid(common), "template changed");
        clone_tree(&template.root.join("files"), &source)?;
    }
    ensure!(
        !source.join(".git").try_exists()?,
        "unexpected metadata in template"
    );
    ensure!(!dst.try_exists()?, "workspace path in use");
    fs::rename(source, dst)?;
    Ok(())
}

pub(crate) fn prepare_cache(from: &Path, parent: &Path) -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir_in(parent)?;
    clone_tree(&from.join("target"), &tmp.path().join("target"))
        .context("target cache requires filesystem cloning support")?;
    Ok(tmp)
}

pub(crate) fn cache(from: &Path, to: &Path, prepared: Option<&tempfile::TempDir>) -> Result<()> {
    ensure!(
        git2::Repository::open(to)?.is_path_ignored("target/")?
            && crate::vacant(&to.join("target"))?,
        "target must be ignored and absent in the worker"
    );
    for file in ["Cargo.toml", "Cargo.lock"] {
        ensure!(
            fs::read(from.join(file))? == fs::read(to.join(file))?,
            "incompatible {file}"
        );
    }
    let target = from.join("target");
    ensure!(
        fs::symlink_metadata(&target)?.is_dir(),
        "expected real target directory"
    );
    if let Some(tmp) = prepared {
        fs::rename(tmp.path().join("target"), to.join("target"))?;
        return Ok(());
    }
    clone_tree(&target, &to.join("target"))
        .context("target cache requires filesystem cloning support")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(templates: &Path, id: u8) -> Result<PathBuf> {
        let head = format!("{id:040x}");
        let root = templates.join(&head);
        fs::create_dir_all(root.join("files"))?;
        fs::write(root.join("files/source"), "original")?;
        fs::write(root.join("index"), "index")?;
        fs::write(root.join("stamp"), stamp(&root, &head, 42)?)?;
        Ok(root)
    }

    #[test]
    fn pruning_keeps_current_and_two_recent_templates() -> Result<()> {
        let state = tempfile::tempdir()?;
        let templates = state.path().join("templates-v3");
        let current = prepared(&templates, 1)?;
        let oldest = prepared(&templates, 2)?;
        let recent = prepared(&templates, 3)?;
        let newest = prepared(&templates, 4)?;
        assert_eq!(prune(&templates, Some(&current))?.len(), 1);
        assert!(!oldest.exists());
        assert!(current.exists() && recent.exists() && newest.exists());
        assert!(!verified(&current, Some(43))?);
        assert_eq!(gc_templates(state.path())?.len(), 3);
        assert_eq!(fs::read_dir(templates)?.count(), 0);
        Ok(())
    }

    #[test]
    fn gc_preserves_unrecognized_and_modified_templates() -> Result<()> {
        let state = tempfile::tempdir()?;
        let templates = state.path().join("templates-v3");
        let changed = prepared(&templates, 1)?;
        fs::write(changed.join("files/source"), "user changes")?;
        let extra = prepared(&templates, 2)?;
        fs::write(extra.join("notes"), "mine")?;
        let renamed = templates.join(format!("{:040x}", 4));
        fs::rename(prepared(&templates, 3)?, &renamed)?;
        let legacy = prepared(&templates, 5)?;
        fs::write(legacy.join("stamp"), "123")?;
        #[cfg(unix)]
        {
            let linked = prepared(&templates, 6)?;
            fs::rename(linked.join("stamp"), state.path().join("saved"))?;
            std::os::unix::fs::symlink(state.path().join("saved"), linked.join("stamp"))?;
        }
        assert!(gc_templates(state.path())?.is_empty());
        assert_eq!(
            fs::read_to_string(changed.join("files/source"))?,
            "user changes"
        );
        assert!(extra.join("notes").exists() && renamed.exists() && legacy.exists());
        Ok(())
    }
}
