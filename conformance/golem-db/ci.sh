#!/usr/bin/env bash
# CI driver for the golem-db conformance kit; also usable locally.
#
# The crate under test is ../../golem-api (golem-db's API on the arkiv
# engine). It pins golem-db `main` as a git dependency. This script fetches
# the test suites that are written against golem-db's API, points them at
# that crate by renaming one dependency, and checks their results.
#
#   ci.sh setup <golem-db-ref>
#       Check out golem-db at <golem-db-ref> (a full commit SHA or a branch)
#       into work/golemdb, for its crates/conformance, and point that crate
#       at golem-api. Fails clearly when a step no longer applies.
#   ci.sh track <golem-db-ref>
#       Rewrite golem-api/Cargo.toml to build against golem-db at
#       <golem-db-ref> instead of the pinned revision. For runs that follow
#       upstream; it leaves the working tree modified.
#   ci.sh kit
#       golem-api's own checks: rustfmt, clippy and its tests, which compare
#       it with golem-db's engine call by call.
#   ci.sh in-repo
#       golem-db's crates/conformance: on golem-db's own engine through
#       golem-api (nothing may fail), then on the arkiv engine, checked
#       against expected-failures/in-repo.txt.
#   ci.sh setup-bench <golem-db-ref>
#       Check out golem-db at <golem-db-ref>, one that has crates/bench (the
#       load benchmarks of golem-db pull request 182), into work/bench, apply
#       load-bench.patch and point the crate at golem-api.
#   ci.sh bench-smoke
#       Build that benchmark and run its smoke scenario on golem-db and on the
#       arkiv engine. The two runs must agree on how many records every query
#       matched and returned.
#   ci.sh bench <scenario> <backend> <out-dir> <db-dir>
#       One scenario (a name under crates/bench/scenarios, or a path) on one
#       backend. BENCH_MEMORY_MAX (for example 8G) runs it in a memory
#       cgroup, as crates/bench/suites.toml asks for the standard run.
#
# The arkiv engine's object cache (ARKIV_OBJECT_CACHE_MIB, golem-api) is
# 2 GiB by default, and a full one takes two to three times that in memory.
# Unless the caller sets ARKIV_OBJECT_CACHE_MIB, the kit uses the sizes for
# memory-restricted setups (docs/signed-proposer-v1.md, "Memory-restricted
# setups"): 64 MiB for kit, in-repo and bench-smoke, whose states are
# small, and for bench under BENCH_MEMORY_MAX 1/32 of that limit (at least
# 8 MiB, at most the default). bench without BENCH_MEMORY_MAX keeps the
# default.
#
# CONFORMANCE_COUNTS=any skips the comparison of how many tests ran and were
# ignored (for runs that follow upstream branches, where tests are added).
#
# Until 2026-11-30 the kit also ran the external harness
# (golem-db-conformance-testing: a spec suite, an SQLite oracle and a load
# tool). Upstream moved its conformance tests into golem-db and that
# repository is gone; README.md has the last results.
set -euo pipefail

KIT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$KIT/../.." && pwd)"
API="$REPO/golem-api"
# Checkouts and build output, ignored by git.
WORK="$KIT/work"
GOLEM_DB_URL=https://github.com/Arkiv-Network/golemdb.git
export CARGO_TARGET_DIR="$WORK/target"

# Tests run and ignored at the pinned revisions (.github/workflows/golem-conformance.yml).
IN_REPO_RUN=100
IN_REPO_IGNORED=8
if [ "${CONFORMANCE_COUNTS:-pinned}" = any ]; then
    IN_REPO_RUN=any IN_REPO_IGNORED=any
fi

die() {
    echo "::error::$*" >&2
    exit 1
}

# The object cache of tests and smokes with small states, in MiB.
SMALL_CACHE_MIB=64

caller_cache() { # whether the caller set ARKIV_OBJECT_CACHE_MIB
    [ -n "${ARKIV_OBJECT_CACHE_MIB:-}" ] || return 1
    echo "arkiv engine object cache: ARKIV_OBJECT_CACHE_MIB=$ARKIV_OBJECT_CACHE_MIB (set by the caller)"
}

small_cache() {
    caller_cache && return
    export ARKIV_OBJECT_CACHE_MIB="$SMALL_CACHE_MIB"
    echo "arkiv engine object cache: ARKIV_OBJECT_CACHE_MIB=$SMALL_CACHE_MIB (tests and smokes)"
}

