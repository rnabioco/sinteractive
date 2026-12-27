#!/usr/bin/env bash
# Install the sinteractive binary without pulling it out from under anything
# that is running it.
#
#   scripts/install-bin.sh BUILT_BINARY DESTDIR
#
# Every running session is a copy of this binary executing on a compute
# node (it is the zellij server), and every attached `launch`/`attach` is
# another one on a login node. On an NFS home — Alpine's — unlinking or
# renaming over the file they are executing from another node makes the
# inode go away underneath them: the next page they fault in comes back
# ESTALE and the process dies with SIGBUS. The server goes first ("Lost
# connection to the Zellij server"), then the client on the login node
# ("Bus error (core dumped)"). `install DEST` and `mv NEW DEST` both do
# that, so neither is used on DEST.
#
# Instead each build lands in its own directory beside DESTDIR,
# DESTDIR/../lib/sinteractive/<id>/sinteractive (<id> = first 12 hex of its
# sha256, so reinstalling the same build is a no-op), and
# DESTDIR/sinteractive is a symlink swapped into place atomically. std::env::current_exe() resolves through the symlink, so a
# session keeps spawning helpers from the build it started on rather than
# mixing zellij client and server versions across an upgrade.
#
# Old builds are pruned, but only ones nothing can still be running: a job
# runs the build that was current when its launch client started, which is
# before it was submitted, so everything installed since the earliest
# submit time in the user's queue is kept, plus the two newest builds from
# before it (the one that job runs, and one of slack for clock skew). With
# no squeue, or no jobs, the current build and the two before it stay.
# When in doubt, keep: the cost of a stale copy is 50 MB of disk, the cost
# of a wrong deletion is a dead session.
set -eu

src=$1
dest=$2
name=sinteractive

[ -f "$src" ] || { echo "install-bin: $src is not a file" >&2; exit 1; }
mkdir -p "$dest"
dest=${dest%/}
libdir=$(dirname "$dest")/lib/$name

id_of() { sha256sum "$1" | cut -c1-12; }

# A pre-existing regular file is the old, in-place install; sessions are
# running that inode right now. Give it a second name (pruned below like any
# old build) so the symlink can take over without dropping its last link.
if [ -f "$dest/$name" ] && [ ! -L "$dest/$name" ]; then
  old=".$name-$(id_of "$dest/$name")"
  [ -e "$dest/$old" ] || ln "$dest/$name" "$dest/$old"
fi

id=$(id_of "$src")
new=$libdir/$id/$name
if [ ! -f "$new" ]; then
  mkdir -p "$libdir/$id"
  install -m 0755 "$src" "$new.tmp.$$"
  mv -f "$new.tmp.$$" "$new"
fi

# The link is relative so the whole prefix can move, unless DESTDIR is itself
# a symlink to somewhere else, where ../lib would not lead back. The swap is
# a rename, so no reader ever sees a missing `sinteractive`.
if [ "$(cd -P "$(dirname "$dest")" && pwd)" = "$(dirname "$(cd -P "$dest" && pwd)")" ]; then
  target=../lib/$name/$id/$name
else
  target=$(cd "$libdir/$id" && pwd)/$name
fi
ln -sfn "$target" "$dest/$name.tmp.$$"
mv -Tf "$dest/$name.tmp.$$" "$dest/$name"
echo "installed $dest/$name -> $target"

# --- prune -----------------------------------------------------------------

# Earliest submit time among this user's jobs (every user's, for a root
# install), as epoch seconds; empty when there is nothing queued or no
# scheduler to ask.
earliest_submit() {
  local who times t e min=""
  if [ "$(id -u)" = 0 ]; then who=(-a); else who=(-u "${USER:-$(id -un)}"); fi
  times=$(squeue -h "${who[@]}" -o '%V' 2>/dev/null) || return 0
  for t in $times; do
    e=$(date -d "$t" +%s 2>/dev/null) || return 0
    if [ -z "$min" ] || [ "$e" -lt "$min" ]; then min=$e; fi
  done
  printf '%s' "$min"
}

# Builds other than the one just linked, newest first. DESTDIR/.sinteractive-*
# is where builds went before they moved to lib/; those age out the same way.
older=()
while IFS= read -r line; do
  older+=("${line#* }")
done < <(
  for f in "$libdir"/????????????/"$name" "$dest"/."$name"-????????????; do
    [ -f "$f" ] || continue
    [ "$f" = "$new" ] && continue
    printf '%s %s\n' "$(stat -c %Y "$f")" "$f"
  done | sort -rn
)

since=$(earliest_submit)
keep_after=2   # builds older than $since to keep (the one in use, plus slack)
kept=0
for f in "${older[@]}"; do
  if [ -n "$since" ] && [ "$(stat -c %Y "$f")" -ge "$since" ]; then
    continue  # installed since a job was submitted: may be what it runs
  fi
  if [ "$kept" -lt "$keep_after" ]; then
    kept=$((kept + 1))
    continue
  fi
  rm -f "$f"
  case $f in "$libdir"/*) rmdir "$(dirname "$f")" 2>/dev/null || true ;; esac
  echo "pruned $f"
done
