//! pixi and uv environments: a cached index of where they are, what they
//! cost and which are leftovers, and the removal of those.
//!
//! Finding them means walking home, so [`build`] is run by a batch job
//! (`sinteractive envs reindex`), as [`crate::usage`] is. [`clean`] works from
//! the index but looks at every candidate again before touching it.
//!
//! Only pixi **workspace** environments are ever removed: a lockfile rebuilds
//! them. Global tools, `pixi exec` environments and venvs are listed only.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::state::{atomic_write, StateDir};

/// An environment holding less than this is not worth calling a full copy.
const COPY_MIN_BYTES: u64 = 100 << 20;
/// Environments measured or deleted at once. The time goes on round trips to
/// the filesystem, not on CPU.
const IO_THREADS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A pixi workspace environment, in `.pixi/envs` or detached.
    Pixi,
    PixiGlobal,
    PixiExec,
    Venv,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Env {
    pub path: String,
    pub kind: Kind,
    /// The manifest pixi recorded when it built the environment.
    pub manifest: Option<String>,
    /// Last install or revalidation. Not the last use, which nothing records.
    pub installed_epoch: i64,
    /// Allocated bytes, a file linked twice inside counted once.
    pub bytes: u64,
    /// Bytes in files with no other hard link: what removal is sure to free.
    pub exclusive_bytes: u64,
    /// Directory entries.
    pub files: u64,
    /// The recorded manifest is gone, and none sits beside `.pixi`.
    pub orphan: bool,
    /// Directories with no files in them, as a scratch purge leaves.
    pub hollow: bool,
    /// Hash of the installed conda package names; equal means identical.
    pub packages: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvIndex {
    pub generated_epoch: i64,
    pub envs: Vec<Env>,
}

/// An [`Env`] with what only the whole index can say about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct Listed {
    #[serde(flatten)]
    pub env: Env,
    pub age_secs: i64,
    /// `orphan`, `hollow`, `copy`, `duplicate`, `misplaced`.
    pub flags: Vec<&'static str>,
}

/// Where to look and how to tell the kinds apart.
#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub roots: Vec<PathBuf>,
    /// `$PIXI_HOME`, else `~/.pixi`.
    pub pixi_home: PathBuf,
    /// Trees environments should not be in (Alpine's home and projects).
    pub forbidden: Vec<PathBuf>,
}

impl Layout {
    pub fn detect(home: &Path, user: &str, pixi_home: Option<PathBuf>) -> Self {
        let mut l = Layout {
            roots: vec![home.to_path_buf()],
            pixi_home: pixi_home.unwrap_or_else(|| home.join(".pixi")),
            forbidden: Vec::new(),
        };
        let scratch = Path::new("/scratch/alpine").join(user);
        if scratch.is_dir() {
            let projects = Path::new("/projects").join(user);
            l.forbidden = vec![home.to_path_buf(), projects.clone()];
            l.roots.extend([projects, scratch]);
        }
        l
    }
}

