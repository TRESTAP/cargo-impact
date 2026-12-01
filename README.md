# cargo-impact

Runs only the tests that a branch's untested commits can affect, for Rust
workspaces whose full test suite is too large to run on every change.

```
cargo impact status   # the commits and files not tested yet
cargo impact list     # the tests that would run, and the reason for each
cargo impact run      # run them; when they pass, record HEAD as tested

cargo impact map build [-p PACKAGE]... [--jobs N]   # build the coverage map
cargo impact map update [--workspace] [--jobs N]    # bring the map to HEAD
cargo impact map stats                              # files most tests execute
```

Install: `cargo install --path .` (or `--git <this repository>`). It needs
`git` and `cargo`; the map commands need `rustup component add llvm-tools`;
`graphify` is optional.

## How tests are selected

1. **What is untested (git).** A passing `run` records HEAD in
   `refs/impact/tested/<branch>`. The next run looks at the files changed
   since that commit, or since the merge base with the base branch (`main`),
   whichever leaves fewer files, plus everything uncommitted. On the base
   branch itself only the recorded commit counts.
2. **The coverage map.** `.impact/map.json`, built on the base branch,
   records for every test the lines of the repository it executed. A changed
   source file runs the tests that executed its changed lines. This is what
   narrows a source change to single tests.
3. **The code graph (graphify), optional.** `graphify update .` builds
   `graphify-out/graph.json` when it is missing or old. The graph says which
   files depend on a changed file. It cannot follow a call through a string
   (an HTTP path, a command line) and misses calls it cannot resolve, so it
   only ever adds tests.

For each changed file:

| The file is | What runs |
|---|---|
| matched by `ignore`, or outside every package | nothing (listed with the reason) |
| matched by `widen.workspace` (`Cargo.lock`, ...) | every package |
| matched by `widen.package`, or not Rust source | its whole package |
| the root of an integration test (`tests/x.rs`) | that test target |
| a module of a directory test target (`tests/it/x.rs`) | that module's tests, if the graph shows no other module using it; else the target |
| another file under `tests/` (helpers, snapshots) | every test target of the package |
| source the map knows | the tests that executed its changed lines (see below), plus the file's own unit tests |
| source the map does not know | the tests of the files that depend on it (graph), if the map knows those; else its whole package |
| source, with no map at all | its whole package, plus tests of other packages that reach it (graph) |

The tests named in `always` run every time, and an `[[also]]` rule adds
tests for the paths it names. When the answer is unknown the whole package
runs: a missing or old map, a missing graph or a missing `graphify` never
makes the selection smaller.

### Changed lines

The changed places of a file are the hunks of `git diff` between the map's
commit and the working tree, in the map commit's line numbers.

| The change | Tests selected |
|---|---|
| only comments or blank lines | none |
| replaces or removes lines with code | those that executed one of the lines |
| adds lines inside code | those that executed the code just before or just after |
| adds a function where no code is (between items) | none: only other changes can reach it |
| declares something (`struct`, `enum`, `trait`, `impl`, `type`, `const`, `static`, `use`, `mod`, an attribute, a macro) | every test that executed the file |
| is inside type declarations of a file no test executed (types only) | the tests that executed the files of the package naming a changed type |
| touches lines that hold no code and is not a comment (a field, a variant) | every test that executed the file |

A line that every test runs selects every test: adding a route to a router
function, for example, selects all tests that build the router.

Also run, whenever a file changes in their package or in a package theirs
depends on:

- tests that did not pass while the map was built (their record stops where
  they failed);
- test code changed since the map's commit (it may hold tests the map does
  not know);
