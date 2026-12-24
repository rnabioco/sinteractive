---
name: hpc-envs
description: Create, reuse, rebuild and remove pixi and uv environments on the Bodhi and Alpine (CU Boulder/CURC) clusters — where environments and caches may live on each, how to find an existing environment before making one, sharing one across git worktrees, running them in Slurm jobs, and finding orphaned or purged ones. Use before `pixi init`, `pixi install`, `pixi add`, `uv venv`, `uv sync` or `uv tool install`, before setting PIXI_CACHE_DIR or UV_CACHE_DIR, when starting work in a worktree, and when cleaning up disk space or file counts.
---

# Environments

**Reuse before you create.** An environment is tens of thousands of files, and
one made for a worktree tends to outlive it.

Where environments and caches may live differs per cluster, and getting it
wrong is expensive on both. Detect the cluster and read **only that file** in
this skill's directory:

```bash
[ -d /scratch/alpine ] && echo alpine || { [ -d /beevol ] && echo bodhi; }
```

- **Alpine** (CU Boulder / CURC) → `alpine.md`
- **Bodhi** → `bodhi.md`

## The ladder

Stop at the first rung that works.

1. **A module** or container (`hpc-software`). No environment.
2. **Run it once**: `pixi exec -s samtools samtools view ...`, `uvx ruff check`.
3. **A tool on PATH**: `pixi global install NAME`, or `uv tool install NAME`
   for a pure-Python CLI. `pixi global list` and `uv tool list` first.
4. **An environment that exists.** Look before creating:

   ```bash
   git worktree list | head -1         # the main checkout, in a worktree
   pixi workspace register list        # shared, named workspaces
   pixi workspace environment list     # environments this manifest defines
   ```

5. **A new environment in the existing manifest**: a `[feature.X]` plus a line
   in `[environments]`, with a `solve-group` when versions must agree.
6. **A new workspace**, for a new project only. Commit `pixi.toml` and
   `pixi.lock`.

**pixi or uv?** uv for a pure-Python project with a `pyproject.toml`. pixi as
soon as anything non-Python is needed (samtools, R, a compiler, CUDA), with
Python packages in `[pypi-dependencies]` of the same manifest. Do not put a
separate `.venv` inside a pixi workspace, and do not `pip install` into one.

## In a worktree

A worktree needs its own environment only when the branch changes `pixi.toml`
or `pixi.lock`, or when the project is installed editable and the branch
changes its source. Otherwise borrow the main checkout's:

```bash
main=$(git worktree list --porcelain | sed -n '1s/^worktree //p')
pixi run -m "$main/pixi.toml" --frozen pytest
```

- A **command** runs in your current directory. A **task** from `[tasks]` runs
  in the manifest's directory, so it would act on the main checkout's code.
- An editable install points at the main checkout's source. If the branch
  changes that source, the borrowed environment tests the wrong code.

## The cache is configured once

**Never point `PIXI_CACHE_DIR`, `UV_CACHE_DIR` or `--cache-dir` at `/tmp`, a
scratchpad or a per-job path.** `/tmp` is another device: every file is copied
instead of hard-linked, so each environment costs gigabytes, and the cache is
lost with the node. If an install fails, fix the install.

## In jobs

Install once, then run without installing:

```bash
pixi install --frozen -e ENV
sbatch --wrap 'pixi run --as-is -e ENV python step.py'
```

`--as-is` never solves or installs, so array tasks cannot race each other. For
uv: `uv sync --frozen` once, then `uv run --frozen --no-sync`. Installing is
compute: do it in an allocation (`hpc-compute`).

## Missing files

Neither tool notices a file missing from an installed environment, and
`pixi run` may quietly use a system binary of the same name.

| Symptom | Repair |
|---|---|
| command or module missing from a pixi env | `pixi reinstall -e ENV` |
| `pixi install` fails with "No such file" | `pixi clean cache --conda -y`, reinstall |
| import fails in a venv | `uv sync --reinstall` |
| still fails after that | `uv cache clean PKG`, then `uv sync --reinstall` |

## Removing

```bash
pixi clean            # this workspace's environments
pixi clean -e ENV     # one of them
```

Removing an environment someone may still use is the user's decision: list what
you would remove, with its age and size, and ask. Remove only what a lockfile
can rebuild, and nothing a running or queued job is using.

## Leftovers

Neither tool prunes across projects. `sinteractive envs` does:

```bash
sinteractive envs reindex    # a batch job: finds every environment
sinteractive envs ls         # size, files, age, flags (--json)
sinteractive envs clean --orphans --hollow          # lists only
sinteractive envs clean --older-than 60d --yes      # deletes
```

`clean` takes pixi workspace environments only, looks at each again before
removing it, and keeps any a queued job or local process is using. Run it
without `--yes` first, show the user the list, and add `--yes` only when they
agree. `OWN` is what removal is sure to free; `AGE` is since the last install,
not the last use.

Flags: `orphan` (manifest gone), `hollow` (no files), `copy` (not hard-linked
to a cache), `duplicate` (same packages as another), `misplaced` (on Alpine,
under `/home` or `/projects`).
