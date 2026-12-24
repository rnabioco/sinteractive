# Environments on Alpine (CU Boulder / CURC)

## The rule

**No environment, cache, tool install or managed Python in `$HOME` or in
`/projects`. Scratch only.** `$HOME` is 2 GB. `/projects` is backed up, and
backup space is not for things a lockfile can rebuild. `/projects` holds
manifests, lockfiles and code.

Several pixi and uv defaults land in `$HOME`, so each needs a redirect.

## Setup

`~/.config/hpc-envs.sh`, sourced from `~/.bashrc` and at the top of job
scripts:

```bash
S=/scratch/alpine/$USER
export PIXI_CACHE_DIR=$S/.cache/pixi
export PIXI_HOME=$S/pixi-home              # global envs, bin, manifest
export UV_CACHE_DIR=$S/.cache/uv
export UV_PYTHON_INSTALL_DIR=$S/uv/python
export UV_PYTHON_BIN_DIR=$S/uv/bin
export UV_TOOL_DIR=$S/uv/tools
export UV_TOOL_BIN_DIR=$S/uv/bin
export PIP_CACHE_DIR=$S/.cache/pip
export PATH=$S/pixi-home/bin:$S/uv/bin:$PATH
```

`~/.config/pixi/config.toml` (variables are not expanded, so write the user
name out):

```toml
detached-environments = "/scratch/alpine/USERNAME/pixi-envs"

[cache]
root = "/scratch/alpine/USERNAME/.cache/pixi"

[package-cache]
validation = "fast"    # re-fetch cached packages that have lost files
```

With `detached-environments`, a workspace in `/projects` gets `.pixi/envs` as a
symlink into scratch. Keep that directory separate from the cache.

uv has no equivalent setting outside preview features, so name the environment
per project, before `uv venv`, `uv sync` or `uv run`:

```bash
export UV_PROJECT_ENVIRONMENT=/scratch/alpine/$USER/venvs/PROJECT
```

The `pixi` and `uv` executables stay wherever their installer put them.

## Before the first install

Every path printed must be under `/scratch/alpine`:

```bash
source ~/.config/hpc-envs.sh
echo "$PIXI_HOME"
pixi info | grep 'Cache dir'
pixi config list detached-environments
uv cache dir; uv tool dir; uv python dir
```

If one is not, fix the configuration first. Do not install and move it later.

## Scratch is purged

CURC removes files 90 days after they were created, however recently they were
used. An old environment or cache ends up with holes, or as a directory tree
with no files in it, and nothing reports it. Do not `touch` files to keep them:
CURC treats that as circumvention.

List the empty skeletons, which are safe to remove:

```bash
for e in /scratch/alpine/$USER/pixi-envs/*/envs/*/; do
  [ -z "$(find "$e" -type f -print -quit)" ] && echo "$e"
done
```

Treat an environment older than 60 days as due for a rebuild:

```bash
find /scratch/alpine/$USER/pixi-envs -maxdepth 5 -path '*/conda-meta/pixi' -mtime +60
```

Rebuild the cache along with the environment: a new environment hard-linked
from an old cache may inherit the old files' age. Do this in a job, with none
of your other jobs using these environments:

```bash
pixi clean && pixi clean cache -y && pixi install --frozen -e ENV
uv cache clean && uv sync --frozen --reinstall
```

The global manifest, `$PIXI_HOME/manifests/pixi-global.toml`, is purged too.
Keep a copy in `/projects`. An environment a publication depends on goes to
PetaLibrary as a `pixi-pack` archive.

Run `pixi clean` before deleting a workspace or worktree: a detached
environment is not removed with it.