fn name_of(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

/// `<.pixi>/envs/<name>`, or `<workspace>-<digits>/envs/<name>` when detached.
fn in_envs_position(path: &Path) -> bool {
    let Some(envs) = path.parent().filter(|p| name_of(p) == "envs") else {
        return false;
    };
    let owner = envs.parent().map(name_of).unwrap_or("");
    owner == ".pixi"
        || owner
            .rsplit_once('-')
            .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether there is anything but directories under `path`. An unreadable
/// directory counts as something, so it is never taken for empty.
fn has_files(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return true;
    };
    for e in entries {
        let Ok(e) = e else { return true };
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                if has_files(&e.path()) {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// Gone for certain: not merely unreadable, and not on a filesystem that
/// this node has not mounted.
fn is_gone(path: &Path) -> bool {
    let top: PathBuf = path.components().take(3).collect();
    matches!(path.try_exists(), Ok(false)) && top.exists()
}

#[derive(Default)]
struct Size {
    bytes: u64,
    exclusive: u64,
    files: u64,
}

fn measure(path: &Path, seen: &mut HashSet<(u64, u64)>, size: &mut Size) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        size.files += 1;
        if meta.is_dir() {
            measure(&e.path(), seen, size);
        } else if meta.is_file() && (meta.nlink() == 1 || seen.insert((meta.dev(), meta.ino()))) {
            size.bytes += meta.blocks() * 512;
            if meta.nlink() == 1 {
                size.exclusive += meta.blocks() * 512;
            }
        }
    }
}

fn package_hash(env: &Path) -> Option<String> {
    let mut names: Vec<_> = fs::read_dir(env.join("conda-meta"))
        .ok()?
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n.to_str().is_some_and(|n| n.ends_with(".json")))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    let mut h = DefaultHasher::new();
    names.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// What is at `path`, if it is an environment. Sizes are left at zero: they
/// take a walk of it, which [`measure_all`] does.
fn classify(path: &Path, layout: &Layout) -> Option<Env> {
    let meta = fs::symlink_metadata(path).ok().filter(|m| m.is_dir())?;
    let marker = path.join("conda-meta").join("pixi");
    let global = path.parent() == Some(layout.pixi_home.join("envs").as_path());
    let exec = path.parent().map(name_of) == Some("cached-envs-v0");
    let venv = path.join("pyvenv.cfg").is_file();
    let hollow = !global && !exec && in_envs_position(path) && !has_files(path);
    let kind = if global && path.join("conda-meta").is_dir() {
        Kind::PixiGlobal
    } else if exec && path.join("conda-meta").is_dir() {
        Kind::PixiExec
    } else if venv {
        Kind::Venv
    } else if hollow
        || marker.is_file()
        // Older pixi wrote no marker, and a purge can take it.
        || (in_envs_position(path) && package_hash(path).is_some())
    {
        Kind::Pixi
    } else {
        return None;
    };

    let manifest = fs::read_to_string(&marker)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("manifest_path")?.as_str().map(String::from));
    // A project that moved keeps its `.pixi`, and the old path in the marker.
    let beside = in_envs_position(path)
        && path.ancestors().nth(2).is_some_and(|dot| {
            name_of(dot) == ".pixi"
                && dot.parent().is_some_and(|ws| {
                    ["pixi.toml", "pyproject.toml", "pixi.lock"]
                        .iter()
                        .any(|f| ws.join(f).exists())
                })
        });
    let orphan =
        kind == Kind::Pixi && !beside && manifest.as_deref().is_some_and(|m| is_gone(Path::new(m)));

    Some(Env {
        path: path.to_string_lossy().into_owned(),
        kind,
        manifest,
        installed_epoch: fs::metadata(&marker).map_or(meta.mtime(), |m| m.mtime()),
        bytes: 0,
        exclusive_bytes: 0,
        files: 0,
        orphan,
        hollow,
        packages: package_hash(path),
    })
}

/// `f` over every item, several at a time, results in the items' order. Both
/// measuring and deleting spend their time waiting on the filesystem.
fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let worker = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else {
                    return done;
                };
                done.push((i, f(item)));
            }
        };
        let threads: Vec<_> = (0..IO_THREADS).map(|_| scope.spawn(worker)).collect();
        threads
            .into_iter()
            .flat_map(|t| t.join().expect("a filesystem thread panicked"))
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

/// Fill in the sizes.
fn measure_all(envs: &mut [Env]) {
    let sizes = in_parallel(envs, |e| {
        let mut size = Size::default();
        measure(Path::new(&e.path), &mut HashSet::new(), &mut size);
        size
    });
    for (env, size) in envs.iter_mut().zip(sizes) {
        env.bytes = size.bytes;
        env.exclusive_bytes = size.exclusive;
        env.files = size.files;
    }
}

