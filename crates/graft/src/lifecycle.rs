use super::*;

fn on_group<T: Send>(
    group: &mut [Workspace],
    operation: impl Fn(&mut Workspace) -> Result<T> + Sync,
) -> Vec<Result<T>> {
    if let [w] = group {
        return vec![operation(w)];
    }
    std::thread::scope(|scope| {
        let operation = &operation;
        let handles: Vec<_> = group
            .iter_mut()
            .map(|w| scope.spawn(move || operation(w)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("cleanup thread panicked"))
            .collect()
    })
}

impl Store {
    fn verify(&self, w: &Workspace) -> Result<Repository> {
        let admin = self.admin(w);
        ensure!(
            fs::symlink_metadata(&admin)?.is_dir()
                && fs::symlink_metadata(&w.path)?.is_dir()
                && fs::symlink_metadata(w.path.join(".git"))?.is_file()
                && fs::read_to_string(admin.join("graft-owner"))? == w.identity()?,
            "workspace identity changed"
        );
        let repo = Repository::open(&w.path)?;
        let backlink = fs::read_to_string(admin.join("gitdir"))?;
        ensure!(
            canonicalize(repo.path())? == admin
                && canonicalize(repo.commondir())? == self.common
                && canonicalize(repo.workdir().context("missing worktree")?)? == w.path
                && canonicalize(Path::new(backlink.trim_end()))? == w.path.join(".git"),
            "workspace links changed"
        );
        ensure!(
            repo.find_reference("HEAD")?.symbolic_target()
                == Some(&format!("refs/heads/{}", w.branch())),
            "worker switched branch"
        );
        if w.inherited {
            for (key, oid) in w.pins() {
                ensure!(
                    repo.find_reference(&key)?.target() == Some(Oid::from_str(oid)?),
                    "baseline changed"
                );
            }
        }
        Ok(repo)
    }
    pub(crate) fn ready(&self, name: &str) -> Result<Workspace> {
        let w = self.inspect(name)?;
        ensure!(w.phase == Phase::Ready, "incomplete workspace: {name}");
        let repo = self.verify(&w)?;
        if w.cache_target {
            ensure!(
                repo.is_path_ignored("target/")?
                    && run(Command::new("git").current_dir(&w.path).args([
                        "ls-files",
                        "--cached",
                        "--others",
                        "--exclude-standard",
                        "-z",
                        "--",
                        "target"
                    ]))?
                    .is_empty(),
                "cached target must stay ignored"
            );
        }

        Ok(w)
    }
    pub fn status(&self, name: &str) -> Result<Vec<u8>> {
        let w = self.ready(name)?;
        run(Command::new("git")
            .current_dir(&w.path)
            .args(["status", "--short", "--branch"]))
    }
    pub fn diff(&self, name: &str) -> Result<Vec<u8>> {
        let w = self.ready(name)?;
        changes::diff(&w.path, &w.base_work)
    }
    pub fn preview(&self, name: &str, destination: &str) -> Result<String> {
        let w = self.ready(name)?;
        changes::integrate(&w, destination, false)
    }
    pub fn merge(&mut self, name: &str, destination: &str) -> Result<String> {
        let w = self.ready(name)?;
        changes::integrate(&w, destination, true)
    }

    /// Discard authorizes deleting local files, including ignored ones, never commits.
    pub fn remove(&mut self, name: &str, discard: bool) -> Result<()> {
        self.remove_many(&[name.to_owned()], discard)
    }

    /// Check all independent leaves before deleting any. Only worktree-local
    /// operations run in parallel; branch and pin updates stay serialized.
    pub fn remove_many(&mut self, names: &[String], discard: bool) -> Result<()> {
        let rows = self.list()?;
        let mut unique = HashSet::new();
        let mut pending = Vec::new();
        for name in names {
            ensure!(unique.insert(name), "duplicate workspace: {name}");
            let w = self.inspect(name)?;
            ensure!(self.current != w.path, "leave the workspace first");
            ensure!(
                !rows.iter().any(|row| row.parent.as_ref() == Some(name)),
                "remove children first"
            );
            pending.push(w);
        }
        const JOBS: usize = 4;
        let mut changed = Vec::with_capacity(pending.len());
        for group in pending.chunks_mut(JOBS) {
            for result in on_group(group, |w| self.check_removal(w, discard)) {
                changed.push(result?);
            }
        }
        for (group, changed) in pending.chunks_mut(JOBS).zip(changed.chunks(JOBS)) {
            let results = on_group(group, |w| self.remove_files(w, discard));
            // Complete successful siblings even if one worktree became busy.
            let mut failure = None;
            for ((w, changed), result) in group.iter().zip(changed).zip(results) {
                if let Err(err) = result.and_then(|()| self.finish_removal(w, discard, *changed)) {
                    failure.get_or_insert_with(|| err.context(format!("removing {}", w.name)));
                }
            }
            if let Some(err) = failure {
                return Err(err);
            }
        }
        Ok(())
    }

    fn check_removal(&self, w: &Workspace, discard: bool) -> Result<bool> {
        let repo = self.verify(w)?;
        let admin = self.admin(w);
        ensure!(
            repo.state() == git2::RepositoryState::Clean
                && vacant(&admin.join("index.lock"))?
                && vacant(&admin.join("locked"))?,
            "workspace busy or locked"
        );
        let changed = repo.head()?.target() != Some(Oid::from_str(&w.head)?);
        if !discard {
            ensure!(
                !changed && w.phase == Phase::Ready,
                "preserving commits or unfinished workspace"
            );
            if w.inherited {
                let clean = repo.head()?.peel_to_commit()?.tree_id().to_string();
                ensure!(
                    w.base_work == clean && w.base_index == clean,
                    "preserving inherited edits; review before --discard"
                );
            }
            // A clean checkout at its original HEAD needs no temporary index or
            // tree writes. Git still performs its own non-forced removal check.
            if !w.inherited
                && repo.head()?.peel_to_commit()?.tree_id().to_string() == w.base_work
                && w.base_work == w.base_index
                && !repo
                    .config()?
                    .get_bool("core.sparsecheckout")
                    .unwrap_or(false)
                && changes::is_clean(&repo, true).unwrap_or(false)
            {
                return Ok(false);
            }
            let (index, work) = changes::snapshot(&w.path)?;
            ensure!(
                index == w.base_index && work == w.base_work,
                "worker changes; refusing removal"
            );
            ensure!(
                run(Command::new("git").current_dir(&w.path).args([
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "-z"
                ]))?
                .is_empty(),
                "ignored files present; refusing removal"
            );
        }
        Ok(changed)
    }
    fn remove_files(&self, w: &mut Workspace, discard: bool) -> Result<()> {
        self.verify(w)?;
        ensure!(vacant(&self.admin(w).join("locked"))?, "worktree locked");
        w.phase = Phase::Removing;
        self.save(w)?;
        if discard && w.accelerated {
            fs::remove_dir_all(&w.path)?;
        } else {
            let mut cmd = Command::new("git");
            cmd.current_dir(&self.root).args(["worktree", "remove"]);
            if discard {
                cmd.arg("--force");
            }
            if let Err(err) = run(cmd.arg(&w.path)) {
                if self.verify(w).is_ok() && !discard {
                    w.phase = Phase::Ready;
                    self.save(w)?;
                }
                return Err(err);
            }
        }
        Ok(())
    }
    fn finish_removal(&self, w: &Workspace, discard: bool, changed: bool) -> Result<()> {
        if discard && w.accelerated {
            let root = Repository::open(&self.root)?;
            root.find_worktree(&w.id())?.prune(None)?;
        }
        self.finish(w, !changed)
    }
    fn finish(&self, w: &Workspace, drop_branch: bool) -> Result<()> {
        ensure!(
            vacant(&w.path)? && vacant(&self.admin(w))?,
            "workspace still present"
        );
        if drop_branch {
            let repo = Repository::open(&self.root)?;
            let mut tx = repo.transaction()?;
            let key = format!("refs/heads/{}", w.branch());
            tx.lock_ref(&key)?;
            ensure!(
                repo.find_reference(&key)?.target() == Some(Oid::from_str(&w.head)?),
                "worker branch moved"
            );
            tx.remove(&key)?;
            tx.commit()?;
        }
        if w.inherited && w.phase == Phase::Removing {
            let repo = Repository::open(&self.root)?;
            for (key, oid) in w.pins() {
                match repo.find_reference(&key) {
                    Ok(_) => {
                        run(Command::new("git").current_dir(&self.root).args([
                            "update-ref",
                            "--no-deref",
                            "-d",
                            &key,
                            oid,
                        ]))?;
                    }
                    Err(e) if e.code() == git2::ErrorCode::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        fs::remove_file(self.record(&w.name))?;
        Ok(())
    }
    /// Clear verified templates and forget records only after Git and the worktree are gone.
    pub fn gc(&mut self) -> Result<Vec<String>> {
        let rows = self.list()?;
        let mut report = populate::gc_templates(&self.state)?;
        for w in &rows {
            if !w.inherited
                && vacant(&w.path)?
                && vacant(&self.admin(w))?
                && !rows.iter().any(|c| c.parent.as_ref() == Some(&w.name))
            {
                self.finish(w, false)?;
                report.push(format!("forgot {}; retained any branch", w.name));
            } else if self.ready(&w.name).is_err() {
                report.push(format!("inspect {} manually: {}", w.name, w.path.display()));
            }
        }
        Ok(report)
    }
}
