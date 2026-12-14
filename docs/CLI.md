# System Solver CLI Reference

`system_solver` is a command-line solver and ranker for Starsector colony
planning. It reads your local Starsector install and save files, writes an
extraction database, and then uses that database for ranking and solving.

All solver modes read from the extraction DB built by `system_solver init` or
`system_solver extract run`. By default the DB and TUI config live in per-user
locations resolved by `src/paths.rs`, with development fallbacks to local files.
Use `--db <path>` for one command, or `SYSTEM_SOLVER_DB`, to override the DB.

## Typical workflow

```bash
# One-command setup: locate Starsector, save settings, and extract the newest save.
system_solver init

# Equivalent manual extraction path.
system_solver extract run --latest

# Shortlist promising surveyed systems.
system_solver --rank --rank-scope discovered

# Solve one system and print Pareto frontiers plus a recommended tradeoff.
system_solver --solve --system "Mia's Star"

# Open the interactive UI.
system_solver tui
```

Use `system_solver extract search <query>` to find the exact saved system name
before solving. Use `--save <substring>` when the DB contains multiple extracted
saves and you want a specific one.

## Top-level command

```text
system_solver [OPTIONS] [COMMAND]
```

Commands:

- `extract` - save-game extraction tools.
- `locate` - print the Starsector install and saves directories.
- `init` - save the Starsector install path and build the first DB.
- `inspect` - inspect extracted system data.
- `tui` - open the terminal UI.
- `install` - install this binary for the current user from a release archive.
- `uninstall` - remove the installed binary, launcher, and PATH entry.

### Data selection

- `--system <SYSTEM>`: star system to solve. Default: `"Mia's Star"`.
- `--db <DB>`: extraction DB to load. Default: per-user DB, falling back to
  `save_data.db`.
- `--save <SAVE>`: extracted save substring or character name. Defaults to the
  most recently extracted save.

### Reach-goal, solve, and maximize modes

Without `--rank`, `--solve`, or `--maximize`, the CLI looks for the earliest
month when all requested goals can be met together.

- `--income <INCOME>`: minimum net income. Default: `200000` in reach mode and
  `0` as a `--maximize` floor.
- `--stability <STABILITY>`: minimum average stability.
- `--defense <DEFENSE>`: minimum average ground defense.
- `--solve`: score the selected system with Pareto frontiers and recommend a
  balanced plan.
- `--maximize <income|defense|stability>`: maximize one metric within the
  horizon while holding the other requested metrics as floors.
- `--horizon <HORIZON>`: game-month horizon for `--solve` and `--maximize`. Default: `120`.

`--solve` output includes stability and defense frontier points, then a
recommended balanced tradeoff. Treat the frontiers as a map of possible
income-vs-safety choices; the recommendation is a convenience pick, not the only
valid colony plan.

### Starting resources and solver behavior

- `--credits <CREDITS>`: starting credits. Default: `5000000`.
- `--story-points <STORY_POINTS>`: starting story points. Default: `5`.
- `--alpha-cores <ALPHA_CORES>`: starting alpha cores. Default: `1`.
- `--item <ITEMS>`: starting colony item. Repeat for multiple items.
- `--no-industry-upgrades`: disable story-point improvements and industry or
  structure alpha-core installs. They are included by default.
- `--parallel-builds`: allow multiple industries or structures to build at once
  on the same colony. By default, vanilla one-at-a-time colony queueing is
  enforced.
- `--time-limit <TIME_LIMIT>`: wall-clock search budget in milliseconds.
  Default: `25000`.

The default `--solve` search shares one budget across the whole system. It
screens colony layouts using pooled commodity markets and tests promising
plans against the build queues, cash flow and available upgrades. Each
schedule competes for every target it meets. The solver replays the winning
action sequences after the search finishes. This verification takes a little
extra time. A cutoff can leave some targets unreached. The solver reports
the best plans it finds, with no guarantee of a global optimum.

Reach Goal and `--maximize` use the same construction and cash-flow rules
as `--solve`. Once Reach Goal finds a plan, it tries to meet all the goals
one month sooner. Maximize keeps the highest value that meets the other
floors at the same time. For equal values, it prefers an earlier month and
then fewer actions. Both modes check whether purchases can be removed
without losing the result.

The time limit controls search time on your computer. The horizon controls
how many months can pass in the game. Reach Goal searches up to 1,200
game months. A result with `cutoff_occurred: true` hit a search budget.
Even a completed search can miss a better plan or a feasible goal.

Set `SYSTEM_SOLVER_PLAN=climb` for a hill-climb comparison in the CLI.
In that mode `--solve` runs separate warm-started searches and the time
limit applies to each target.

### Ranking

Use `--rank` to shortlist systems. It ignores `--system`. The CLI and TUI
both estimate the same Pareto score as `--solve`. Ranking tries a smaller
sample of build orders, with a fixed amount of work for each input.
`--time-limit` has no effect on the ranking.

| Option | Effect |
| --- | --- |
| `--rank-system <TEXT>` | Match any supplied substring, ignoring case. Repeat to include more systems. |
| `--rank-scope <all\|discovered>` | Select systems before applying name filters. Defaults to `all`. |
| `--discovery-definition <at-least-one-surveyed\|fully-surveyed>` | Choose the discovery rule. Defaults to `at-least-one-surveyed`. |
| `--include-core-worlds` | Include core-world systems in the discovered scope. |
| `--rank-sort <score-per-planet\|score-per-year\|total-score>` | Defaults to `score-per-planet`, which divides the total by all planets in the system and gives empty systems zero. |
| `--rank-csv` | Write `system,score,peak_income,seconds,score_per_year` to stdout. The `score` field always holds the total. |

