//! Helpers shared by the subcommands: configuration, Slurm handle, palette,
//! JSON output, and target resolution. Keep this small; anything with real
//! logic belongs in `sint-core` where it can be unit-tested.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{anyhow, Result};
use sint_core::color::Palette;
use sint_core::config::{ColorMode, Config};
use sint_core::session::{resolve_index, resolve_target, sessions_only, SessionInfo, Target};
use sint_core::slurm::squeue::JobRow;
use sint_core::slurm::{Slurm, SlurmError};
use sint_core::state::StateDir;
use sint_core::time::format_short_duration;

/// Everything a command needs, built once at dispatch.
pub struct Ctx {
    pub cfg: Config,
    pub slurm: Slurm,
    pub state: StateDir,
}

impl Ctx {
    pub fn new() -> Self {
        let cfg = Config::from_env();
        let state = StateDir(cfg.cache_dir.clone());
        Ctx {
            cfg,
            slurm: Slurm::new(),
            state,
        }
    }

    /// Palette for stdout (reports) or stderr (narration).
    pub fn palette(&self, fd: i32) -> Palette {
        Palette::for_fd(ColorMode::from_env(), fd)
    }

    /// [`Ctx::palette`], but never risking the live terminal query (see
    /// [`Palette::for_fd_no_query`]). For narration right before exec'ing
    /// into an interactive zellij client (`attach`, launch-and-attach): a
    /// late reply to the query would otherwise land as raw escape bytes in
    /// that client's freshly drawn pane rather than at a shell prompt — the
    /// "control characters right after attaching" a laggy reconnect can
    /// trigger.
    pub fn palette_no_query(&self, fd: i32) -> Palette {
        Palette::for_fd_no_query(ColorMode::from_env(), fd)
    }

    /// The user's RUNNING+PENDING sinteractive sessions.
    pub fn sessions(&self) -> Result<Vec<JobRow>> {
        let rows = self.slurm.my_jobs(&["RUNNING", "PENDING"])?;
        Ok(sessions_only(&rows).into_iter().cloned().collect())
    }

    /// The user's RUNNING sinteractive sessions.
    pub fn running_sessions(&self) -> Result<Vec<JobRow>> {
        let rows = self.slurm.my_jobs(&["RUNNING"])?;
        Ok(sessions_only(&rows).into_iter().cloned().collect())
    }

    /// Whether this process runs inside an sinteractive session (the
    /// session exports `SINTERACTIVE_JOB_ID`). Attaching from inside one
    /// would nest multiplexers, so launch-and-attach and `attach` refuse.
    pub fn inside_session(&self) -> bool {
        self.cfg.job_id.is_some()
    }

    /// Resolve an optional CLI target: explicit JOBID/NAME, else the current
    /// session (`SINTERACTIVE_JOB_ID`), else an error naming the fix.
    ///
    /// A bare number passes through unchecked — deliberately no Slurm call,
    /// so a command that only needs the id (`events`) stays Slurm-free.
    /// [`Ctx::resolve_with_index`] is the variant that also reads a number
    /// as a `list` position, for callers that touch Slurm anyway.
    pub fn resolve(&self, target: Option<&str>) -> Result<u64> {
        match target {
            Some(t) => {
                let t = Target::parse(t);
                if let Target::JobId(id) = t {
                    return Ok(id);
                }
                let rows = self.sessions()?;
                resolve_target(&t, &rows).map_err(|e| anyhow!(e))
            }
            None => self
                .cfg
                .job_id
                .ok_or_else(|| anyhow!("no target given and not inside an sinteractive session")),
        }
    }

    /// [`Ctx::resolve`], but a bare number that no running session actually
    /// has is read as a 1-based position in `list`'s order instead of a
    /// literal job id (see [`resolve_index`]). Every caller here already
    /// talks to Slurm for other reasons (`attach` checks the job is
    /// RUNNING, `cancel` runs `scancel`), so the extra lookup adds no new
    /// round trip class — unlike [`Ctx::resolve`], which callers such as
    /// `events` rely on to stay Slurm-free for a bare job id.
    pub fn resolve_with_index(&self, target: Option<&str>) -> Result<u64> {
        if let Some(t) = target {
            if let Target::JobId(id) = Target::parse(t) {
                let running = self.running_sessions()?;
                return Ok(resolve_index(id, &running).unwrap_or(id));
            }
        }
        self.resolve(target)
    }