capped_cache() { # <memory limit: bytes, or a number with K, M, G or T as systemd takes it>
    caller_cache && return
    [[ "$1" =~ ^([0-9]+)([KMGT]?)$ ]] ||
        die "cannot size the object cache from BENCH_MEMORY_MAX=$1: set ARKIV_OBJECT_CACHE_MIB"
    local mib=$((10#${BASH_REMATCH[1]}))
    case "${BASH_REMATCH[2]}" in
        "") mib=$((mib >> 20)) ;;
        K) mib=$((mib >> 10)) ;;
        G) mib=$((mib << 10)) ;;
        T) mib=$((mib << 20)) ;;
    esac
    mib=$((mib / 32))
    [ "$mib" -ge 8 ] || mib=8
    [ "$mib" -le 2048 ] || mib=2048
    export ARKIV_OBJECT_CACHE_MIB="$mib"
    echo "arkiv engine object cache: ARKIV_OBJECT_CACHE_MIB=$mib" \
        "(BENCH_MEMORY_MAX=$1: 1/32 of it, at least 8, at most 2048)"
}

checkout() { # <dir> <url> <ref>: a clean checkout of a commit or branch tip
    [ -d "$1/.git" ] || git init --quiet "$1"
    git -C "$1" fetch --quiet "$2" "$3" ||
        die "cannot fetch $3 from $2 (a pinned commit that upstream dropped must be re-pinned)"
    git -C "$1" -c advice.detachedHead=false checkout --quiet --force FETCH_HEAD
    git -C "$1" clean --quiet -fd
}

# Replaces the one line `$2` of file `$1` with a dependency on golem-api.
use_kit_crate() {
    local file="$1" line="$2"
    grep -qxF "$line" "$file" ||
        die "$file no longer has the line '$line'; the kit must be ported"
    local kit="golemdb-api = { package = \"arkiv-golem-api\", path = \"$API\" }"
    sed -i "s|^$(printf '%s' "$line" | sed 's/[][\.*^$]/\\&/g')\$|$kit|" "$file"
    grep -qxF "$kit" "$file" || die "could not rewrite $file"
}

need() { # <dir> <what>
    [ -e "$1" ] || die "$2 is missing: run '$0 setup' first (see README.md)"
}

setup() {
    local golem_ref="$1"
    mkdir -p "$WORK"
    checkout "$WORK/golemdb" "$GOLEM_DB_URL" "$golem_ref"
    echo "golem-db: $(git -C "$WORK/golemdb" log -1 --format='%H %s')"
    if [ -f "$WORK/golemdb/crates/conformance/Cargo.toml" ]; then
        use_kit_crate "$WORK/golemdb/crates/conformance/Cargo.toml" "golemdb-api.workspace = true"
    else
        echo "golem-db $golem_ref has no crates/conformance: only 'kit' applies"
    fi
}

# Points every golem-db dependency of golem-api at one revision. Cargo then
# re-resolves those packages and keeps the rest of Cargo.lock.
track() {
    local rev
    rev="$(git ls-remote "$GOLEM_DB_URL" "$1" | cut -f1 | head -n1)"
    [ -n "$rev" ] || rev="$1" # already a commit
    grep -q 'git = "https://github.com/Arkiv-Network/golemdb", rev = "' "$API/Cargo.toml" ||
        die "golem-api/Cargo.toml no longer pins golem-db by rev; the kit must be ported"
    sed -i "s|\\(git = \"https://github.com/Arkiv-Network/golemdb\", rev = \"\\)[0-9a-f]*\"|\\1$rev\"|" "$API/Cargo.toml"
    echo "golem-api now builds against golem-db $rev"
}

kit() {
    small_cache
    cd "$API"
    cargo fmt -- --check
    cargo clippy --all-targets -- -D warnings
    cargo test
}

# check <name> <backend> <expected-failures> <run> <ignored> -- <command...>
check() {
    local name="$1" backend="$2" list="$3" run="$4" ignored="$5"
    shift 6
    echo "::group::$name"
    local status=0
    GOLEMDB_BACKEND="$backend" python3 "$KIT/check-tests.py" --name "$name" \
        --expected-failures "$KIT/expected-failures/$list" \
        --expected-run "$run" --expected-ignored "$ignored" -- "$@" || status=1
    echo "::endgroup::"
    [ "$status" = 0 ] || echo "::error::$name diverged from expected-failures/$list"
    return "$status"
}

in_repo() {
    need "$WORK/golemdb/crates/conformance" "golem-db's crates/conformance"
    small_cache
    cd "$WORK/golemdb"
    local test=(cargo test -p golemdb-conformance --no-fail-fast)
    "${test[@]}" --no-run
    local status=0
    check "golem-db crates/conformance on golem-db (control)" golemdb none.txt \
        "$IN_REPO_RUN" "$IN_REPO_IGNORED" -- "${test[@]}" || status=1
    check "golem-db crates/conformance on arkiv" arkiv in-repo.txt \
        "$IN_REPO_RUN" "$IN_REPO_IGNORED" -- "${test[@]}" || status=1
    return "$status"
}

