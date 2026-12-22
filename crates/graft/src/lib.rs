#![doc = env!("CARGO_PKG_DESCRIPTION")]

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_DESTINATION: &str = "graft-integration";

mod changes;
mod lifecycle;
mod populate;

use anyhow::{Context, Result, ensure};
use dunce::canonicalize;
use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Creating,
    Ready,
    Removing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    pub path: PathBuf,
    pub parent: Option<String>,
    pub head: String,
    pub base_index: String,
    pub base_work: String,
    pub phase: Phase,
    pub inherited: bool,
    pub accelerated: bool,
    pub cache_target: bool,
    token: String,
}

impl Workspace {
    pub fn branch(&self) -> String {
        format!("graft/{}", self.name)
    }
    fn id(&self) -> String {
        format!("graft-{}", self.name)
    }
    fn identity(&self) -> Result<String> {
        let meta = fs::symlink_metadata(&self.path)?;
        ensure!(meta.is_dir(), "not a directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(format!("{}:{}:{}", self.token, meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            Ok(format!("{}:{:?}", self.token, meta.created()?))
        }
    }
    fn pins(&self) -> [(String, &str); 2] {
        let prefix = format!("refs/graft/{}/{}", self.name, self.token);
        [
            (format!("{prefix}/index"), &self.base_index),
            (format!("{prefix}/work"), &self.base_work),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub parent: Option<String>,
    pub inherit: bool,
    pub cache_target: bool,
    pub portable: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            parent: None,
            inherit: true,
            cache_target: false,
            portable: false,
        }
    }
}

/// One repository session holds the exclusive Graft lock. Drop it before
/// opening another session in the same repository.
pub struct Store {
    root: PathBuf,
    common: PathBuf,
    state: PathBuf,
    workers: PathBuf,
    current: PathBuf,
    registration: std::sync::Mutex<()>,
    _lock: File,
}

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

// Git parses the linked worktree's gitdir backlink using forward slashes.
fn git_path(path: &Path) -> String {
    let path = path.display().to_string();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    path
}

fn directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => ensure!(
            fs::symlink_metadata(path)?.is_dir(),
            "not a real directory: {}",
            path.display()
        ),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn vacant(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(false),
    }
}

