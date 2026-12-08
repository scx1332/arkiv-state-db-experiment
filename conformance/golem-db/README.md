# golem-db conformance kit

Runs the test suites written against golem-db's public API on our engine,
through [`golem-api`](../../golem-api/README.md): golem-db's API served by
the arkiv engine, a crate of this repository with the library name
`golemdb_api`. A suite switches engines by renaming its `golemdb-api`
dependency; no test is changed.

What the crate serves exactly, with a stand-in or not at all is in its
README. The comparison with golem-db `main` and the results are in
[golem-db API comparison](../../docs/golem-db-api-comparison.md).

## The suites

| Suite | Where it comes from | Tests |
| --- | --- | --- |
| golem-db `crates/conformance` | golem-db's own conformance crate, still a stack of draft pull requests (issue #140, tip `ev/conformance-errors`) | 108: 100 run, 8 ignored as spec gaps |
| `golem-api`'s own tests | this repository | 25 |

The conformance suite runs twice: on golem-db's own engine through
`golem-api` (`GOLEMDB_BACKEND=golemdb`), as a control, and on the arkiv
engine (`GOLEMDB_BACKEND=arkiv`).

Until 2026-11-30 the kit also ran the external harness,
`golemfactory/golem-db-conformance-testing`: the suite golem-db's
conformance crate is being ported from (a spec suite and an SQLite oracle,
201 tests) and a load tool (`cargo load`). Upstream moved its conformance
tests into golem-db, and that repository is no longer reachable, so the kit
runs golem-db's crate only. [The last results](#the-external-harness-retired)
are kept below.

## Pinned revisions

| What | Revision | Where it is pinned |
| --- | --- | --- |
| golem-db that `golem-api` builds against | `main`, `f6dae1dd9a321ccd2fc7bc3540e9818649193f44` | `golem-api/Cargo.toml` and `Cargo.lock` |
| golem-db `crates/conformance` | `ef6269afc03acd1b6eec5e53506216446663eca0` (`f6dae1d` plus the conformance stack) | `GOLEM_DB_REV` in `.github/workflows/golem-conformance.yml` |

The stack tip is a commit of a pull-request branch. If upstream rewrites the
branch, GitHub may stop serving that commit; the weekly run of the pinned
workflow notices, and the pins must then move.

## Results at the pinned revisions

| Suite | On golem-db (control) | On the arkiv engine |
| --- | --- | --- |
| golem-db `crates/conformance` | 100 pass | 94 pass, 6 expected failures |

The expected failures, by reason:

| Reason | Tests | Meaning |
| --- | --- | --- |
| `metering` | 4 in-repo | cost is 0, the ledger is empty, budgets are not enforced |
| `blake3` | 1 in-repo | the engine hashes with keccak-256 only |
| `size-cap` | 1 in-repo | `MdbxOptions::max_map_size` has no counterpart on `RedbStore` |

They are listed test by test, each with its reason, in
[`expected-failures/`](expected-failures). `check-tests.py` fails a run when
a test outside the list fails, when a listed test passes or is not run, and
when the number of tests run or ignored changes.

## Running it

You need Rust (rustup installs golem-db's toolchain from
`golem-api/rust-toolchain.toml`), clang for MDBX's bindings, and Python 3.

```sh
conformance/golem-db/ci.sh setup ef6269afc03acd1b6eec5e53506216446663eca0
conformance/golem-db/ci.sh kit        # golem-api: rustfmt, clippy, its tests
conformance/golem-db/ci.sh in-repo    # golem-db crates/conformance
```

`setup` checks golem-db out into `conformance/golem-db/work/` (ignored by
git), where everything is also built. It changes one thing in it, and fails
clearly when that no longer applies: the `golemdb-api` dependency line of
the conformance crate, to point at `golem-api`.

On a machine whose `/tmp` is a small tmpfs, set `TMPDIR` to a directory on
disk: the suites create a database per test.

To run the suite by hand, in `work/golemdb`:

```sh
GOLEMDB_BACKEND=arkiv cargo test -p golemdb-conformance
```

`ARKIV_STATE_RETENTION` and `ARKIV_SERVE_HISTORY` are described in the
crate's README.

### golem-db's load benchmark

golem-db has a load benchmark on the public `Api` (`crates/bench/load`,
merged from its pull request 182). It opens MDBX itself and reads MDBX's
counters and table sizes, so it needs [`load-bench.patch`](load-bench.patch)
to run on another engine; no scenario or query is changed. `ci.sh` pins the
golem-db commit the benchmark is taken from (`BENCH_REV`); `setup-bench`
takes another one as its argument.

```sh
conformance/golem-db/ci.sh setup-bench
conformance/golem-db/ci.sh bench-smoke
BENCH_MEMORY_MAX=8G conformance/golem-db/ci.sh bench arkiv arkiv /data/out /data/db
```