# The golem-db revision golem-api builds against.
pinned_rev() {
    sed -n 's|^real = .*git = "https://github.com/Arkiv-Network/golemdb", rev = "\([0-9a-f]*\)".*|\1|p' "$API/Cargo.toml"
}

setup_bench() {
    mkdir -p "$WORK"
    checkout "$WORK/bench" "$GOLEM_DB_URL" "$1"
    echo "golem-db: $(git -C "$WORK/bench" log -1 --format='%H %s')"
    local manifest="$WORK/bench/crates/bench/Cargo.toml"
    [ -f "$manifest" ] || die "golem-db $1 has no crates/bench"
    git -C "$WORK/bench" apply --check "$KIT/load-bench.patch" ||
        die "conformance/golem-db/load-bench.patch no longer applies to golem-db $1; the kit must be ported"
    git -C "$WORK/bench" apply "$KIT/load-bench.patch"
    use_kit_crate "$manifest" "golemdb-api.workspace = true"
    # The benchmark opens golem-db's MDBX store itself and hands it to
    # Database::from_store, so its store crates must be the ones golem-api
    # was built with, not the checkout's.
    local rev crate
    rev="$(pinned_rev)"
    [ -n "$rev" ] || die "golem-api/Cargo.toml no longer pins golem-db by rev; the kit must be ported"
    for crate in golemdb-storage golemdb-storage-mdbx; do
        grep -qxF "$crate.workspace = true" "$manifest" ||
            die "$manifest no longer has the line '$crate.workspace = true'; the kit must be ported"
        sed -i "s|^$crate\\.workspace = true\$|$crate = { git = \"https://github.com/Arkiv-Network/golemdb\", rev = \"$rev\" }|" "$manifest"
    done
}

bench_binary() {
    need "$WORK/bench/crates/bench" "golem-db's crates/bench"
    cd "$WORK/bench"
    cargo build --release -p golemdb-bench
}

bench() { # <scenario> <backend> <out-dir> <db-dir>
    bench_binary
    local scenario="$1"
    [ -f "$scenario" ] || scenario="crates/bench/scenarios/$1.toml"
    [ -f "$scenario" ] || die "no such scenario: $1"
    local run=(env GOLEMDB_BACKEND="$2" "$CARGO_TARGET_DIR/release/golemdb-bench" "$scenario" --out "$3" --db-dir "$4")
    if [ -n "${BENCH_MEMORY_MAX:-}" ]; then
        capped_cache "$BENCH_MEMORY_MAX"
        run=(systemd-run --user --scope --quiet -p "MemoryMax=$BENCH_MEMORY_MAX" -p MemorySwapMax=0 "${run[@]}")
    fi
    "${run[@]}"
}

bench_smoke() {
    bench_binary
    small_cache
    local dir backend
    dir="$(mktemp -d)"
    for backend in golemdb arkiv; do
        echo "::group::load benchmark smoke on $backend"
        GOLEMDB_BACKEND="$backend" "$CARGO_TARGET_DIR/release/golemdb-bench" \
            crates/bench/scenarios/smoke.toml --out "$dir/$backend" --db-dir "$dir/db-$backend"
        echo "::endgroup::"
    done
    # commit, records, query, matches, returned: the same on both engines.
    local status=0
    diff <(cut -d, -f1-5 "$dir/golemdb/queries.csv") <(cut -d, -f1-5 "$dir/arkiv/queries.csv") ||
        status=1
    rm -rf "$dir"
    [ "$status" = 0 ] || die "the load benchmark's queries matched differently on the two engines"
}

usage() {
    echo "usage: $0 setup <golem-db-ref> | track <golem-db-ref> | kit | in-repo | setup-bench <golem-db-ref> | bench-smoke | bench <scenario> <backend> <out-dir> <db-dir>" >&2
    exit 2
}

case "${1:-}" in
    setup)
        [ $# = 2 ] || usage
        setup "$2"
        ;;
    track)
        [ $# = 2 ] || usage
        track "$2"
        ;;
    kit) kit ;;
    in-repo) in_repo ;;
    setup-bench)
        [ $# = 2 ] || usage
        setup_bench "$2"
        ;;
    bench-smoke) bench_smoke ;;
    bench)
        [ $# = 5 ] || usage
        bench "$2" "$3" "$4" "$5"
        ;;
    *) usage ;;
esac
