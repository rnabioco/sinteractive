//! `sinteractive envs reindex|ls|clean` — pixi and uv environments, and the
//! leftovers among them.
//!
//! `clean` lists what it would remove unless `--yes` is given (see
//! [`sint_core::envs`] for what it will and will not touch).

use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use sint_core::envs::{self, Cleaned, EnvIndex, Layout, Listed, Select};
use sint_core::quota::kb_to_size;
use sint_core::scratch;

use super::common::{eprint_error, Ctx};
use crate::cli::{EnvsArgs, EnvsCommand};

fn layout() -> Result<Layout> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(Layout::detect(
        &home,
        &std::env::var("USER").unwrap_or_default(),
        std::env::var_os("PIXI_HOME").map(PathBuf::from),
    ))
}

fn index(ctx: &Ctx) -> Result<EnvIndex> {
    envs::load(&ctx.state).ok_or_else(|| {
        anyhow!(
            "no environment index yet; build one with 'sinteractive envs reindex' (a batch job)"
        )
    })
}

fn submit_reindex(ctx: &Ctx, json: bool) -> Result<i32> {
    let exe = std::env::current_exe().context("cannot find the sinteractive binary")?;
    let wrap = format!(
        "'{}' envs reindex --run",
        exe.display().to_string().replace('\'', "'\\''")
    );
    let args = [
        "-J",
        "envs-index",
        "--comment=envs-index",
        "-t",
        "04:00:00",
        "-c",
        "1",
        "--mem=4G",
        "--wrap",
        &wrap,
    ]
    .map(String::from);
    let job_id = ctx.slurm.sbatch(&args)?;
    if json {
        println!(r#"{{"job_id":{job_id},"name":"envs-index"}}"#);
    } else {
        println!("submitted job {job_id} (envs-index); 'sinteractive envs ls' reads the result");
    }
    Ok(0)
}

/// What must not be removed from under its user: where queued and running
/// jobs work, and what processes on this node are executing. A failed
/// `squeue` is an error, so nothing is deleted blind.
fn busy(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let jobs = ctx
        .slurm
        .run("squeue", &["--me", "--noheader", "-o", "%Z"])?;
    // A job working in home says nothing about which environment it uses.
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut out: Vec<PathBuf> = jobs
        .lines()
        .map(|l| PathBuf::from(l.trim()))
        .filter(|p| !p.as_os_str().is_empty() && Some(p) != home.as_ref())
        .collect();
    if let Ok(procs) = std::fs::read_dir("/proc") {
        out.extend(
            procs
                .flatten()
                .filter_map(|p| std::fs::read_link(p.path().join("exe")).ok()),
        );
    }
    Ok(out)
}

fn size(bytes: u64) -> String {
    kb_to_size(bytes / 1024)
}

fn print_ls(listed: &[Listed], age_secs: i64) {
    println!("index {}h old", age_secs / 3600);
    println!(
        "{:>9} {:>9} {:>9} {:>5}  FLAGS  PATH",
        "SIZE", "OWN", "FILES", "AGE"
    );
    for l in listed {
        println!(
            "{:>9} {:>9} {:>9} {:>4}d  {}  {}",
            size(l.env.bytes),
            size(l.env.exclusive_bytes),
            l.env.files,
            l.age_secs / 86400,
            if l.flags.is_empty() {
                "-".to_string()
            } else {
                l.flags.join(",")
            },
            l.env.path
        );
    }
}

fn print_clean(done: &[Cleaned], yes: bool) {
    if done.is_empty() {
        println!("nothing to clean");
        return;
    }
    for c in done {
        println!(
            "{:>9} {:>9}  {}{}",
            size(c.env.exclusive_bytes),
            c.env.files,
            c.env.path,
            c.kept
                .as_deref()
                .map(|k| format!("  (kept, {k})"))
                .unwrap_or_default()
        );
    }
    let going: Vec<&Cleaned> = done
        .iter()
        .filter(|c| c.removed || (!yes && c.kept.is_none()))
        .collect();
    let bytes = size(going.iter().map(|c| c.env.exclusive_bytes).sum());
    let files: u64 = going.iter().map(|c| c.env.files).sum();
    if yes {
        println!(
            "removed {} environments: at least {bytes}, {files} files",
            going.len()
        );
    } else {
        println!(
            "would remove {} environments: at least {bytes}, {files} files; pass --yes to do it",
            going.len()
        );
    }
}

fn execute(ctx: &Ctx, command: EnvsCommand) -> Result<i32> {
    let now = sint_core::now_epoch();
    match command {
        EnvsCommand::Reindex { run: true, .. } => {
            envs::write(&ctx.state, &envs::build(&layout()?, now))?;
        }
        EnvsCommand::Reindex { json, .. } => return submit_reindex(ctx, json),
        EnvsCommand::Ls { json } => {
            let index = index(ctx)?;
            let listed = envs::list(&index, &layout()?, now);
            if json {
                println!("{}", serde_json::to_string(&listed)?);
            } else {
                print_ls(&listed, (now - index.generated_epoch).max(0));
            }
        }
        EnvsCommand::Clean {
            orphans,
            hollow,
            older_than,
            yes,
            json,
        } => {
            let older_than_secs = older_than
                .map(|a| {
                    scratch::parse_age(&a)
                        .ok_or_else(|| anyhow!("bad age '{a}': use e.g. 60d, 36h, 12w"))
                })
                .transpose()?;
            let select = Select {
                orphans,
                hollow,
                older_than_secs,
            };
            let done = envs::clean(&index(ctx)?, &layout()?, select, &busy(ctx)?, now, yes);
            if json {
                println!("{}", serde_json::to_string(&done)?);
            } else {
                print_clean(&done, yes);
            }
        }
    }
    Ok(0)
}

pub fn run(args: EnvsArgs) -> Result<i32> {
    let ctx = Ctx::new();
    let json = matches!(
        args.command,
        EnvsCommand::Reindex { json: true, .. }
            | EnvsCommand::Ls { json: true }
            | EnvsCommand::Clean { json: true, .. }
    );
    execute(&ctx, args.command).or_else(|e| {
        if json {
            println!("{}", serde_json::json!({ "error": format!("{e:#}") }));
        } else {
            eprint_error(&ctx.palette(2), &format!("{e:#}"));
        }
        Ok(1)
    })
}
