# AGENTS.md

This file provides guidance to Codex (and other coding agents) when working with code in this repository.

> **Keep in sync with `CLAUDE.md`.** `AGENTS.md` (Codex) and `CLAUDE.md`
> (Claude Code) must carry the same project guidance. Any change to one MUST be
> mirrored in the other in the same commit; they are intended to be identical
> except for this banner and the heading.

> **`workspace/` is a local-only scratch directory** (gitignored, not part of
> the repo): design notes, benchmark databases/CSVs, and helper Python scripts
> live there on the maintainer's machine. Commands below that read or write
> `workspace/...` paths assume such a local setup; they are not needed to build
> or use the tool.

## Commands

```bash
cargo build
cargo test
cargo clippy
cargo run -- --system "Mia's Star" --income 200000 --stability 8 --time-limit 25000

# Interactive TUI: Saves -> Rank -> System -> Solve -> Plan,
# with a discovered-only scope filter (>=1 surveyed planet, core worlds excluded
# by default) and settings persisted to a per-user config dir (src/paths.rs). Rank/extract/solve run
# as background jobs; x cooperatively cancels rank/solve (solver::cancel flag),
# extract/load only detach. Loading a save's systems seeds the Setup balance
# from the save (credits/SP/alpha cores/colony items; player_balance table).
cargo run --release -- tui

# Replay solutions on fresh state to verify correctness
SYSTEM_SOLVER_VERIFY=1 cargo run

# Sample Pareto-frontier data (income vs stability/defense) as CSV, then plot it
SYSTEM_SOLVER_PARETO=1 cargo run > workspace/pareto.csv
python plot_pareto_frontiers.py workspace/pareto.csv --output workspace/pareto_frontiers.png
# Pareto sweep extras:
#   SYSTEM_SOLVER_PARETO_SYSTEM=<substring>  limit the sweep to one system
#   SYSTEM_SOLVER_STATS=1                    per-system timing and search counts (stderr)
#   SYSTEM_SOLVER_PARETO_MS=<ms>             system search budget (default 5000)
#   SYSTEM_SOLVER_PLAN=climb                 individual warm-started searches (per-target budget)
#   SYSTEM_SOLVER_QUALITY=1                  full refresh for the climb comparison
#   SYSTEM_SOLVER_NO_UPGRADES=1              disable SP improvements / alpha-core installs
#                                            (matches --no-industry-upgrades; also honored
#                                            by the bound sweep)
# Benchmark workflow: run a sweep against
# workspace/system_benchmark.db, then `python workspace/compare_pareto.py <ref.csv> <cand.csv> [tol_pct]`
# (exit 1 on income regression).

# Measure greedy income vs a credit-relaxed upper bound (how much headroom the
# greedy leaves on the credit-timing axis). CSV to stdout, summary to stderr.
SYSTEM_SOLVER_BOUND=1 cargo run
SYSTEM_SOLVER_BOUND_MS=5000 cargo run   # budget per point
#   SYSTEM_SOLVER_BOUND_SYSTEM=<substring>  limit the bound sweep to one system
# The bound sweep warm-chains floors and cross-seeds each relaxed solve with the
# greedy plan, so bound >= greedy by construction (negative gaps = solver bug).
```

Key CLI flags: `--income`, `--stability`, `--defense`, `--credits`, `--story-points`, `--alpha-cores`, `--item <NAME>` (repeatable), `--time-limit <MS>`, `--no-industry-upgrades`
(SP improvements and industry/structure alpha cores are searched by default).

`--time-limit` bounds solve time. The default Pareto solve shares one deadline
across all targets. All search drivers poll `solver::cancel` and replay winners
after search. Single-objective results report `cutoff_occurred` if a time
budget, including one for an earlier phase, limits the search. A cutoff can
make results depend on machine speed and load.

```bash
# Ranking samples funded schedules for all 11 floors with fixed work.
# Match the balance, horizon and construction rules when comparing to --solve.
# SYSTEM_SOLVER_RANK_POINTS=1 replays and traces the winning schedules to stderr.
cargo run --release -- --db workspace/system_benchmark.db --rank
cargo run --release -- --rank --rank-system askonia --rank-system corvus  # filter
cargo run --release -- --rank --rank-csv > workspace/rank.csv  # machine-readable
python workspace/rank_validation.py workspace/final_sweep.csv workspace/rank.csv   # rank-agreement gate vs full sweep
cargo run --release -- --rank --rank-scope discovered --rank-sort total-score
```

### Game data source

All solver modes (CLI and env-var modes) load game data from the save-extraction
SQLite DB (`save_data.db` by default, built by `extract run`), via
`parser::load_game_data_from_db`. Select the DB/save with `--db <path>` /
`--save <substring>` on the CLI, or `SYSTEM_SOLVER_DB` / `SYSTEM_SOLVER_SAVE`
for the env-var modes (default: most recently extracted save). The CSV parser
(`parser::load_game_data`) is kept for tests and for consuming `extract export`
output; the DB loader is verified to match its semantics exactly
(`db_loader_matches_csv_semantics` in `src/tests/parser.rs`).

```bash
# Save-game extraction: parses a Starsector save
# into save_data.db with tables mirroring the three CSVs. Available as a
# subcommand of the main CLI:
cargo run --release -- extract list-saves
cargo run --release -- extract run --save DEMIURGE --latest
cargo run --release -- extract search "askonia"
cargo run --release -- extract export --system Corvus --out-dir workspace/out/extract_test
```

## Architecture

