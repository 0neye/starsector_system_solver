# Starsector System Solver

<img width="1477" height="701" alt="image" src="https://github.com/user-attachments/assets/4121f456-5918-4235-9779-853fa8bfcae1" />

---

A colony-planning solver and ranker for [Starsector](https://fractalsoftworks.com/).
Point it at your save and it will:

- **Rank** every star system you've discovered by how much economic potential it
  has for a player colony.
- **Solve** a chosen system for a near time-optimal sequence of colony actions
  (colonize, build facilities, install items/cores, set free port / hazard pay)
  to reach an income / stability / defense goal in the fewest game months.
- Do it all from a terminal **TUI** or a scriptable **CLI**.

It reads your local game files and save data only; it never modifies your game.

---

## Requirements

- A Starsector installation (the tool auto-detects common install locations, or
  you can point it with `--starsector-dir` / the `STARSECTOR_DIR` env var).
- Nothing else - the tool is a self-contained native binary and the installer is
  built in (no Python or other runtime required).
- For building from source: a [Rust toolchain](https://rustup.rs/) (1.74+).

## Install (recommended)

Grab the archive for your OS from the
[latest release](https://github.com/0neye/starsector_system_solver/releases),
unpack it, and run the bundled installer from inside the unpacked folder. The
installer is built into the binary; `install.ps1` / `install.sh` are thin
wrappers around `system_solver install` (equivalently, run that directly).

**Windows**: in the unpacked `starsector-system-ranker-*-windows` folder,
right-click `install.ps1` and choose **Run with PowerShell** (or run it from a
PowerShell prompt). It walks you through the rest and keeps the window open when
it finishes.

```powershell
.\install.ps1
```

**Linux** (in the unpacked `starsector-system-ranker-*-linux` folder):

```bash
./install.sh
```

The installer copies `system_solver` to a per-user location (no admin rights
needed), adds it to your `PATH`, runs an initial save extraction, and creates a
launcher (Start Menu shortcut on Windows, `.desktop` entry on Linux). Open a new
terminal afterwards, then run `system_solver tui`.

Useful installer flags (pass them to `install.ps1` / `install.sh`):

| Flag | Effect |
|------|--------|
| `--starsector-dir <PATH>` | Point at your Starsector install instead of auto-detecting |
| `--yes` | Non-interactive install (auto-detect everything) |
| `--skip-extract` | Don't run the initial save extraction |
| `--no-shortcut` | Don't create a launcher |
| `--with-skills` / `--no-skills` | Install / skip the bundled Claude Code & Codex agent skill |

To upgrade, unpack a newer release and run the installer again. To remove
everything, run `system_solver uninstall` (your extracted data and settings are
left untouched).

## Build from source

If you'd rather not use the release archive:

```bash
git clone https://github.com/0neye/starsector_system_solver
cd system_solver
cargo build --release
# binary at target/release/system_solver(.exe)
```

SQLite is statically bundled (via `rusqlite`), so there is no system database
dependency.

## Quickstart

```bash
# 1. Extract a save into the local database (auto-detects your install).
#    Use --latest for the most recent save, or --save <substring> to pick one.
system_solver extract run --latest

# 2. Rank your discovered systems by colony potential.
system_solver --rank --rank-scope discovered

# 3. Solve a specific system for a balanced plan.
system_solver --solve --system "Mia's Star"

# 4. Or drive everything from the interactive terminal UI.
system_solver tui
```

The extraction database and your settings are stored in a per-user location
(e.g. `%APPDATA%\StarsectorSystemRanker` on Windows,
`~/.local/share/StarsectorSystemRanker` and `~/.config/StarsectorSystemRanker`
on Linux), so the commands above work from any directory once you've extracted a
save. Pass `--db <path>` to override the database location.

## Common CLI options

| Flag | Meaning |
|------|---------|
| `--system <NAME>` | System to solve (as named in your save) |
| `--income <N>` / `--stability <N>` / `--defense <N>` | Goal thresholds |
| `--solve` | Pareto solve + recommended balanced plan |
| `--maximize <income\|stability\|defense>` | Maximize one metric within a horizon, holding the others as floors |
| `--rank` | Estimate Pareto scores using the starting resources and horizon |
| `--rank-sort` | Choose `score-per-planet` (default), `score-per-year` or `total-score` |
| `--rank-scope discovered` | Limit ranking to systems you've surveyed |
| `--credits` / `--story-points` / `--alpha-cores` / `--item <NAME>` | Starting resources |
| `--time-limit <MS>` | Wall-clock budget shared by all targets in the default Pareto solve |
| `--no-industry-upgrades` | Disable story-point improvements and alpha-core installs |

Subcommands: `extract` (parse/search/export saves), `locate` (find the game
install), `init` (save settings and build the first DB), `inspect` (dump
extracted system data), `tui` (interactive UI). Run `system_solver --help` or
`system_solver <subcommand> --help`; see [`docs/CLI.md`](docs/CLI.md) for the
full CLI reference and workflow examples.

## How it works

The Pareto solver searches all stability and defense targets together. It
estimates which colony layouts work well together, then simulates construction
orders with shared credits, upgrades and colony items. A schedule can win
several targets at different months. The solver replays the winning sequences
before reporting them. Colony exports share a system-wide market, so duplicate
industries see diminishing returns. See [`CLAUDE.md`](CLAUDE.md) for details.

Ranking uses the same market, construction rules and score as a full solve.
It tries a smaller, repeatable sample of build orders and runs systems in
parallel. The full solver also tries these schedules, so use the same starting
balance and horizon in both commands.

### Comparing systems in the terminal

Press `r` to rank. Press `o` to cycle through total score, score per planet
and score per year. The arrow marks the sorted column. The cursor stays on
the same rank, and the app remembers the sort order. Press Enter to inspect
the system now on that row.

**Score/year** favors systems that reach a high score quickly. The ranker
divides each winning plan's contribution by its own in-game years, including
time spent waiting for funds. A plan that contributes 300 points after two
years adds 150 points per year. Existing colony income counts, and plans
that finish immediately count as one month. Cycling the sort reuses the
plans already found.

Each score and peak income run from coral (low) through gold to
mint (high) across the filtered list. Solve uses the same scale
separately for income, stability and defense across all frontier points.
A column with no variation stays neutral.

On the System screen, hazard uses the same colors in every system. It runs
from mint at 100% or below through gold at 200% to coral at 300% or above.
A `?` marks an incomplete estimate. Base accessibility runs from
coral at -50% or below to mint at 50%, the most a planet can have. Survey labels progress from gray to
blue (seen), gold (preliminary) and mint (full). Planet types and owners
have consistent colors so you can spot them across systems.

From a system, press `s` then Enter to run the solver. Press Tab to select
a result and Enter to open its plan. Actions are colored by type. Space
checks off a step, and `n` jumps to the next unchecked step.

## Development

```bash
cargo build
cargo test
cargo clippy
```

Tests live in `src/tests/` (in-crate, so they can exercise `pub(crate)`
internals). Contributor/agent guidance lives in [`CLAUDE.md`](CLAUDE.md) and
[`AGENTS.md`](AGENTS.md) - these two files are kept in sync.

## License

MIT - see [`LICENSE`](LICENSE).