Each system gets its own copy of the starting balance. Its colonies share
credits, upgrades, colony items and export markets. The ranker samples all
11 stability and defense targets. Only income reached within the horizon
counts. If a system has no existing colony and you have fewer than 125,000
credits to settle one, its score is zero.

`score_per_year` uses the same winning plans and weights as the total score.
Each plan's contribution is multiplied by `12 / max(1, elapsed months)`.
Elapsed time includes construction, growth and waiting for funds in the
simulation. The ranker still selects plans for income at each target.
The score includes income from existing colonies, so a developed system
can rank highly with little new investment. The rate measures points per
year of development, regardless of the credits spent.

Use `--solve --system <NAME>` with matching resources, horizon and construction
settings for the finalists. The default solver tries the ranker's schedules
within its time budget and keeps the best income found for each target.
Short horizons and tight budgets make the order of purchases especially
important. The TUI seeds resources from the save,
while the CLI uses its flag defaults. CSV times are per system and overlap
because systems run in parallel.

## `extract`

```text
system_solver extract <COMMAND>
```

Subcommands:

- `list-saves`
- `run`
- `search`
- `export`

### `extract list-saves`

```text
system_solver extract list-saves [OPTIONS]
```

- `--saves-dir <SAVES_DIR>`: saves directory. Defaults to
  `<starsector-dir>/saves` from auto-detection.

### `extract run`

```text
system_solver extract run [OPTIONS]
```

Parses a save's `campaign.xml` and writes systems, planets, infrastructure, and
player balance data to the DB.

- `--saves-dir <SAVES_DIR>`: saves directory. Defaults to
  `<starsector-dir>/saves`.
- `--save <SAVE>`: save substring or character name to extract.
- `--latest`: extract the newest save.
- `--starsector-dir <STARSECTOR_DIR>`: Starsector install directory. When
  omitted, auto-detected from `STARSECTOR_DIR` or common install locations.
- `--db <DB>`: output DB. Default: per-user DB, falling back to `save_data.db`.
- `--system <SYSTEM>`: repeatable system filter.

### `extract search`

```text
system_solver extract search [OPTIONS] <QUERY>
```

- `<QUERY>`: system search text.
- `--db <DB>`: DB to search. Default: per-user DB, falling back to
  `save_data.db`.
- `--save <SAVE>`: save substring or character name.
- `--limit <LIMIT>`: maximum results. Default: `20`.

### `extract export`

```text
system_solver extract export [OPTIONS]
```

- `--db <DB>`: DB to export. Default: per-user DB, falling back to
  `save_data.db`.
- `--save <SAVE>`: save substring or character name.
- `--out-dir <OUT_DIR>`: output directory. Default: `out`.
- `--system <SYSTEM>`: repeatable system filter.

## `locate`

```text
system_solver locate [OPTIONS]
```

- `--starsector-dir <STARSECTOR_DIR>`: explicit install directory. When omitted,
  auto-detected from `STARSECTOR_DIR` or common install locations.

On success, prints the resolved Starsector directory and the saves directory.

## `init`

```text
system_solver init [OPTIONS]
```

Saves the Starsector install path to the TUI config and builds the first
extraction DB. When both `--save` and `--latest` are omitted, `init` uses
`--latest` by default so installer setup works without extra flags.

- `--starsector-dir <STARSECTOR_DIR>`: explicit install directory. When omitted,
  auto-detected from `STARSECTOR_DIR` or common install locations.
- `--save <SAVE>`: save substring to extract.
- `--latest`: extract the newest save.
- `--db <DB>`: output DB. Default: per-user DB.

## `inspect`

```text
system_solver inspect [OPTIONS] [SYSTEM]...
```

- `[SYSTEM]...`: system name substring filters.
- `--db <DB>`: extraction DB to inspect. Default: per-user DB, falling back to
  `save_data.db`.
- `--save <SAVE>`: extracted save to inspect. Defaults to the most recently
  extracted save.
- `--all`: show every system in the save.

## `tui`

```text
system_solver tui [OPTIONS]
```

- `--starsector-dir <STARSECTOR_DIR>`: Starsector install directory for this
  run, overriding the saved TUI config.

## `install`

```text
system_solver install [OPTIONS]
```

Installs the binary for the current user from an unpacked release archive: copies
it to a per-user location (`%LOCALAPPDATA%\Programs\StarsectorSystemRanker` on
Windows, `~/.local/bin` on Linux), adds that to the user `PATH`, runs the first
save extraction, and creates a launcher (Start Menu shortcut / `.desktop` entry).
The archive's `install.ps1` / `install.sh` are thin wrappers around this command.

- `--starsector-dir <STARSECTOR_DIR>`: install directory to extract from. When
  omitted, auto-detected or prompted for.
- `--no-shortcut`: skip launcher creation.
- `--skip-extract`: skip the initial save extraction.
- `--with-skills` / `--no-skills`: install / skip the bundled Claude Code & Codex
  agent skill (interactive prompt otherwise).
- `--yes`: non-interactive install (auto-detect everything, no prompts).

## `uninstall`

```text
system_solver uninstall
```

Removes the installed binary, launcher, `PATH` entry, and bundled agent skills.
Extracted data and settings in the per-user data/config directories are left
untouched (their paths are printed on completion).
