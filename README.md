# Graft

Start a new Git worktree without stashing your unfinished work. Graft brings your local edits along, then lets you review and merge **only the changes you make in the new workspace**.

Graft's workflow is closely based on [Rift](https://github.com/anomalyco/rift). Both tools let you start a new workspace from another workspace’s unfinished changes. Graft uses linked Git worktrees, so each workspace has its own branch and staging area in the same repository.

## Quick start

With Rust and Git 2.50+ installed, run this from the Graft repository:

```sh
cargo install --path crates/graft-cli --locked
```

In a test repository with at least one commit, try writing a login guide while keeping a draft out of the commit. Run these steps in the same terminal.

### 1. Start a draft, then create a workspace

```sh
echo 'Unfinished draft' >> notes.txt
login=$(graft create login)
git worktree list
```

`$login` holds the path to the new workspace. Look for `graft/login` in the worktree list. Both checkouts now have a copy of `notes.txt`.

### 2. Make a change and review it

```sh
echo '# Login guide' >> "${login:?}/login.md"
graft status login
graft diff login
```

`status` shows both the draft and the new guide. `diff` shows only `login.md`, because the draft was already there when you started.

### 3. Check for conflicts and merge

```sh
graft conflicts login
graft merge login
git show --stat graft-integration
```

If the preview reports a conflict, resolve it before merging. Otherwise, `merge` saves the new changes as one commit on `graft-integration`. The last command should list only `login.md`. Your original branch and draft stay untouched.

## More ways to work

| To… | Run |
|---|---|
| Start from the last commit without local edits | `graft create experiment --clean` |
| Try another approach based on `login` | `graft create alternative --from login` |
| Create several workspaces at once | `graft create api ui tests` |
| View parent and child workspaces | `graft tree` |
| Merge into an existing branch that isn't checked out | `graft merge login --into review` |
| Remove a workspace, checking for unsaved work first | `graft remove login` |

By default, Graft includes staged, unstaged and non-ignored untracked files. Use `--clean` if any of those files should stay private.

## How Graft compares

| | Graft | `git worktree add` | [Rift v0.0.13](https://github.com/anomalyco/rift/tree/v0.0.13) |
|---|---|---|---|
| Repository | Shared | Shared | Separate snapshot |
| Starts from | Local edits or `--clean` | Commit or branch | Local edits |
| Bring changes back | Preview and squash the new edits | Merge or cherry-pick commits | Transfer commits or apply a patch |

[Benchmarks and disk usage](benchmarks/README.md) · [Rust library](crates/graft)
