use anyhow::Result;
use clap::{Parser, Subcommand};
use graft::{CreateOptions, DEFAULT_DESTINATION, Store, Workspace};
use std::io::{self, Write};

/// Git-native workspaces for parallel development
#[derive(Parser)]
#[command(name = "graft", version)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create worktrees with local edits, printing one path per name
    Create {
        #[arg(required = true)]
        names: Vec<String>,
        /// Start from a named workspace instead of the current checkout
        #[arg(long, value_name = "WORKSPACE")]
        from: Option<String>,
        /// Start at HEAD without staged, unstaged or untracked files
        #[arg(long)]
        clean: bool,
        /// Clone a trusted ignored Cargo target directory
        #[arg(long)]
        cache_target: bool,
        /// Use Git checkout instead of a prepared filesystem clone
        #[arg(long)]
        portable: bool,
    },
    /// List workspace paths and lifecycle states
    List,
    /// Show workspace parentage
    Tree,
    /// Print the workspace record as JSON
    Inspect { name: String },
    /// Show Git status in a workspace
    Status { name: String },
    /// Binary patch relative to inherited content
    Diff { name: String },
    /// Preview the merged tree, failing on conflicts
    Conflicts {
        name: String,
        #[arg(long, default_value = DEFAULT_DESTINATION, value_name = "BRANCH")]
        into: String,
    },
    /// Squash into a branch that is not checked out
    Merge {
        name: String,
        #[arg(long, default_value = DEFAULT_DESTINATION, value_name = "BRANCH")]
        into: String,
    },
    /// Remove workspaces after checking for unsaved changes
    Remove {
        #[arg(required = true)]
        names: Vec<String>,
        /// Delete local changes and ignored files; retain branches with commits
        #[arg(long)]
        discard: bool,
    },
    /// Reclaim verified templates and reconcile missing workspaces
    Gc,
}

fn tree(rows: &[Workspace], parent: Option<&str>, depth: usize) {
    for w in rows.iter().filter(|w| w.parent.as_deref() == parent) {
        println!("{}{}", "  ".repeat(depth), w.name);
        tree(rows, Some(&w.name), depth + 1);
    }
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut store = Store::open(".")?;
    match cli.command {
        Action::Create {
            names,
            from,
            clean,
            cache_target,
            portable,
        } => {
            for w in store.create_many(
                &names,
                &CreateOptions {
                    parent: from,
                    inherit: !clean,
                    cache_target,
                    portable,
                },
                4,
            )? {
                println!("{}", w.path.display());
            }
        }
        Action::List => {
            for w in store.list()? {
                println!("{}\t{:?}\t{}", w.name, w.phase, w.path.display());
            }
        }
        Action::Tree => tree(&store.list()?, None, 0),
        Action::Inspect { name } => {
            println!("{}", serde_json::to_string_pretty(&store.inspect(&name)?)?)
        }
        Action::Status { name } => io::stdout().write_all(&store.status(&name)?)?,
        Action::Diff { name } => io::stdout().write_all(&store.diff(&name)?)?,
        Action::Conflicts { name, into } => println!("{}", store.preview(&name, &into)?),
        Action::Merge { name, into } => println!("{}", store.merge(&name, &into)?),
        Action::Remove { names, discard } => store.remove_many(&names, discard)?,
        Action::Gc => {
            for line in store.gc()? {
                println!("{line}");
            }
        }
    }
    Ok(())
}