`bench-smoke` runs the smoke scenario on golem-db and on the arkiv engine
and fails if a query matched or returned a different number of records. It
is not in CI. The repository's `crates/bench/suites.toml` and `Justfile`
give the same benchmark to golem-db's benchmark runner
([under the benchmark runner](../../docs/golem-db-load-benchmark.md#under-the-benchmark-runner)).
Results and what was decided
from them: [golem-db load benchmark](../../docs/golem-db-load-benchmark.md).

### The object cache under a memory cap

The engine's object cache of decoded nodes (`ARKIV_OBJECT_CACHE_MIB`, in
the crate's README) is 2 GiB by default, and a full one takes two to three
times that in resident memory. Unless the caller sets
`ARKIV_OBJECT_CACHE_MIB`, `ci.sh` follows the rule for [memory-restricted
setups](../../docs/signed-proposer-v1.md#nonces-bounds-and-persistence)
and prints the size it chose:

| Command | `ARKIV_OBJECT_CACHE_MIB` |
| --- | --- |
| `kit`, `in-repo`, `bench-smoke` | 64: small states |
| `bench` with `BENCH_MEMORY_MAX`, or started inside a cgroup with a memory limit | 1/32 of the limit, at least 8 and at most 2048 (`8G`: 256) |
| `bench` without either | not set: the default, 2048 |

`BENCH_MEMORY_MAX` is read as systemd takes it, in bytes or with `K`, `M`,
`G` or `T`; another form (a percentage, `infinity`) stops `bench` with a
request to set `ARKIV_OBJECT_CACHE_MIB`. The CI workflows set it to 64.

## CI

Two workflows.

**`.github/workflows/golem-conformance.yml`, gating.** On every push to
`main`, on pull requests, weekly and on demand: `setup` at the pinned
revisions, then `kit` and `in-repo`. Any unexpected failure, unexpected pass
or changed test count fails it.

**`.github/workflows/golem-conformance-latest.yml`, weekly and on demand.**
The same steps against what upstream has now. It is a separate workflow so
that its result is visible: it is not a gate for this repository's commits,
and nothing in it is allowed to fail quietly. Two jobs:

- *golem-db main*: `ci.sh track main` rewrites `golem-api/Cargo.toml` to
  golem-db's current `main`; then `kit`. It also runs `in-repo` once `main`
  has `crates/conformance`.
- *golem-db conformance stack*: the same with golem-db at
  `ev/conformance-errors`, for the conformance crate while it is a
  pull-request stack.

The test counts are not compared there (`CONFORMANCE_COUNTS=any`), because
upstream adds tests; a new test that fails on the arkiv engine still fails
the run.

When that workflow is red:

| Step that failed | What it means | What to do |
| --- | --- | --- |
| "Fetch the suites", cannot fetch `ev/conformance-errors` | the stack was merged or renamed | point the in-repo suite at `main` (the matrix in the workflow), re-pin |
| "Fetch the suites", the dependency line no longer applies | the conformance crate's manifest changed | adjust `ci.sh` |
| "golem-api", a compile error | golem-db's `Api` or its types changed | port `golem-api`, then move the pins |
| A suite, an unexpected failure | a new or changed test fails on our engine | fix `golem-api`, or list the test with its reason |
| A suite, a listed test passed | upstream changed the test, or we gained the feature | remove it from the list |

To move the pins: change the revision in `golem-api/Cargo.toml` (every
golem-db dependency, or `ci.sh track <ref>`), build once so `Cargo.lock`
follows, change `GOLEM_DB_REV` in the gating workflow and the table above,
and update the counts in `ci.sh` if they changed.

## The external harness (retired)

`golemfactory/golem-db-conformance-testing` held the suite golem-db's
conformance crate is being ported from, and a load tool. On 2026-11-30 the
repository stopped being reachable (the gating workflow failed at "Fetch the
suites"); upstream's conformance tests now live in golem-db. The kit's
`external` and `smoke` commands, `external-harness.patch` and the two
expected-failure lists for it were removed then.

Its last results, at `develop` `a1b6b6b` against golem-db `f6dae1d`, as CI
ran them on every push to `main` until that day:

| Suite | On golem-db (control) | On the arkiv engine |
| --- | --- | --- |
| Spec suite and SQLite oracle, 186 run, 15 ignored | 181 pass, 5 expected failures | 178 pass, 8 expected failures |
| Load tool, three scenarios on `golemdb`, `arkiv`, `arkiv-memory` | completes | completes |

The eight expected failures on the arkiv engine were five tests that had not
caught up with golem-db `main` (they failed on golem-db too), two that open
a Blake3 database and one that checks `index_root`. Of the 201 tests,
golem-db's crate has 108 so far; the weekly run against upstream picks up
the rest as they are ported.

[`scenarios-scaled/`](scenarios-scaled) holds scenario files of that load
tool, scaled down; `scripts/bench-compare.sh` still uses two of them with a
local clone of the harness.