The full Pareto search (`solver/decomp/frontier.rs`) keeps a population
for each sampled stability and defense target. The projection stage
(`frontier/projection.rs`) screens settled layouts using pooled supply,
refines pairs of colonies and uses a multiple-choice knapsack to reallocate
cores and story points. Marginal income and rounded defense guide that step.
The scheduler (`frontier/schedule.rs`) tests build orders against one shared
balance. Each observed prefix competes for every target it meets. When
credits or time constrain the layout, it also exchanges queues between
colonies and refines spending on active sites. Only actual schedules can
win. Replaying a winner must reproduce the reported income, safety metrics
and elapsed months.

Reach Goal and Maximize (`solver/decomp/frontier/single.rs`) use the same
scheduler. They keep feasible leaders, near misses and promising economic
layouts. Reach Goal searches for a solution one month earlier each time
it finds a feasible schedule. Maximize compares the requested metric at
every feasible checkpoint and breaks ties by completion month, then action
count. Once stability reaches its cap of 10, only timing and action count
can improve. A final pass removes purchases only if replay confirms a
better result under this ordering.

Ranking (`solver/decomp/frontier/ranking.rs`) prices colonies against
other exporters in the system. A dynamic program combines layouts at each
safety floor, counting only settled colonies in averages. The scheduler
tests the most promising combinations on the actual balance and horizon.
If funding or build time falls short it tries cheaper layouts and revised
queues. Only simulated outcomes enter `assemble_solve`. The full Pareto
solver also runs this sample within its deadline and merges the winners
by target before replay. Ranking runs systems in parallel with deterministic
work per system, independent of `--time-limit`.
Keep CSV and callback ordering reproducible across worker counts.

Explicit `SYSTEM_SOLVER_PLAN=climb` comparisons and the greedy and late
upgrade-placement experiments use the `SystemPlan` simulator and hill climb
in `solver/decomp.rs`.

### Key types

| File | Type | Role |
|------|------|------|
| `solver/state.rs` | `State`, `Balance`, `Action` | Full mutable search state + reversible actions |
| `planet/mod.rs` | `Planet` | Per-colony mechanics (size, growth, stability, income) |
| `planet/facility.rs` | `Facility` | Build progress, improvements, alpha cores, installed items |
| `system/mod.rs` | `System` | Multi-planet aggregate (avg stability, defense, net income) |
| `solver/goal.rs` | `Goal` | Threshold triple; `goal.is_satisfied(&state)` |
| `constants.rs` | `FACILITY_DATA`, etc. | `lazy_static!` game data maps |
| `parser/mod.rs` | — | `load_game_data_from_db()` (primary) + `load_game_data()` CSV fallback |

### Growth and hazard pay

Colony rules follow the 0.98.5a Java API (`CoreImmigrationPluginImpl` for
growth). Sizes 3, 4 and 5 need 300, 600 and 1,200 points, with one point
per 10% accessibility and a hazard penalty that rises with size. A colony
also gains 2 points per size that the system's largest player colony has
over it, so `advance_month` takes that size from the system. Growth never
shrinks a colony. Many never reach size 6 (the cap) within a 120-month
horizon, so `Planet::project_growth` estimates how far a settled layout gets.
Counting the whole horizon keeps that estimate from running low, which matters
because the search stops once a schedule matches it.

Hazard pay costs 1,000 credits per growth point it provides, included in
`PlanetEconomy::upkeep`. Whether to pay is a choice per colony in every plan.

### Upgrades

An upgrade leaves the old tier working, with its upkeep, core, improvement
and item effects, until construction ends. `Facility::working` picks the tier
whose data applies. Undoing an upgrade restores the stored old tier.

### Market-share economy invariant

Commodity export income is computed at **system scope**: all player producers
of a commodity share one `market_value * player / (sector_supply + player)`
pool (diminishing returns for duplicate industries). Income is therefore not
additive across planets — but weighted supply is. Each planet caches a
`PlanetEconomy` (modded direct income, upkeep, per-commodity raw/modded
weighted supply); `System::gross_income_and_upkeep()` sums the vectors and
divides once. Anything recombining per-planet economy data (e.g.
`SystemScoreInputs` in `solver/decomp.rs`) must combine in supply space and
divide at system scope. `Planet::get_gross_income()` is the standalone
single-colony view (denominator `sector + own supply`). Exported units per
resource are capped at
`floor(accessibility/10)` at colony scope (cross-faction export capacity)
before accessibility weighting. Tests: `src/tests/economy.rs`.

### Reversible-action invariant

Every `Action` variant is undoable: `state.apply_action_raw(&action, verbose)` / `state.undo_last_action(verbose)`. This lets tree search avoid full state cloning. The round-trip must leave state byte-for-byte identical — `_test_path_undo_consistency()` in `solver.rs` tests enforces this. If you add a new action variant, maintain this symmetry exactly.

### Test suite

Tests live in `src/tests/` (not `tests/`) because they exercise `pub(crate)` internals.

- `support.rs` — `PlanetBuilder`, `colonized_state()`, `apply_all()` fixtures
- `planet.rs`, `facility.rs` — game mechanics
- `solver.rs` — action hashing and apply/undo invariants
- `system.rs` — system-wide aggregates

### Planet keying

Planets are stored in `HashMap<u64, Planet>` keyed by name hash (`Planet::_get_planet_name_hash`), using `nohash-hasher` (identity hash for pre-hashed u64 keys). `rustc-hash` (FxHasher) is used for facility lookups and action sequence hashing.

### Adding a new facility type

1. Add variant to `FacilityType` in `constants.rs` and update `as_str()`/`from_str()`.
2. Add entry to `FACILITY_DATA` with cost, build time, and production/demand functions.
3. Update `src/tests/fixtures/Planets.csv` if any planet should start with it.
