# Recipes a benchmark runner calls (crates/bench/suites.toml). They wrap the
# golem-db kit: golem-db's load generator on the arkiv engine.

# The kit's checkouts and build output go under target/, which the runner
# keeps between jobs (it cleans everything else in its checkout).
export CONFORMANCE_WORK := justfile_directory() / "target" / "golem-bench"

# Checks out golem-db's benchmark at the kit's pinned commit and builds it. Needs the network.
[group('bench')]
load_bench_build:
  CARGO_NET_OFFLINE=false conformance/golem-db/ci.sh setup-bench
  CARGO_NET_OFFLINE=false conformance/golem-db/ci.sh bench-build

# Runs one load benchmark scenario on the arkiv engine: a name among golem-db's or the kit's scenarios, or a path
[group('bench')]
load_bench scenario out db_dir:
  conformance/golem-db/ci.sh bench {{quote(scenario)}} arkiv {{quote(absolute_path(out))}} {{quote(absolute_path(db_dir))}}