/// Delete one environment and the directories it leaves empty.
fn remove(path: &Path) -> std::io::Result<()> {
    fs::remove_dir_all(path)?;
    // A detached workspace leaves `<name>-<hash>/envs` behind; `remove_dir`
    // only takes them when empty, so of several siblings the last one does.
    for dir in path.ancestors().skip(1).take(2) {
        if name_of(dir) == ".pixi" || fs::remove_dir(dir).is_err() {
            break;
        }
    }
    Ok(())
}

fn walk(path: &Path, layout: &Layout, out: &mut Vec<Env>) {
    if let Some(env) = classify(path, layout) {
        out.push(env);
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for e in entries.flatten() {
        // `file_type` does not follow symlinks, so nothing is found twice.
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        // Package caches and VCS trees: large, and no environments inside.
        let skip = matches!(
            e.file_name().to_str(),
            Some(".git" | "node_modules" | "pkgs" | "uv-cache" | "archive-v0")
        ) && name_of(path) != "envs";
        if !skip {
            walk(&e.path(), layout, out);
        }
    }
}

/// Walk the roots. Slow on a big tree; run it in a job.
pub fn build(layout: &Layout, now: i64) -> EnvIndex {
    let mut envs = Vec::new();
    for root in &layout.roots {
        walk(root, layout, &mut envs);
    }
    envs.sort_by(|a, b| a.path.cmp(&b.path));
    envs.dedup_by(|a, b| a.path == b.path);
    measure_all(&mut envs);
    EnvIndex {
        generated_epoch: now,
        envs,
    }
}

pub fn write(dir: &StateDir, index: &EnvIndex) -> io::Result<()> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    serde_json::to_writer(&mut enc, index).map_err(io::Error::other)?;
    enc.flush()?;
    atomic_write(&dir.envs_file(), &enc.finish()?)
}

pub fn load(dir: &StateDir) -> Option<EnvIndex> {
    let file = fs::File::open(dir.envs_file()).ok()?;
    serde_json::from_reader(GzDecoder::new(file)).ok()
}