    /// [`Ctx::resolve`], reporting a no-match or ambiguous name on stderr in
    /// the 0.x wording (script line 2152) and returning `Ok(None)`; the
    /// caller then exits 1. A Slurm failure is still an `Err`.
    pub fn resolve_reporting(&self, target: Option<&str>) -> Result<Option<u64>> {
        self.report_resolve(self.resolve(target))
    }

    /// [`Ctx::resolve_reporting`], but resolving through
    /// [`Ctx::resolve_with_index`] so a bare number may also be a `list`
    /// position.
    pub fn resolve_reporting_with_index(&self, target: Option<&str>) -> Result<Option<u64>> {
        self.report_resolve(self.resolve_with_index(target))
    }

    /// The error reporting shared by [`Ctx::resolve_reporting`] and
    /// [`Ctx::resolve_reporting_with_index`].
    fn report_resolve(&self, result: Result<u64>) -> Result<Option<u64>> {
        match result {
            Ok(id) => Ok(Some(id)),
            Err(e) if e.downcast_ref::<SlurmError>().is_some() => Err(e),
            Err(e) => {
                let p = self.palette(2);
                let msg = e.to_string();
                let ambiguous = msg.starts_with("multiple ");
                match msg.rsplit_once(": ").filter(|_| ambiguous) {
                    Some((head, ids)) => {
                        eprint_error(&p, &format!("{head}:"));
                        eprintln!("  {}{ids}{}", p.id, p.reset);
                        eprintln!("{}Specify a JOBID instead.{}", p.dim, p.reset);
                    }
                    None => {
                        eprint_error(&p, &msg);
                        eprintln!(
                            "{}Run 'sinteractive list' to see available sessions.{}",
                            p.dim, p.reset
                        );
                    }
                }
                Ok(None)
            }
        }
    }
}

/// A RUNNING session with a node to talk to.
#[derive(Debug, Clone)]
pub struct RunningSession {
    pub job_id: u64,
    pub node: String,
}

impl Ctx {
    /// One session's status object: `None` when Slurm no longer knows the
    /// job (the CLI then reports `NOT_FOUND`).
    pub fn session_info(&self, job_id: u64) -> Result<Option<SessionInfo>> {
        Ok(self
            .slurm
            .job(job_id)?
            .map(|row| SessionInfo::from_row(&row, sint_core::now_epoch())))
    }

    /// `job_id` as a RUNNING session on a node, or an error saying why it
    /// is not one (`is not running (state: …)` / `not found`). A Slurm
    /// failure is a [`SlurmError`] underneath, which callers can tell apart.
    pub fn require_running(&self, job_id: u64) -> Result<RunningSession> {
        match self.slurm.job(job_id)? {
            Some(row) if row.state == "RUNNING" && !row.node.is_empty() => Ok(RunningSession {
                job_id,
                node: row.node,
            }),
            Some(row) => Err(anyhow!(
                "session {job_id} is not running (state: {})",
                row.state
            )),
            None => Err(anyhow!("job {job_id} not found")),
        }
    }

    /// Resolve `target` and require it to be RUNNING on a node. Anything
    /// else is reported on stderr and returns `Ok(None)`; the caller exits 1.
    pub fn resolve_running(&self, target: &str) -> Result<Option<RunningSession>> {
        let Some(job_id) = self.resolve_reporting_with_index(Some(target))? else {
            return Ok(None);
        };
        match self.require_running(job_id) {
            Ok(session) => Ok(Some(session)),
            Err(e) if e.downcast_ref::<SlurmError>().is_some() => Err(e),
            Err(e) => {
                let p = self.palette(2);
                let msg = e.to_string();
                eprint_error(&p, &msg);
                if msg.ends_with("not found") {
                    eprintln!(
                        "{}Run 'sinteractive list' to see available sessions.{}",
                        p.dim, p.reset
                    );
                }
                Ok(None)
            }
        }
    }
}

