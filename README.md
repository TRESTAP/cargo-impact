# cargo-impact

Runs only the tests that a branch's untested commits can affect, for Rust
workspaces whose full test suite is too large to run on every change.

```
cargo impact status   # the commits and files not tested yet
cargo impact list     # the tests that would run, and the reason for each
cargo impact run      # run them; when they pass, record HEAD as tested
cargo impact map build [-p PACKAGE]... [--jobs N]   # build the coverage map
cargo impact map stats                              # files most tests execute
```

Install: `cargo install --path .` (or `--git <this repository>`). It needs
`git` and `cargo`; `graphify` is optional.

## How tests are selected

1. **What is untested (git).** A passing `run` records HEAD in
   `refs/impact/tested/<branch>`. The next run looks at the files changed
   since that commit, or since the merge base with the base branch (`main`),
   whichever leaves fewer files, plus everything uncommitted. On the base
   branch itself only the recorded commit counts.
2. **The code graph (graphify).** If the repository has no
   `graphify-out/graph.json`, or it was built at another commit, or files
   are uncommitted, `graphify update .` builds it first. The graph says which
   files depend on a changed file. It cannot follow a call through a string
   (an HTTP path, a command line) and misses calls it cannot resolve, so it
   only ever adds tests.
3. **The coverage map.** `.impact/map.json`, built on the base branch, lists
   for each source file the tests that executed it. This is what narrows a
   source change to single tests.

For each changed file:

| The file is | What runs |
|---|---|
| matched by `ignore`, or outside every package | nothing (listed with the reason) |
| matched by `widen.workspace` (`Cargo.lock`, ...) | every package |
| matched by `widen.package`, or not Rust source | its whole package |
| the root of an integration test (`tests/x.rs`) | that test target |
| a module of a directory test target (`tests/it/x.rs`) | that module's tests, if the graph shows no other module using it; else the target |
| another file under `tests/` (helpers, snapshots) | every test target of the package |
| source the map knows | the tests that executed it, plus the file's own unit tests |
| source the map does not know | the tests of the files that depend on it (graph), if the map knows those; else its whole package |
| source, with no map at all | its whole package, plus tests of other packages that reach it (graph) |

The tests named in `always` run every time, and an `[[also]]` rule adds
tests for the paths it names (migrations that another package's tests
depend on, for example). When the answer is unknown the
whole package runs: a missing graph, a missing or old map, or a missing
`graphify` never makes the selection smaller.

## Building the map

`cargo impact map build`, on the base branch with a clean tree. It needs
`rustup component add llvm-tools`. Every test runs once, alone, built with
`-C instrument-coverage` in a target directory of its own
(`.impact/target`), and `llvm-cov` reads which files it executed. That is a
second full build of the workspace and one process per test: run it when
the machine is free. A run that stops continues at the same commit from the
last finished test target.

The environment variable `CARGO_IMPACT_MAP` names a map elsewhere than
`[map] path`, for worktrees that share the map of the main checkout.

With `-p`, the map covers only those packages. That is safe: a target the
map was not built from runs whole whenever a file changes in its package or
in a package it depends on. Doc tests are never in the map and run whenever
their package's source changes.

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

[run]
wrapper = []        # put in front of every `cargo test`
after_target = []   # run after each test target (cleanup)
doc_tests = true
```

Patterns: `*` and `?` inside one path segment, `**` for any number of
segments. Add `graphify-out/` and `.impact/` to the repository's
`.gitignore`.

## Limits

- Module filters come from file paths (`src/a/b.rs` is `a::b`); a module
  placed with `#[path]` is not found by its tests' filter.
- A test is found in a file by its attribute (`#[test]`, `#[tokio::test]`,
  `rstest`, `test_case`, `proptest!`, `quickcheck`); tests made by other
  macros are not seen, which matters only for unit tests added to a file
  after the map was built.
- A selection is as good as the map is recent. Keep the full suite as the
  check before a release.
