use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Compare clean worktree creation and removal in a temporary local clone.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Root of a trusted local Git checkout. Only the committed HEAD is used.
    #[arg(default_value = ".")]
    repository: PathBuf,
    /// Measured runs per tool after one warmup each.
    #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..=1000))]
    runs: u32,
}

fn run(dir: &Path, program: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("start {}", program.display()))?;
    ensure!(
        out.status.success(),
        "{} {args:?}: {}",
        program.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    run(dir, Path::new("git"), args)
}

fn trial(repo: &Path, graft: &Path, head: &str, use_graft: bool) -> Result<[f64; 2]> {
    let start = Instant::now();
    let path = if use_graft {
        PathBuf::from(run(
            repo,
            graft,
            &["create", "--clean", "graft-bench-trial"],
        )?)
    } else {
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "graft-bench-trial",
                "../worker",
                "HEAD",
            ],
        )?;
        repo.join("../worker")
    };
    let create = start.elapsed();
    ensure!(
        path.join(".git").is_file() && git(&path, &["rev-parse", "HEAD"])? == head,
        "wrong checkout"
    );
    ensure!(
        git(&path, &["status", "--porcelain"])?.is_empty(),
        "dirty checkout"
    );
    let start = Instant::now();
    if use_graft {
        run(repo, graft, &["remove", "graft-bench-trial"])?;
    } else {
        git(repo, &["worktree", "remove", "../worker"])?;
        git(repo, &["branch", "-d", "graft-bench-trial"])?;
    }
    let remove = start.elapsed();
    ensure!(!path.try_exists()?, "checkout was not removed");
    Ok([create, remove].map(|duration| duration.as_secs_f64() * 1000.0))
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    (samples[(samples.len() - 1) / 2] + samples[samples.len() / 2]) / 2.0
}

fn main() -> Result<()> {
    let args = Args::parse();
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_QUARANTINE_PATH",
    ] {
        ensure!(env::var_os(key).is_none(), "unset {key} first");
    }
    let graft = env::current_exe()?.with_file_name(format!("graft{}", env::consts::EXE_SUFFIX));
    let source = env::current_dir()?.join(args.repository);
    let head = git(&source, &["rev-parse", "--verify", "HEAD"])?;
    let version = run(&source, &graft, &["--version"])?;
    println!(
        "{version} | {} | {} {}",
        git(&source, &["--version"])?,
        env::consts::OS,
        env::consts::ARCH
    );
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    git(
        tmp.path(),
        &[
            "clone",
            "--quiet",
            "--local",
            "--shared",
            "--no-checkout",
            "--",
            source.to_str().context("expected UTF-8 path")?,
            "repo",
        ],
    )?;
    git(&repo, &["checkout", "--quiet", "--detach", &head])?;
    println!(
        "{} tracked files; times in milliseconds",
        git(&repo, &["ls-files", "-z"])?.matches('\0').count()
    );
    println!("run      tool        create     remove");
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..=args.runs {
        let label = if round == 0 {
            "warmup".to_owned()
        } else {
            round.to_string()
        };
        for index in [0, 1].map(|i| (i + round as usize) % 2) {
            let tool = ["git", "graft"][index];
            let [create, remove] = trial(&repo, &graft, &head, index == 1)?;
            println!("{label:<8} {tool:<8} {create:9.2} {remove:10.2}");
            if round != 0 {
                samples[index].push([create, remove]);
            }
        }
    }
    tmp.close()?;
    for (tool, rows) in ["git", "graft"].into_iter().zip(samples) {
        let [create, remove] = [0, 1].map(|i| median(rows.iter().map(|row| row[i]).collect()));
        println!("median   {tool:<8} {create:9.2} {remove:10.2}");
    }
    Ok(())
}