/// `ssh -o BatchMode=yes -o ConnectTimeout=N NODE REMOTE` with stdin closed:
/// the non-interactive hop every login-node command uses to reach a session.
pub fn ssh_batch(node: &str, connect_timeout: u32, remote: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        &format!("ConnectTimeout={connect_timeout}"),
        node,
        remote,
    ])
    .stdin(Stdio::null());
    cmd
}

/// Humanise squeue's pend reason (script line 722).
pub fn pend_reason(reason: &str) -> String {
    match reason {
        "Resources" => "waiting for free resources".to_string(),
        "Priority" => "waiting behind higher-priority jobs".to_string(),
        "None" | "" => "waiting for the job to start".to_string(),
        "BeginTime" => "waiting for its start time".to_string(),
        "Dependency" => "waiting on another job".to_string(),
        "Reservation" => "waiting for its reservation".to_string(),
        "JobHeldUser" | "JobHeldAdmin" => format!("held ({reason})"),
        "PartitionDown" | "PartitionInactive" => format!("partition is closed ({reason})"),
        // Slurm's catch-all for "the nodes this could run on are down,
        // drained or reserved" — in practice, a maintenance window.
        r if r.starts_with("ReqNodeNotAvail") => {
            "waiting: the nodes it needs are down or reserved".to_string()
        }
        // The limits are per user, per account or per QOS, and the name
        // says which; what the person needs to hear is that waiting for
        // free nodes will not help — one of their own jobs has to end.
        r if r.ends_with("Limit") && (r.starts_with("QOS") || r.starts_with("Assoc")) => {
            format!("waiting: you are at a limit ({r})")
        }
        other => format!("waiting ({other})"),
    }
}

impl Default for Ctx {
    fn default() -> Self {
        Self::new()
    }
}

/// Print a JSON value on one line, as every `--json` path does.
pub fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

/// `sinteractive: MSG` in the error colour on stderr — the 0.x
/// `${C_ERR}${C_BOLD}${PROG}:${C_RST}${C_ERR} …${C_RST}` line.
pub fn eprint_error(p: &Palette, msg: &str) {
    eprintln!(
        "{}{}sinteractive:{}{} {msg}{}",
        p.err, p.bold, p.reset, p.err, p.reset
    );
}

/// `N CPUs, MEM[, G GPU[s]]` — the resources line shared by `status` and
/// `agent-context` (script lines 1090-1093, 1163-1167).
pub fn resources_line(row: &JobRow) -> String {
    let cpus = row.cpus.map(|c| c.to_string()).unwrap_or_default();
    let mut res = format!("{cpus} CPUs, {}", row.min_memory);
    let gpus = sint_core::slurm::squeue::gpus_from_tres(&row.tres_per_node);
    if gpus > 0 {
        res.push_str(&format!(", {gpus} GPU"));
    }
    if gpus > 1 {
        res.push('s');
    }
    res
}

/// The running binary, to hand to `sbatch`/`srun`/`ssh` as the script that
/// runs the internal verbs (`__job`, `__attach`) — the 0.x `"$0"`.
pub fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().map_err(|e| anyhow!("cannot locate the sinteractive binary: {e}"))
}