fn validate(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 80
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            && !name.starts_with('-'),
        "invalid workspace name: {name}"
    );
    Ok(())
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        for key in [
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_PREFIX",
            "GIT_QUARANTINE_PATH",
        ] {
            ensure!(std::env::var_os(key).is_none(), "unset {key} first");
        }
        let repo = Repository::discover(path)?;
        // Git for Windows rejects verbatim paths such as \\?\C:\repo.
        let current = canonicalize(repo.workdir().context("bare repository")?)?;
        let common = canonicalize(repo.commondir())?;
        let root = common.parent().context("missing worktree root")?.to_owned();
        ensure!(
            common.ends_with(".git")
                && !root
                    .to_str()
                    .context("expected UTF-8 path")?
                    .contains(['\n', '\r']),
            "expected a regular Git checkout"
        );
        let workers = root.with_file_name(format!(
            ".graft-{}",
            root.file_name()
                .context("missing checkout name")?
                .to_string_lossy()
        ));
        let state = common.join("graft");
        directory(&state)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(state.join("lock"))?;
        lock.lock()?;
        directory(&state.join("records"))?;
        if !vacant(&workers)? {
            directory(&workers)?;
        }
        if !vacant(&common.join("worktrees"))? {
            directory(&common.join("worktrees"))?;
        }
        Ok(Self {
            root,
            common,
            state,
            workers,
            current,
            registration: std::sync::Mutex::new(()),
            _lock: lock,
        })
    }

    fn record(&self, name: &str) -> PathBuf {
        self.state.join("records").join(format!("{name}.json"))
    }
    fn admin(&self, w: &Workspace) -> PathBuf {
        self.common.join("worktrees").join(w.id())
    }
    fn save(&self, w: &Workspace) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.state)?;
        serde_json::to_writer(&mut file, w)?;
        file.flush()?;
        file.persist(self.record(&w.name))?;
        Ok(())
    }

    pub fn inspect(&self, name: &str) -> Result<Workspace> {
        validate(name)?;
        let w: Workspace = serde_json::from_slice(
            &fs::read(self.record(name)).with_context(|| format!("reading workspace {name}"))?,
        )?;
        ensure!(
            w.name == name
                && w.path == self.workers.join(w.id())
                && w.token.len() >= 6
                && w.token.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid workspace record"
        );
        for id in [&w.head, &w.base_index, &w.base_work] {
            ensure!(
                id.len() == 40 && Oid::from_str(id).is_ok(),
                "invalid object ID"
            );
        }
        Ok(w)
    }
    pub fn list(&self) -> Result<Vec<Workspace>> {
        let mut rows = vec![];
        for entry in fs::read_dir(self.state.join("records"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                rows.push(
                    self.inspect(
                        path.file_stem()
                            .and_then(|s| s.to_str())
                            .context("bad filename")?,
                    )?,
                );
            }
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(rows)
    }

    pub fn create(&mut self, name: &str, opts: &CreateOptions) -> Result<Workspace> {
        Ok(self.create_many(&[name.to_owned()], opts, 1)?.remove(0))
    }

    /// A partial failure leaves successful siblings and interrupted records visible to list().
    pub fn create_many(
        &mut self,
        names: &[String],
        opts: &CreateOptions,
        jobs: usize,
    ) -> Result<Vec<Workspace>> {
        ensure!(
            !names.is_empty() && (1..=32).contains(&jobs),
            "expected names and 1..32 jobs"
        );
        let parent = match &opts.parent {
            Some(name) => Some(self.ready(name)?),
            None if self.current.starts_with(&self.workers) => Some(
                self.ready(
                    self.current
                        .file_name()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.strip_prefix("graft-"))
                        .context("unknown worker")?,
                )?,
            ),
            None => None,
        };
        let source = parent.as_ref().map_or(&self.current, |w| &w.path);
        let repo = Repository::open(source)?;
        ensure!(
            repo.state() == git2::RepositoryState::Clean,
            "Git operation in progress"
        );
        ensure!(
            !repo
                .config()?
                .get_bool("core.sparsecheckout")
                .unwrap_or(false),
            "sparse checkout is unsupported"
        );
        let start = repo.head()?.peel_to_commit()?;
        let head = start.id().to_string();
        let tree = start.tree_id().to_string();
        if opts.cache_target {
            ensure!(
                repo.is_path_ignored("target/")? && start.tree()?.get_name("target").is_none(),
                "cache must be ignored and untracked"
            );
            ensure!(
                fs::symlink_metadata(source.join("target"))?.is_dir(),
                "expected real target directory"
            );
        }
        let mut unique = HashSet::new();
        for name in names {
            validate(name)?;
            let id = format!("graft-{name}");
            ensure!(
                unique.insert(name.to_ascii_lowercase())
                    && vacant(&self.record(name))?
                    && vacant(&self.workers.join(&id))?
                    && vacant(&self.common.join("worktrees").join(&id))?
                    && repo
                        .find_reference(&format!("refs/heads/graft/{name}"))
                        .is_err(),
                "workspace or branch exists: {name}"
            );
        }
        let (index, work) = if opts.inherit && !changes::is_clean(&repo, false)? {
            changes::snapshot(source)?
        } else {
            (tree.clone(), tree.clone())
        };
        let inherited = index != tree || work != tree;
        ensure!(
            repo.head()?.target() == Some(start.id()),
            "source moved during snapshot"
        );
        directory(&self.workers)?;
        directory(&self.common.join("worktrees"))?;
        let cache = if opts.cache_target && names.len() == 1 {
            let src = source.to_owned();
            let parent = self.workers.clone();
            Some(std::thread::spawn(move || {
                populate::prepare_cache(&src, &parent)
            }))
        } else {
            None
        };
        let template = if !opts.portable
            && !inherited
            && cfg!(any(target_os = "macos", target_os = "linux"))
        {
            populate::template(&self.common, &self.state, &head).ok()
        } else {
            None
        };
        let cache = cache
            .map(|thread| thread.join().expect("cache clone panicked"))
            .transpose()?;
        if template.is_none() {
            populate::check_tree(&start.tree()?)?;
        }
        let create = |name: &String| -> Result<Workspace> {
            let random = tempfile::Builder::new()
                .prefix("")
                .rand_bytes(20)
                .tempfile_in(&self.state)?;
            let mut w = Workspace {
                name: name.clone(),
                path: self.workers.join(format!("graft-{name}")),
                parent: parent.as_ref().map(|w| w.name.clone()),
                head: head.clone(),
                base_index: index.clone(),
                base_work: work.clone(),
                phase: Phase::Creating,
                inherited,
                accelerated: false,
                cache_target: opts.cache_target,
                token: random
                    .path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            };
            self.save(&w)?;
            self.setup(&mut w, template.as_ref())
                .with_context(|| format!("creating {name}; inspect with graft list"))?;
            if opts.cache_target {
                populate::cache(source, &w.path, cache.as_ref())?;
            }
            w.phase = Phase::Ready;
            self.save(&w)?;
            Ok(w)
        };
        let mut result = vec![];
        for chunk in names.chunks(jobs) {
            if chunk.len() == 1 {
                result.push(create(&chunk[0])?);
                continue;
            }
            std::thread::scope(|scope| -> Result<()> {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|name| scope.spawn(|| create(name)))
                    .collect();
                for handle in handles {
                    result.push(handle.join().expect("creation thread panicked")?);
                }
                Ok(())
            })?;
        }
        Ok(result)
    }

    fn setup(&self, w: &mut Workspace, template: Option<&populate::Template>) -> Result<()> {
        let repo = Repository::open(&self.root)?;
        let branch = w.branch();
        let reference = format!("refs/heads/{branch}");
        repo.reference(&reference, Oid::from_str(&w.head)?, false, "graft create")?;
        if w.inherited {
            for (key, oid) in w.pins() {
                repo.reference(&key, Oid::from_str(oid)?, false, "graft inherit")?;
            }
        }
        let admin = self.admin(w);
        if !w.inherited {
            let pending = tempfile::tempdir_in(&self.state)?;
            let dir = pending.path();
            let index = dir.join("index");
            if let Some(t) = template
                && populate::clone_source(t, &self.common, &self.workers, &w.path).is_ok()
            {
                fs::copy(t.root.join("index"), &index)?;
                w.accelerated = true;
            } else {
                populate::checkout_source(&self.common, &w.path, &index, &w.head)?;
            }
            // Publish a complete linked-worktree admin directory in one rename.
            // Git enumerates every worktree, even during concurrent creation.
            fs::write(dir.join("HEAD"), format!("ref: {reference}\n"))?;
            fs::write(dir.join("commondir"), "../..\n")?;
            fs::write(
                dir.join("gitdir"),
                format!("{}\n", git_path(&w.path.join(".git"))),
            )?;
            fs::write(dir.join("graft-owner"), w.identity()?)?;
            File::create_new(w.path.join(".git"))?
                .write_all(format!("gitdir: {}\n", git_path(&admin)).as_bytes())?;
            fs::rename(dir, admin)?;
        } else {
            let registration = self
                .registration
                .lock()
                .expect("registration lock poisoned");
            run(Command::new("git")
                .current_dir(&self.root)
                .args(["worktree", "add", "-q", "--no-checkout"])
                .arg(&w.path)
                .arg(branch))?;
            drop(registration);
            File::create_new(admin.join("graft-owner"))?.write_all(w.identity()?.as_bytes())?;
            changes::inherit(&w.path, &w.base_index, &w.base_work)?;
        }
        Ok(())
    }
}