- test targets the map was not built from (`[map] unmapped_users = false`
  limits this to the changed file's own package).

Doc tests are never in the map and run whenever their package's source
changes.

## The map

**Build.** `cargo impact map build`, on the base branch with a clean tree.
Every test runs once, alone, built with `-C instrument-coverage` in a target
directory of its own (`.impact/target`), and `llvm-cov export -format=lcov`
gives the lines it executed. That is a second build of the workspace and one
process per test; a run that stops continues at the same commit from the
last finished test target. With `-p` the map covers only those packages.
Instrumentation is set through `CARGO_TARGET_<HOST>_RUSTFLAGS`, so build
scripts that compile for another target (WebAssembly) are not affected.

**Update.** `cargo impact map update` brings the map from its commit to
HEAD without running everything again:

- it selects, with the old map, the tests the changes since then can affect
  (what a check would run for them, without `always`), and maps those again;
- a test target with changed test code is listed again, so new tests are
  added and deleted tests leave the map;
- every other test keeps its record, with its line numbers moved through the
  diff to the new text of each changed file;
- targets that left the workspace are dropped;
- a test target the map does not have yet, in its packages and in those
  named with `-p` (`--workspace`: all of them), is mapped in full and added,
  so a first map of a few packages grows to the whole workspace and new
  crates join by themselves. The map is saved after each such target.

An update trusts the selection: a test it wrongly leaves out keeps its old
record. Build the map from nothing now and then.

**Sharing.** The environment variable `CARGO_IMPACT_MAP` names a map
elsewhere than `[map] path`, for worktrees that read the map of the main
checkout. `contrib/impact-map.sh` keeps such a map in a worktree of the base
branch and puts each new version in place in one step.

A map is not used when its commit is not an ancestor of HEAD, when it is
more than `max_age_commits` behind, or when it was written by another
version of this tool.

## impact.toml

At the repository root; every key is optional. Defaults are shown.

```toml
base = "main"
# "package", "package/lib", "package/test/NAME", "package/bin/NAME",
# a target optionally followed by "::FILTER".
always = []
ignore = ["graphify-out/**", ".impact/**"]

[widen]
package = ["**/build.rs", "**/Cargo.toml"]
workspace = ["Cargo.toml", "Cargo.lock", ".cargo/**", "rust-toolchain*"]

# Extra tests for changed paths, in whatever package (or none) they are:
# [[also]]
# paths = ["crates/store/migrations/**", "docs/openapi.json"]
# tests = ["api/test/rls", "api"]
# only = false   # true: for a matching file that is not Rust source, these
#                # tests are all it selects (its package does not run whole)

[graph]
enabled = true
command = ["graphify", "update", "."]
path = "graphify-out/graph.json"
depth = 2

[map]
path = ".impact/map.json"
max_age_commits = 200
target_dir = ".impact/target"
test_timeout_secs = 600
unmapped_users = true   # false: unmapped targets run whole only in the changed file's own package
other_packages = true   # false: a changed file selects only tests of its own package

[run]
wrapper = []        # put in front of every `cargo test`
after_target = []   # run after each test target (cleanup)
doc_tests = true
```

Patterns: `*` and `?` inside one path segment, `**` for any number of
segments. Add `graphify-out/` and `.impact/` to the repository's
`.gitignore`.

## Debug data

`--debug` (or `CARGO_IMPACT_DEBUG=1`) with `list` or `run` says on standard
error where the time went and why the selection is what it is:

- each phase of the selection with its seconds and calls: reading git,
  `cargo metadata`, loading the map, the per-file git calls, loading or
  building the code graph;
- each changed file with the tests it added (filters no earlier file had
  added), the targets it made run whole, its reasons and the seconds spent
  on it; the tests that always run are listed as `(always)`;
- `run` only: each target is built first (`cargo test --no-run`) so that
  building and running are timed apart, the tests are counted from the
  harness's `test result:` lines, and `after_target` is timed. A line per
  step, and the sums at the end. Doc tests are not built apart.

`--debug-file PATH` (or `CARGO_IMPACT_DEBUG_FILE`) does the same and also
appends one JSON line per command to PATH: `command`, `branch`, `head`,
`since`, `map`, `graph`, `secs`, `phases`, `files` (every changed file, as
above), `steps` (what was selected) and, for `run`, `run` (per step `ok`,
`build_secs`, `test_secs`, `after_secs`, `passed`, `failed`, `ignored`,
`filtered_out`, `harness_secs`) and `passed`. `list --json --debug` carries
the same record under the key `debug`.

The separate build costs one more `cargo` start per target (a second or
two when nothing has to be built).

## What a run logs

Always, on standard error:

- with the plan: `tests: about 82 to run, 1798 of the 1880 in the coverage
  map skipped`, and per target `about 30 of 489 test(s)`. The numbers come
  from the coverage map: a filter that matches no test of the map counts as
  one (a test newer than the map); targets the map does not have, and doc
  tests, are counted only when they have run;
- before each target: `impact: [3/10] api test it: about 30 of 489 test(s)
  to run, 459 skipped`;
- after each target, from the harness's own `test result:` lines:
  `impact: [3/10] done: api test it: tests 11.2 s (30 passed, 0 failed, 0
  ignored, 459 skipped; harness 10.8 s)`, then the running totals:
  `impact: so far: 54 test(s) run (54 passed, 0 failed), 0 ignored, 1203
  skipped, 7 step(s) left, 212 s`;
- at the end: the tests run, passed, failed and ignored, those skipped in
  the targets that ran, and those of the map in targets not selected.

`list --json` has the same forecast under `tests` and per step
(`expected`, `known`).

## Limits

- Module filters come from file paths (`src/a/b.rs` is `a::b`); a module
  placed with `#[path]` is not found by its tests' filter.
- A test is found in a file by its attribute (`#[test]`, `#[tokio::test]`,
  `rstest`, `test_case`, `proptest!`, `quickcheck`); tests made by other
  macros are not seen.
- What a change declares is read from the first words of the changed lines,
  not from a parse of the file.
- A test that depends on something the lines do not show (a data file, an
  environment variable, a migration) is not selected by a change of it
  unless an `[[also]]` rule says so.
- Keep the full suite as the check before a release.