/// The human `status` block (script line 1103): title line, then
/// `Partition:`/`Resources:`/`Elapsed:` and, for a RUNNING job, `Remaining:`
/// coloured by how much is left. Notices are the caller's to append.
pub fn render_status(info: &SessionInfo, p: &Palette) -> String {
    let (reset, bold, dim, id, key) = (&p.reset, &p.bold, &p.dim, &p.id, &p.key);
    // Green only for RUNNING; PENDING and every terminal state are things
    // you would want to notice, so they share the warning colour.
    let state_c = if info.state == "RUNNING" {
        &p.ok
    } else {
        &p.warn
    };
    let mut out = String::new();
    let mut title = format!("{bold}Session{reset} {id}{}{reset}", info.job_id);
    if let Some(name) = &info.name {
        title.push_str(&format!(" {bold}({name}){reset}"));
    }
    let on = match &info.node {
        Some(node) => format!(" {dim}on{reset} {id}{node}{reset}"),
        None => String::new(),
    };
    out.push_str(&format!("{title}: {state_c}{}{reset}{on}\n", info.state));
    let field = |label: &str| format!("  {key}{label:<11}{reset} ");
    out.push_str(&format!(
        "{}{}\n",
        field("Partition:"),
        info.partition.as_deref().unwrap_or("")
    ));
    let mut res = format!(
        "{} CPUs, {}",
        info.cpus.map(|c| c.to_string()).unwrap_or_default(),
        info.memory.as_deref().unwrap_or("")
    );
    if info.gpus > 0 {
        res.push_str(&format!(", {} GPU", info.gpus));
    }
    if info.gpus > 1 {
        res.push('s');
    }
    out.push_str(&format!("{}{res}\n", field("Resources:")));
    out.push_str(&format!(
        "{}{} {dim}(limit {}){reset}\n",
        field("Elapsed:"),
        info.elapsed.as_deref().unwrap_or(""),
        info.time_limit.as_deref().unwrap_or("")
    ));
    if let Some(remaining) = info.remaining_seconds {
        let rem_c = remaining_colour(remaining, p);
        out.push_str(&format!(
            "{}{rem_c}{}{reset}\n",
            field("Remaining:"),
            format_short_duration(remaining)
        ));
    }
    out
}

/// Colour for a remaining-time budget: red under 15 minutes, yellow under an
/// hour, green otherwise — the one number worth reading at a glance, so it
/// is coloured by how much of it is left rather than left the same shade all
/// session. Shared by `status`'s `Remaining:` line and `list`'s REMAINING
/// column.
pub fn remaining_colour(remaining: i64, p: &Palette) -> &str {
    if remaining < 900 {
        &p.err
    } else if remaining < 3600 {
        &p.warn
    } else {
        &p.ok
    }
}

/// Collapse a `$HOME` prefix to `~`, the way every path this tool shows a
/// person does.
pub fn tilde(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && path.starts_with(&h) => format!("~{}", &path[h.len()..]),
        _ => path.to_string(),
    }
}

/// [`render_status`] on stdout, followed by the session's active notices —
/// the full text behind the status line's "⚠ N notices" indicator, readable
/// without attaching (script line 1127). What `status`, `refresh` and
/// `ensure` all print.
pub fn print_status_human(ctx: &Ctx, info: &SessionInfo) {
    let p = ctx.palette(1);
    print!("{}", render_status(info, &p));
    for n in sint_core::notices::read(&ctx.state, info.job_id) {
        if n.text.is_empty() {
            continue;
        }
        let c = if n.is_severe() {
            format!("{}{}", p.err, p.bold)
        } else {
            p.warn.clone()
        };
        println!(
            "  {}{:<11}{} {c}{}{}",
            p.key, "Notice:", p.reset, n.text, p.reset
        );
    }
}

/// The "this verb needs a target outside a session" refusal, in the wording
/// `status`/`refresh`/`events` share. `true` when there is nothing to work
/// on and the caller should exit 1.
pub fn missing_target(ctx: &Ctx, target: Option<&str>, verb: &str) -> bool {
    if target.is_some() || ctx.cfg.job_id.is_some() {
        return false;
    }
    let p = ctx.palette(2);
    eprintln!(
        "{}{}Error:{}{} {verb} requires a JOBID or NAME outside a session.{}",
        p.err, p.bold, p.reset, p.err, p.reset
    );
    eprintln!(
        "{}Run 'sinteractive list' to see available sessions.{}",
        p.dim, p.reset
    );
    true
}

/// One row of the "other sessions" tables (script lines 826, 848): the
/// header when `row` is `None`.
pub fn session_table_line(row: Option<&JobRow>, p: &Palette) -> String {
    match row {
        None => format!(
            "  {}{:<10}  {:<14}  {:<10}  {:<10}{}",
            p.dim, "JOBID", "NODE", "ELAPSED", "TIMELIMIT", p.reset
        ),
        Some(r) => format!(
            "  {}{:<10}{}  {:<14}  {:<10}  {:<10}",
            p.id, r.job_id, p.reset, r.node, r.elapsed, r.time_limit
        ),
    }
}
