# Environments on Bodhi

`$HOME`, projects and `~/scratch` are one BeeGFS filesystem, so pixi and uv
hard-link from the cache into environments. A linked environment costs few
bytes, but still tens of thousands of directory entries, and file count counts
against the quota.

## Fixed locations

| What | Where |
|---|---|
| pixi cache | `~/.cache/pixi` |
| uv cache | `~/.cache/uv` |
| project environments | in the workspace: `.pixi/envs/`, `.venv/` |

In `~/.bashrc`:

```bash
export PIXI_CACHE_DIR=$HOME/.cache/pixi
export UV_CACHE_DIR=$HOME/.cache/uv
```

The uv line matters in an sinteractive session, which sets `XDG_CACHE_HOME`;
without it uv grows a second cache under `~/.cache/sinteractive/`. Check before
installing:

```bash
pixi info | grep 'Cache dir'; uv cache dir
```

## Not on Bodhi

- **No `detached-environments`.** A detached environment outlives its
  worktree. An in-tree `.pixi` is removed with it.
- **No cache under `/tmp`.** Besides being another device, it is cleaned by
  age, which leaves half-extracted packages.
- **No `cp -r` of an environment.** That is a full copy; install from the
  lockfile instead.

## Cleaning

Remove old environments **first**, then caches. Clearing a cache that
environments still link to frees nothing and leaves each with a private copy.

```bash
pixi clean cache --exec -y     # one-off `pixi exec` environments
uv cache prune                 # unused uv cache entries
```

After deleting on the user's behalf, run `sinteractive quota check`.
