# bench/ — reproducing the README "Accuracy" table

Measures how often `contextsmith query` puts the files a real fix touched into the bundle, against a naive keyword baseline. Manual, not part of CI (needs three external clones and takes a while). Background and open questions: [#135](https://github.com/flipslidersand-labs/context-smith/issues/135).

## What is measured

- **Task**: the title of the Issue that a merged PR closed (`TASKMODE=title`; `TASKMODE=full` = title + body).
- **Truth**: the `src/**/*.rs` files that PR changed. The candidate PRs are fixed in `cands-<repo>.json` (re-fetching changes the set; `fetch_cands.py` shows how they were collected).
- **Index**: rebuilt from scratch at the PR's **base** commit for every task, so there is no leakage from the fix and no state carried between tasks.
- **Baseline `kw`**: score each file by the number of distinct task words it contains plus 3 x the number of those words in its path; take files in that order, skipping any that no longer fit. Untuned. Definition: the header of `bench.py`.
- **Cost**: every method is charged `bytes / 4` estimated tokens. Budgets 4,000 / 8,000 / 16,000.

## Two metrics

| `METRIC` | a file counts as found when | use |
|---|---|---|
| `strict` (default) | at least 50% of its content is in the bundle | **the README numbers** |
| `lenient` | the bundle lists it at all, even if truncated to a few tokens | tends to flatter `cs`: `kw` can only include whole files |

Numbers quoted without a metric in older #135 comments before 2026-10-31 12:45 are `lenient`.

## Run

Needs Python 3, `git`, `cargo`. Use a **dedicated** clone per repo: the script runs `git checkout -f` and writes `.contextsmith/` in it.

```bash
cargo build --release                         # from the repo root -> target/release/contextsmith
git clone --filter=blob:none https://github.com/tokio-rs/axum.git /tmp/bench/axum
git clone --filter=blob:none https://github.com/clap-rs/clap.git  /tmp/bench/clap
git clone --filter=blob:none https://github.com/sharkdp/bat.git   /tmp/bench/bat
git clone --filter=blob:none https://github.com/BurntSushi/ripgrep.git /tmp/bench/ripgrep
git clone --filter=blob:none https://github.com/sharkdp/fd.git /tmp/bench/fd

REPO=/tmp/bench/axum TASKMODE=title python3 bench/bench.py
REPO=/tmp/bench/clap TASKMODE=title python3 bench/bench.py
REPO=/tmp/bench/bat  TASKMODE=title python3 bench/bench.py
REPO=/tmp/bench/ripgrep CANDS=bench/cands-ripgrep.json TASKMODE=title python3 bench/bench.py
REPO=/tmp/bench/fd CANDS=bench/cands-fd.json TASKMODE=title python3 bench/bench.py
```

Options: `CSBIN` (binary path), `CANDS` (candidate file), `METRIC=lenient`, optional argument `N` = use only the first N candidates. To use your own candidates: `python3 bench/fetch_cands.py OWNER NAME OUT.json [rust|python|typescript]` (the language decides which changed files count as source), then `CANDS=OUT.json`. The candidate file is looked up as `cands-<repo directory name>.json`, so for the other languages below use the repo name as the clone directory.

## Unit tests

The pure helpers (`metrics.py`, `fetch_cands.py`, the summary code in `bench.py`) have unit tests that need no clone, no binary and no third-party package. CI runs them as the `bench-unittest` job; to run the same command locally from the repo root:

```bash
python3 -I -m unittest discover -s bench -p 'test_*.py'
```

## Expected (README table, `strict`, title only; recall averaged over tasks)

Values: measured 2026-11-03 on master `038eadc` (after #164), with the plain `bfs` expansion that was the default then. The current default is `bfs-capped` (#293); the Status table below has its numbers, and the Expected and Other languages tables are not re-measured. Earlier measurements are kept after the table as history.

| repo (tasks) | budget | context-smith | naive keyword match |
|---|---|---|---|
| axum (54) | 4k / 8k / 16k | 0.46 / 0.56 / 0.69 | 0.17 / 0.49 / 0.56 |
| clap (60) | 4k / 8k / 16k | 0.26 / 0.35 / 0.53 | 0.16 / 0.27 / 0.38 |
| bat (56) | 4k / 8k / 16k | 0.28 / 0.40 / 0.59 | 0.18 / 0.24 / 0.42 |
| ripgrep (26) | 4k / 8k / 16k | 0.15 / 0.22 / 0.49 | 0.08 / 0.19 / 0.27 |
| fd (74) | 4k / 8k / 16k | 0.40 / 0.57 / 0.75 | 0.25 / 0.37 / 0.69 |

History: at `aa4ef89` (before #164) the context-smith column was axum 0.45 / 0.54 / 0.67, clap 0.23 / 0.33 / 0.48, bat 0.25 / 0.35 / 0.48, ripgrep 0.15 / 0.22 / 0.49, fd 0.37 / 0.48 / 0.60. Those were the numbers of `master` after #142 (budget allocation), #143 (BFS neighbour scores), #151 (symbols scored per file, weight 0.5) and #162 (a file of which at least half fits is truncated, not skipped). Before #162 (#142 + #143 + #151) they were axum 0.22 / 0.52 / 0.67, clap 0.21 / 0.29 / 0.44, bat 0.16 / 0.30 / 0.53, ripgrep 0.04 / 0.17 / 0.22, fd 0.21 / 0.48 / 0.61. Before those fixes the same benchmark gave axum 0.23 / 0.33 / 0.45, clap 0.08 / 0.15 / 0.28, bat 0.08 / 0.08 / 0.10 (this is also what the 0.4.0 release produces).

If you only want the current ceiling to compare against: with the true files known, whole files that fit into 4k / 8k / 16k are axum 0.50 / 0.86 / 0.97, clap 0.55 / 0.73 / 0.87, bat 0.49 / 0.85 / 0.99.

## Other languages (Python, TypeScript; added 2026-11-01, #148)

None of these four repositories was used to choose any parameter (the symbol weight was chosen on axum, clap and bat), so this is the closer test of how the numbers carry over. Same method: title-only tasks, `strict` metric, index rebuilt at each PR's base commit, the first 60 candidates (most recently updated merged PRs that close exactly one issue and change 1-4 source files). Truth = the changed source files: `*.py` (not tests, docs, examples, benchmarks, scripts, `conftest.py`, `setup.py`) and `*.ts` / `*.tsx` (not `*.d.ts`, `*.test.ts`, `*.spec.ts`, test or docs directories).

| repo (language, tasks) | budget | context-smith | naive keyword match | ceiling |
|---|---|---|---|---|
| scrapy (Python, 59) | 4k / 8k / 16k | 0.29 / 0.42 / 0.48 | 0.19 / 0.29 / 0.47 | 0.47 / 0.80 / 0.97 |
| poetry (Python, 60) | 4k / 8k / 16k | 0.23 / 0.26 / 0.30 | 0.19 / 0.31 / 0.40 | 0.51 / 0.86 / 0.99 |
| hono (TypeScript, 60) | 4k / 8k / 16k | 0.60 / 0.72 / 0.83 | 0.35 / 0.56 / 0.66 | 0.80 / 1.00 / 1.00 |
| zod (TypeScript, 60) | 4k / 8k / 16k | 0.20 / 0.28 / 0.39 | 0.04 / 0.07 / 0.18 | 0.28 / 0.53 / 0.68 |

The context-smith column is the current value (master `038eadc`, 2026-11-03, after #164); the `kw` and ceiling columns did not change. The rest of this section is the analysis made at master `aa4ef89` (#142 + #143 + #151 + #162, before #164), where context-smith was scrapy 0.22 / 0.32 / 0.37, poetry 0.18 / 0.22 / 0.19, hono 0.58 / 0.70 / 0.68, zod 0.20 / 0.28 / 0.34; the 16k-below-8k drop on poetry and hono described below is not present in the current values. Before #162 (master `1e21261`) the four rows were scrapy 0.23 / 0.29 / 0.38, poetry 0.10 / 0.20 / 0.24, hono 0.45 / 0.65 / 0.74, zod 0.07 / 0.27 / 0.34. TypeScript is ahead of the baseline in both repositories at every budget (hono's 0.02 at 16k is noise). **Python is behind it at 16k in both** (by 0.10 on scrapy, 0.21 on poetry; poetry also at 8k by 0.09, and level at 4k). #162 raised 4k (+0.08 to +0.13 on poetry, hono and zod; -0.01 on scrapy) but lowered 16k on poetry (-0.05) and hono (-0.06), and on those two recall at 16k is now **below** recall at 8k, which should not happen when the budget grows. Cause, confirmed on the two poetry tasks that drop from 1.00 to 0.00 (`test_show.py`, 16,000 tokens, becomes the whole bundle): at 16k a large, high-ranked file that is not a truth file now has at least half of it fit, so it is truncated to the whole budget and the search ends; at 8k it was skipped. It is the effect #142 was meant to prevent, re-admitted for files up to twice the budget. Only these two tasks were examined; hono and bat were not. One task is worth about 0.02.

Where the Python gap comes from, from a one-off measurement made before #162 (the true files' rank in the unlimited-budget result, dependency expansion on; the script is not part of `bench/`, so this paragraph cannot be reproduced from this repository yet): the unlimited-budget result has a median of 108 files on poetry and 457 on scrapy (the search itself seeds at most 20, so dependency expansion adds the rest), against 245 on hono. On poetry the true files' recall at rank 10 is 0.25 for context-smith against 0.46 for the baseline, and 55% of the true files are not returned at all; on scrapy the figures are 0.43 against 0.55 at rank 10. On hono the ranking is better than the baseline (rank 1: 0.42 against 0.28). So for Python the ranking itself is weaker, unlike for Rust where the budget allocation was the main loss. The cause inside the ranking (path/identifier tokenisation, symbol extraction, the dependency graph) is not yet identified.

Speed on these repositories (about 390-510 indexed files): index 0.9-1.6 s median (2.1 s max), query 0.04-0.07 s.

## F1 and budget coverage, tuning/eval split ([#292](https://github.com/flipslidersand-labs/context-smith/issues/292))

Recall alone does not show how well the budget is used: a bundle that lists every file scores high recall at a large budget. `bench.py` now prints a second line per budget, `budget=B (new): ...`, with two more metrics (recall and cost lines are unchanged). Both are pure functions in `bench/metrics.py`, tested with `cd bench && python3 -m unittest test_metrics` (no clone needed).

| metric | definition |
|---|---|
| `f1` | file F1 = harmonic mean of precision and recall of the returned file set against the gold files, averaged over tasks. For `cs` the set is the one left after the `METRIC` filter. Penalises padding the bundle with non-gold files. |
| `cov` | budget coverage = share of the gold files' tokens that are inside the bundle (a half-truncated gold file counts half), averaged over tasks. For `cs` it uses the per-file tokens the bundle reports; `kw`/`rnd` include whole files. |

### Tuning / eval split

`bench/splits.json` marks which candidate repositories were used while choosing parameters (`tuning`: axum, clap, bat, scrapy, poetry, as stated in the Status section) and which were not (`eval`: ripgrep, fd, hono, zod). Rule: report both groups separately, and judge a change by the `eval` group only; a repository that is used to choose a parameter moves to `tuning` in the same PR. This does not add repositories. Still open: the `eval` group is only four repositories and some have been looked at in analysis; fresh repositories (or a public dataset such as LocBench, availability not checked: needs network access) would be a cleaner held-out set.

### Recomputing #166 and #174 with the new metrics: NOT RUN

The recomputation needs the nine clones and a release build, and about 2 minutes per repository, so it was not run in this PR and no table of new numbers is given here (the #166 / #174 result tables are not reproduced, to avoid inventing values). To produce it, per issue: check out the master commit of that result, `cargo build --release`, then for each repository

```bash
REPO=/tmp/bench/<name> TASKMODE=title python3 bench/bench.py | tee out-<name>.txt   # read the "(new)" lines
```

and put `f1` / `cov` for `cs` and `kw` at 4k / 8k / 16k into a table here, grouped by `splits.json`.

## Dependency expansion: BFS vs capped BFS vs PageRank ([#293](https://github.com/flipslidersand-labs/context-smith/issues/293))

Measured 2026-11-21 with one release binary built from the #508 branch (`2879e60`, based on master `dd51442`), switching the expansion with `CONTEXTSMITH_EXPAND` (added in #508; the default was `bfs` at the time). `strict`, title only, `eval` repositories only, one run each. Command per arm and repository:

```bash
REPO=<clone> TASKMODE=title CONTEXTSMITH_EXPAND=<arm> python3 bench/bench.py
```

- `bfs`: the current expansion (depth 2, score x0.5 per hop).
- `bfs-capped`: each parent expands to at most 10 neighbours, lowest degree first. A neighbour scores `parent * 0.5 / sqrt(degree)`.
- `ppr`: personalized PageRank (alpha 0.85) on the undirected deps graph, restricted to the `bfs` candidate set. Only the order changes.

`cs` recall per cell (`bfs` / `bfs-capped` / `ppr`):

| repo (tasks) | 4k | 8k | 16k |
|---|---|---|---|
| ripgrep (26) | 0.17 / 0.15 / 0.16 | 0.22 / 0.22 / 0.23 | 0.49 / 0.49 / 0.46 |
| fd (74) | 0.37 / 0.38 / 0.36 | 0.60 / 0.57 / 0.56 | 0.77 / 0.76 / 0.78 |
| hono (60) | 0.60 / 0.59 / 0.58 | 0.72 / 0.81 / 0.73 | 0.79 / 0.86 / 0.77 |
| zod (60) | 0.19 / 0.21 / 0.21 | 0.26 / 0.31 / 0.23 | 0.30 / 0.38 / 0.29 |
| **mean of 12 cells** | | | **0.457 / 0.478 / 0.447** |

The bar, set before the run: the `eval` mean improves by +0.02 or more, no cell drops by more than 0.04, and the query time does not get worse.

- **`ppr`: rejected.** Mean -0.010; worst cell fd 8k -0.04.
- **`bfs-capped`: meets the bar, but only just.** Mean +0.021; worst cell fd 8k -0.03.
  - The gain comes from the two TypeScript repositories (hono 8k +0.09, 16k +0.07; zod 8k +0.05, 16k +0.08). The two Rust repositories are flat or slightly down.
  - Each run was done once, and one task moves a cell by 0.01-0.04, so +0.021 is close to noise.
  - The default stayed `bfs` in #509 until a second run and a `tuning`-group check were done (below).
- **Speed.** Total wall time per repository, which includes indexing every task, was within about 10% across the three arms (ripgrep 10-12 s, fd 7-8 s, hono 53-59 s, zod 60-62 s). Query time was not measured on its own.
- Raw outputs: `out-<arm>-<repo>.txt`, kept outside the repository. `bfs-capped` was re-run after the review fix in `2879e60`; the numbers above are from the re-run.

### Second run and the tuning group: `bfs-capped` becomes the default

Measured 2026-11-21 with a release binary from master `53e4db1` (#508 merged). `bfs` and `bfs-capped` were each run once on all nine repositories.

- **The second `eval` run matched the first in every cell** (two decimals).
  - The bench is deterministic, so a repeat run adds no information.
  - What remains uncertain is the small task count: one task moves a cell by 0.01-0.04.
- **Results:**

  | group | cells | `bfs` mean | `bfs-capped` mean | difference | worst cell |
  |---|---|---|---|---|---|
  | `eval` | 12 | 0.457 | 0.477 | +0.020 | fd 8k -0.03 |
  | `tuning` | 15 | 0.393 | 0.417 | +0.024 | bat 4k -0.02 |

  - No cell in either group drops by more than 0.04.
  - `tuning` gains: axum +0.03 to +0.06, bat 8k/16k +0.05/+0.07, scrapy 8k/16k +0.04/+0.07.
  - clap and poetry are unchanged in every cell.
- **Effect on the targets:**
  - T1 is unchanged: poetry 8k and 16k are below `kw` with both modes.
  - T2 gains scrapy, which goes from 0.47 to 0.54 at 16k against `kw` 0.47.
- **Speed:** total wall time per repository was the same or slightly lower with `bfs-capped`.
- **Decision:** `bfs-capped` is now the default. The decision rests on the `eval` result, +0.020, which is exactly the bar. The `tuning` group was tuned on and does not count as evidence for the gain; it was used only to check that no cell drops. `CONTEXTSMITH_EXPAND=bfs` restores the previous behaviour.
- **Raw outputs:** kept outside the repository, as before.

## Targets and current status ([#147](https://github.com/flipslidersand-labs/context-smith/issues/147))

Provisional targets, in terms of the `strict`, title-only recall above. Review date: 2026-11-15. A PR that changes accuracy updates the table below.

- **T1 (floor)**: in every cell (repo x 4k / 8k / 16k), context-smith >= naive keyword match - 0.02 (within one task of equal). **#135 is closed when T1 holds.**
- **T2 (value)**: at 16k, context-smith beats the naive keyword match by 0.05 or more.
- **T3 (reference)**: at 16k, 70% of the ceiling (the whole true files that fit). Revisit after T1 and T2.

Status, measured 2026-11-21 on master `53e4db1` with `CONTEXTSMITH_EXPAND=bfs-capped` (the default after #293; see the expansion section above), binary from `cargo build --release`, 9 repositories, one run each (`cs` / `kw`, difference in brackets; one task is worth 0.02-0.04):

| repo (tasks) | 4k | 8k | 16k |
|---|---|---|---|
| axum (54) | 0.47 / 0.17 (+0.30) | 0.58 / 0.49 (+0.09) | 0.70 / 0.56 (+0.14) |
| clap (60) | 0.26 / 0.16 (+0.10) | 0.35 / 0.27 (+0.08) | 0.53 / 0.38 (+0.15) |
| bat (56) | 0.28 / 0.18 (+0.10) | 0.40 / 0.24 (+0.16) | 0.63 / 0.42 (+0.21) |
| ripgrep (26) | 0.15 / 0.08 (+0.07) | 0.22 / 0.19 (+0.03) | 0.49 / 0.27 (+0.22) |
| fd (74) | 0.38 / 0.25 (+0.13) | 0.57 / 0.37 (+0.20) | 0.76 / 0.69 (+0.07) |
| scrapy (59) | 0.29 / 0.19 (+0.10) | 0.45 / 0.29 (+0.16) | 0.54 / 0.47 (+0.07) |
| poetry (60) | 0.23 / 0.19 (+0.04) | 0.25 / 0.31 (**-0.06**) | 0.29 / 0.40 (**-0.11**) |
| hono (60) | 0.59 / 0.35 (+0.24) | 0.81 / 0.56 (+0.25) | 0.86 / 0.66 (+0.20) |
| zod (60) | 0.21 / 0.04 (+0.17) | 0.31 / 0.07 (+0.24) | 0.38 / 0.18 (+0.20) |

- **T1: not met.** (2026-11-21 table; 2026-12-04: 26 of 27, see below.) 25 of 27 cells hold; poetry at 8k and 16k do not. Tuning `rarest_terms` by path frequency did not close it (tried 2026-11-03, rejected: net zero across eight repositories, scrapy fell below `kw`).
- **T2: 8 of 9 repositories** (unchanged on 2026-12-04). The miss is poetry (-0.11). scrapy moved from +0.01 to +0.07 with `bfs-capped` (#293). The 2026-11-03 table (master `038eadc`, plain `bfs`) had scrapy +0.01 and poetry -0.10.
- axum, clap, bat, scrapy and poetry were used while tuning; ripgrep, fd, hono and zod were not used to choose a parameter. Gains on the tuned repositories alone do not count as evidence.
- **Re-measured 2026-12-04 on master `3398e84` ([#591](https://github.com/flipslidersand-labs/context-smith/issues/591)): 24 of 27 cells are identical to the table above; the three that moved are poetry's `cs` values, all upward** (two decimals; every `kw` value is identical). poetry (`cs` / `kw`): 4k 0.25 / 0.19 (+0.06), 8k 0.30 / 0.31 (-0.01), 16k 0.34 / 0.40 (-0.06); the table above has 0.23, 0.25 and 0.29 for `cs`. The 103 commits since `53e4db1` include #530 (no dependency edges to unknown-language files), #529 (`bfs-capped` K slots), #631 (CJK bigram table) and #635. Same method: `strict`, `TASKMODE=title`, release binary built at `3398e84` (`contextsmith 0.6.0`), one clone per repository, one run each, the nine repositories run in parallel on one machine (12 cores). Task counts are unchanged (54 / 60 / 56 / 26 / 74 / 59 / 60 / 60 / 60).
  - Against the ADR-005 bar (decided before measuring): the `eval` mean difference is 0.000 (ripgrep, fd, hono and zod are all identical; bar: not lower) and no cell dropped (the worst difference is 0.00; bar: no drop of more than 0.04). #529 and #530 are kept. The only movement is in `tuning` (poetry), which does not count as evidence for a gain. Which change moved poetry was not isolated (#529, #530, #631 and #635 are all in the range). T1: 26 of 27 cells hold; poetry 8k now holds (-0.01) and poetry 16k (-0.06) is still the only miss, so #135 stays open. T2: still 8 of 9; poetry at 16k is -0.06 (was -0.11).
  - Limits: equal at two decimals does not prove the per-task output is identical, and one run per cell has not been checked for run-to-run noise. Speed was not measured separately: the nine repositories ran at the same time, so the wall times in the raw outputs are not comparable with the Speed table below. The raw outputs are kept outside the repository, as before.
- The Expected and Other languages tables above carry the 2026-11-03 values (plain `bfs`, master `038eadc`), not the values in this table. Their earlier values are kept there as history. `bench.py` was not changed.

### Speed (must not get worse)

Limits: index <= 3 s and query <= 0.2 s for a repository of about 500 files; the large-repository figure below is a reference, not a limit.

| repo | indexed files | index (5 runs) | query (9 runs, 16k) |
|---|---|---|---|
| the repos above | 390-510 | 0.9-1.6 s median | 0.04-0.07 s |
| cargo (`2be5575ba`, Rust) | 3,078 | 9.6-11.4 s (median 10.1 s) | 0.11-0.14 s |

Index time grows about linearly with the file count (about 3 ms per file); query time grows slowly. Measured with `/usr/bin/time` on one machine, release binary, index deleted before each run, three different task titles for the queries. Larger repositories (10,000+ files) are not measured.

## Verified

The first verification, on 2026-10-31 (master `239a17b`, i.e. before #142 and #143; binary built with `cargo build --release`, three repos run in parallel): **all 18 cells of the then-current table matched exactly** (two decimals). The then-current table was measured on 2026-11-01 with a binary built from master `6aea5f2` (#142 + #143 + #151), run twice per repo with identical results. Counts: axum 54 measured (55 candidates, 1 skipped by the script: checkout failed, or no truth file is in the index at the base commit), clap 60 (`cands-clap.json` holds the 60 candidates the README used; the fetch returned more), bat 56. Runtime about 1.5-2 minutes per repo (84 s / 124 s / 120 s) plus 1.2 minutes to build; the clones are the larger cost. Re-run twice (axum 2x, clap 2x, bat 2x): recall was identical every time; the reported `cost` of context-smith on bat differed slightly between the two runs (e.g. 14585 vs 14539 at 16k). The cause was the order of equal-score files, which came from a hash map; #142 breaks ties by path, and after it two runs were identical in recall and cost. The index is rebuilt per task and the random baseline is seeded.

ripgrep (26 candidates, added 2026-11-01) was measured on master `ffc78b0` (#142 + #143 + #151 + #156), run twice with identical results: 26 measured, 0 skipped, 0 `cs` query errors. It is the repository the fixes were *not* developed on; see #135 for stage-by-stage numbers (A: before the series, B: symbols only, C: #142 + #143 only, D: current).

On 2026-11-01, on master `aa4ef89` (#142 + #143 + #151 + #162): axum, clap, bat, ripgrep and fd reproduce the numbers measured for #162 with a binary built from the PR branch (two measurements, identical to two decimals). fd (74 candidates, added here; 0 skipped, 0 `cs` query errors) was not used to choose any parameter. scrapy, poetry, hono and zod were measured once (59 / 60 / 60 / 60 tasks; 0 query errors).

The Issue bodies in `cands-*.json` have third-party home-directory paths replaced with `/home/USER` (or `/Users/USER`) before committing; titles and truth files are untouched, so the `title` numbers above are unaffected. The `full` numbers quoted in #135 were measured before this and were not re-run.

The Python and TypeScript candidate files carry **no Issue bodies**: they are third-party text, `gitleaks` flagged a pasted WebSocket handshake key and (through one keyword) every commit SHA in `cands-hono.json`, and only `TASKMODE=full` needs them. `fetch_cands.py` now leaves bodies out unless `--with-body` is given (do not commit those files), and `bench.py` stops with a message if `TASKMODE=full` is asked of a file without bodies. The Rust files still contain bodies, so `TASKMODE=full` works for them only.

The `full` (title + body) task mode is available but is not what the README table reports.
