#!/usr/bin/env bash
# Assemble the private test instance outside the caller's git repositories.
set -euo pipefail
umask 077
if [[ $# != 3 ]]; then
    echo "usage: prepare.sh <psibase-git> <psinet-packages> <new-short-path>" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd -P)
base=$(cd "$1" && pwd -P)
packages=$(cd "$2" && pwd -P)
psio_base=$(cd "${PSIO_SOURCE:-$base/external/psio}" && pwd -P)
patch="$here/../signed-headers.patch"
if [[ ! -f $patch ]]; then patch="$here/signed-headers.patch"; fi
test -r "$patch"
if [[ -n ${PSIBASE_CLI:-} ]]; then
    test -x "$PSIBASE_CLI"
    cli=$(cd "$(dirname "$PSIBASE_CLI")" && pwd -P)/$(basename "$PSIBASE_CLI")
fi
pin=0e388c6b8025f6ed0c75dc99e4758736409d22fb
# The node is built without optimisation of its own crates unless
# PSINODEW_PROFILE=release. A boot's transactions expire 120 seconds after the
# boot command starts, so a large package set needs the release build.
profile=${PSINODEW_PROFILE:-debug}
case $profile in
    debug) release= ;;
    release) release=--release ;;
    *) echo "PSINODEW_PROFILE is debug or release" >&2; exit 2 ;;
esac
psio=c9504032f069cdb49c6d6b7f6cf6a7add4a0413d
git -C "$base" cat-file -e "$pin^{commit}"
git -C "$psio_base" cat-file -e "$psio^{commit}"
test -r "$packages/index.json"
target=""
if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
    mkdir -p "$CARGO_TARGET_DIR"
    target=$(cd "$CARGO_TARGET_DIR" && pwd -P)
fi
mkdir "$3"
cd "$3"
work=$(pwd -P)
python3 - <<'PY'
from pathlib import Path
import os
path = "run/charlie/sock" if os.getenv("PSINODEW_MESH") == "1" else "run/sock"
if len(str(Path.cwd()/path).encode()) >= 104:
    raise SystemExit("Use a shorter absolute path for the Unix socket")
PY
mkdir -p tools scratch src kit/share/psibase/packages
node_bins=(--bin psinoder --bin psinodew-check)
if [[ ${PSINODEW_MESH:-0} == 1 ]]; then
    node_bins+=(--bin mesh-headers)
    cp "$here"/{mesh,change,record}.py tools/
else
    cp "$here"/{setup,boot,start,check,get,stop}.sh "$here"/test-bridge.py tools/
fi
export TMPDIR="$work/scratch"
git -C "$base" archive "$pin" | tar -xf - -C src
mkdir -p src/external/psio
git -C "$psio_base" archive "$psio" | tar -xf - -C src/external/psio
(cd src && git apply "$patch")
cp "$here/psinodew-check.rs" src/rust/node/psinode/src/bin/
if [[ ${PSINODEW_MESH:-0} == 1 ]]; then
    cp "$here/mesh-headers.rs" src/rust/node/psinode/src/bin/
fi
cp "$packages/index.json" "$packages"/*.psi kit/share/psibase/packages/
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-3}
if [[ -n ${cli:-} ]]; then
    cp "$cli" kit/psibase
else
    (cd src/rust && cargo build --offline --locked --release --target-dir "$work/scratch/cli" \
        -p psibase-cli --bin psibase)
    cp scratch/cli/release/psibase kit/
fi
target=${target:-"$work/scratch/target"}
(cd src/rust/node && cargo build --offline --locked ${release:+"$release"} --target-dir "$target" \
    -p psinode "${node_bins[@]}")
# The tools of the instance run the programs from one place, whichever
# profile and target folder built them.
mkdir -p scratch/bin
cp "$target/$profile"/{psinoder,psinodew-check} scratch/bin/
if [[ ${PSINODEW_MESH:-0} == 1 ]]; then
    cp "$target/$profile"/mesh-headers scratch/bin/
fi
if [[ ${PSINODEW_MESH:-0} == 1 ]]; then
    python3 -B tools/mesh.py init
else
    bash tools/setup.sh
fi
printf 'Ready in %s\n' "$work"