/// The index with flags and ages, the most bytes to free first.
pub fn list(index: &EnvIndex, layout: &Layout, now: i64) -> Vec<Listed> {
    let mut copies: HashMap<&str, usize> = HashMap::new();
    for p in index.envs.iter().filter_map(|e| e.packages.as_deref()) {
        *copies.entry(p).or_default() += 1;
    }
    let mut out: Vec<Listed> = index
        .envs
        .iter()
        .map(|e| {
            let full_copy = e.bytes >= COPY_MIN_BYTES && e.exclusive_bytes > e.bytes / 10 * 9;
            let duplicate = e.packages.as_deref().is_some_and(|p| copies[p] > 1);
            let misplaced = layout
                .forbidden
                .iter()
                .any(|f| Path::new(&e.path).starts_with(f));
            let flags = [
                (e.orphan, "orphan"),
                (e.hollow, "hollow"),
                (full_copy, "copy"),
                (duplicate, "duplicate"),
                (misplaced, "misplaced"),
            ]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect();
            Listed {
                age_secs: (now - e.installed_epoch).max(0),
                flags,
                env: e.clone(),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (b.env.exclusive_bytes, b.env.files)
            .cmp(&(a.env.exclusive_bytes, a.env.files))
            .then(a.env.path.cmp(&b.env.path))
    });
    out
}

/// Which environments [`clean`] takes: any that match any of these.
#[derive(Debug, Clone, Copy, Default)]
pub struct Select {
    pub orphans: bool,
    pub hollow: bool,
    /// Installed or revalidated longer ago than this many seconds.
    pub older_than_secs: Option<i64>,
}

impl Select {
    fn matches(&self, e: &Env, now: i64) -> bool {
        e.kind == Kind::Pixi
            && ((self.orphans && e.orphan)
                || (self.hollow && e.hollow)
                || self
                    .older_than_secs
                    .is_some_and(|s| now - e.installed_epoch > s))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct Cleaned {
    #[serde(flatten)]
    pub env: Env,
    pub removed: bool,
    /// Why a selected environment was left alone.
    pub kept: Option<String>,
}

/// The directory whose use means the environment is in use.
fn workspace_of(e: &Env) -> Option<PathBuf> {
    let beside = Path::new(&e.path)
        .ancestors()
        .nth(2)
        .filter(|d| name_of(d) == ".pixi")
        .and_then(Path::parent);
    let recorded = e.manifest.as_deref().and_then(|m| Path::new(m).parent());
    beside.or(recorded).map(Path::to_path_buf)
}

/// Look at each selected environment again and, when `delete`, remove those
/// still selected and not in use. `busy` holds the working directories of
/// queued jobs and the executables of running processes.
pub fn clean(
    index: &EnvIndex,
    layout: &Layout,
    select: Select,
    busy: &[PathBuf],
    now: i64,
    delete: bool,
) -> Vec<Cleaned> {
    let mut out = Vec::new();
    for old in index.envs.iter().filter(|e| select.matches(e, now)) {
        let path = Path::new(&old.path);
        let Some(mut env) = classify(path, layout).filter(|e| select.matches(e, now)) else {
            continue;
        };
        // Sizes are the index's: measuring again would take as long as it did.
        env.bytes = old.bytes;
        env.exclusive_bytes = old.exclusive_bytes;
        env.files = old.files;
        let workspace = workspace_of(&env);
        let in_use = busy
            .iter()
            .find(|b| b.starts_with(path) || workspace.as_ref().is_some_and(|w| b.starts_with(w)));
        let kept = in_use.map(|b| format!("in use: {}", b.display()));
        out.push(Cleaned {
            env,
            removed: false,
            kept,
        });
    }
    if delete {
        let results = in_parallel(&out, |c| {
            c.kept.is_none().then(|| remove(Path::new(&c.env.path)))
        });
        for (cleaned, result) in out.iter_mut().zip(results) {
            match result {
                Some(Ok(())) => cleaned.removed = true,
                Some(Err(e)) => cleaned.kept = Some(e.to_string()),
                None => {}
            }
        }
    }
    out.sort_by(|a, b| {
        b.env
            .exclusive_bytes
            .cmp(&a.env.exclusive_bytes)
            .then(a.env.path.cmp(&b.env.path))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86400;

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    /// A workspace at `<root>/<name>` with one installed environment.
    fn workspace(root: &Path, name: &str) -> PathBuf {
        let ws = root.join(name);
        put(&ws.join("pixi.toml"), "");
        let env = ws.join(".pixi/envs/default");
        put(
            &env.join("conda-meta/pixi"),
            &format!(r#"{{"manifest_path":"{}/pixi.toml"}}"#, ws.display()),
        );
        put(&env.join("conda-meta/jq-1.0.json"), "{}");
        env
    }

    fn layout(root: &Path) -> Layout {
        Layout {
            roots: vec![root.to_path_buf()],
            pixi_home: root.join(".pixi"),
            forbidden: vec![],
        }
    }

    fn detached(root: &Path, manifest: &Path) -> PathBuf {
        let env = root.join("detached/proj-123/envs/default");
        put(
            &env.join("conda-meta/pixi"),
            &format!(r#"{{"manifest_path":"{}"}}"#, manifest.display()),
        );
        env
    }

    fn found<'a>(index: &'a EnvIndex, path: &Path) -> &'a Env {
        index
            .envs
            .iter()
            .find(|e| Path::new(&e.path) == path)
            .unwrap_or_else(|| panic!("{} not found", path.display()))
    }

    #[test]
    fn kinds_orphans_and_hollows_are_told_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let live = workspace(root, "live");
        let gone = detached(root, &root.join("removed/pixi.toml"));
        let hollow = root.join("purged/.pixi/envs/default");
        fs::create_dir_all(hollow.join("conda-meta")).unwrap();
        put(&root.join(".pixi/envs/jq/conda-meta/jq-1.0.json"), "{}");
        put(&root.join("py/.venv/pyvenv.cfg"), "");
        put(&root.join("miniforge/conda-meta/history"), "");

        let index = build(&layout(root), 0);
        assert_eq!(index.envs.len(), 5, "a plain conda install is not listed");
        let e = found(&index, &live);
        assert_eq!((e.kind, e.orphan, e.hollow), (Kind::Pixi, false, false));
        assert!(found(&index, &gone).orphan);
        assert!(found(&index, &hollow).hollow);
        assert_eq!(
            found(&index, &root.join(".pixi/envs/jq")).kind,
            Kind::PixiGlobal
        );
        assert_eq!(found(&index, &root.join("py/.venv")).kind, Kind::Venv);
    }

    #[test]
    fn an_environment_without_a_marker_is_listed_and_measured() {
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().join("old/.pixi/envs/default");
        put(&env.join("conda-meta/jq-1.0.json"), "{}");
        let index = build(&layout(tmp.path()), 0);
        let e = found(&index, &env);
        assert_eq!((e.kind, e.orphan), (Kind::Pixi, false));
        assert_eq!(e.files, 2);
        assert!(e.bytes > 0);
    }

    #[test]
    fn a_moved_project_is_not_an_orphan() {
        let tmp = tempfile::tempdir().unwrap();
        workspace(tmp.path(), "before");
        fs::rename(tmp.path().join("before"), tmp.path().join("after")).unwrap();
        let index = build(&layout(tmp.path()), 0);
        assert!(!index.envs[0].orphan);
    }

    #[test]
    fn identical_environments_are_flagged_duplicate() {
        let tmp = tempfile::tempdir().unwrap();
        workspace(tmp.path(), "a");
        workspace(tmp.path(), "b");
        let l = layout(tmp.path());
        let got = list(&build(&l, 0), &l, 0);
        assert!(got.iter().all(|e| e.flags == ["duplicate"]), "{got:?}");
    }

    #[test]
    fn clean_is_a_dry_run_until_told_and_takes_only_what_was_selected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let live = workspace(root, "live");
        let gone = detached(root, &root.join("removed/pixi.toml"));
        let l = layout(root);
        let index = build(&l, 0);
        let orphans = Select {
            orphans: true,
            ..Select::default()
        };
        let got = clean(&index, &l, orphans, &[], DAY, false);
        assert_eq!(got.len(), 1);
        assert!(!got[0].removed && gone.exists());

        let got = clean(&index, &l, orphans, &[], DAY, true);
        assert!(got[0].removed);
        assert!(!root.join("detached/proj-123").exists());
        assert!(live.exists());
    }

    #[test]
    fn clean_leaves_what_is_in_use_and_never_takes_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let live = workspace(root, "live");
        put(&root.join(".pixi/envs/jq/conda-meta/jq-1.0.json"), "{}");
        let l = layout(root);
        let index = build(&l, 0);
        let all = Select {
            older_than_secs: Some(0),
            ..Select::default()
        };
        let now = crate::now_epoch() + DAY;
        let got = clean(&index, &l, all, &[root.join("live/sub")], now, true);
        assert_eq!(got.len(), 1, "the global tool is not a candidate");
        assert!(got[0].kept.as_deref().unwrap().starts_with("in use"));
        assert!(live.exists() && root.join(".pixi/envs/jq").exists());
    }

    #[test]
    fn an_environment_that_changed_since_the_index_is_looked_at_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let env = detached(root, &root.join("back/pixi.toml"));
        let l = layout(root);
        let index = build(&l, 0);
        assert!(index.envs[0].orphan);
        put(&root.join("back/pixi.toml"), "");
        let orphans = Select {
            orphans: true,
            ..Select::default()
        };
        assert!(clean(&index, &l, orphans, &[], 0, true).is_empty());
        assert!(env.exists());
    }
}
