//! `cargo impact`: run only the tests that a branch's untested commits can
//! affect. See README.md.

mod config;
mod debug;
mod git;
mod glob;
mod graph;
mod map;
mod mapbuild;
mod run;
mod select;
mod workspace;

use std::process::ExitCode;

use config::Config;
use git::{Repo, Untested, short};
use run::Step;
use select::Selection;

const USAGE: &str = "\
cargo impact <command> [options] [-- <cargo test options> [-- <test binary options>]]

Commands:
  status   the commits and files not tested yet
  list     the tests that would run, and why
  run      run them; when they pass, record HEAD as tested
  mark     record HEAD as tested without running anything
  graph    build or update the code graph
  map build [-p PACKAGE]... [--jobs N]
           build the coverage map at HEAD (every test once, instrumented;
           with -p only those packages, the rest stays unknown)
  map update [--workspace | -p PACKAGE...] [--jobs N]
           bring the map to HEAD: only the tests that the changes since its
           commit can affect run again; new tests are added, deleted ones
           removed. Targets the map does not have yet, of its packages and
           of those named (--workspace: all), are mapped in full
  map stats
           the files that most tests execute

Options:
  --base REF     the branch whose state counts as tested (default: `base` in
                 impact.toml, else main)
  --since REF    test everything changed since REF, whatever was recorded
  --no-graph     do not use the code graph
  --no-map       do not use the coverage map
  --no-mark      run: do not record HEAD as tested
  --keep-going   run: do not stop at the first failing target
  --json         status, list: machine-readable output
  --debug        list, run: where the time went (each phase of the selection;
                 run: per target the build apart from the tests, and the
                 tests counted) and what each changed file selected, on
                 standard error; with list --json under the key `debug`.
                 Also on with CARGO_IMPACT_DEBUG=1
  --debug-file PATH
                 --debug, and one JSON line per command appended to PATH.
                 Also CARGO_IMPACT_DEBUG_FILE
";

#[derive(Debug, Default)]
struct Opts {
    command: String,
    /// The word after `map`.
    sub: Option<String>,
    packages: Vec<String>,
    jobs: Option<usize>,
    /// map update: every package of the workspace belongs in the map.
    workspace: bool,
    base: Option<String>,
    since: Option<String>,
    no_graph: bool,
    no_map: bool,
    no_mark: bool,
    keep_going: bool,
    json: bool,
    debug: bool,
    debug_file: Option<String>,
    cargo_args: Vec<String>,
    test_args: Vec<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = args.iter();
    // `cargo impact ...` passes the subcommand's own name first.
    let mut first = it.next();
    if first.map(String::as_str) == Some("impact") {
        first = it.next();
    }
    o.command = first.cloned().ok_or("no command given")?;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--base" => o.base = Some(it.next().ok_or("--base needs a value")?.clone()),
            "--since" => o.since = Some(it.next().ok_or("--since needs a value")?.clone()),
            "--no-graph" => o.no_graph = true,
            "--no-map" => o.no_map = true,
            "--no-mark" => o.no_mark = true,
            "--keep-going" => o.keep_going = true,
            "--json" => o.json = true,
            "--debug" => o.debug = true,
            "--debug-file" => {
                o.debug_file = Some(it.next().ok_or("--debug-file needs a path")?.clone())
            }
            "--workspace" => o.workspace = true,
            "-p" | "--package" => o
                .packages
                .push(it.next().ok_or("-p needs a package")?.clone()),
            "--jobs" => {
                let n = it.next().ok_or("--jobs needs a number")?;
                o.jobs = Some(n.parse().map_err(|_| format!("--jobs {n}: not a number"))?);
            }
            word if o.command == "map" && o.sub.is_none() && !word.starts_with('-') => {
                o.sub = Some(word.to_owned())
            }
            "--" => {
                let rest: Vec<String> = it.cloned().collect();
                let mut halves = rest.splitn(2, |x| x == "--");
                o.cargo_args = halves.next().unwrap_or_default().to_vec();
                o.test_args = halves.next().unwrap_or_default().to_vec();
                break;
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(o)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") || args.is_empty() {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let opts = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("impact: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && v != "0");
    let file = opts
        .debug_file
        .clone()
        .or_else(|| env("CARGO_IMPACT_DEBUG_FILE"));
    if opts.debug || file.is_some() || env("CARGO_IMPACT_DEBUG").is_some() {
        debug::enable(file.map(std::path::PathBuf::from));
    }
    match dispatch(&opts) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("impact: {e}");
            ExitCode::from(2)
        }
    }
}

/// Everything a command needs about the repository.
struct Context {
    repo: Repo,
    cfg: Config,
    untested: Untested,
}

impl Context {
    fn load(opts: &Opts) -> Result<Context, String> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let repo = Repo::discover(&cwd)?;
        let mut cfg = Config::load(&repo.root)?;
        if let Some(b) = &opts.base {
            cfg.base = b.clone();
        }
        let untested = debug::timed("git: untested commits and files", || {
            repo.untested(&cfg.base, opts.since.as_deref())
        })?;
        Ok(Context {
            repo,
            cfg,
            untested,
        })
    }

    /// Whether the working tree has changes that matter (not ignored ones).
    fn dirty(&self) -> bool {
        self.untested
            .uncommitted
            .iter()
            .any(|f| !glob::any(&self.cfg.ignore, f))
    }

    fn header(&self) -> String {
        let u = &self.untested;
        format!(
            "{} at {}: {} untested commit(s), {} changed file(s) since {}{}",
            u.branch.as_deref().unwrap_or("detached HEAD"),
            short(&u.head),
            u.commits.len(),
            u.files.len(),
            u.start.describe(&self.cfg.base),
            if self.dirty() {
                " (with uncommitted changes)"
            } else {
                ""
            },
        )
    }
}

struct Prepared {
    selection: Selection,
    steps: Vec<Step>,
    graph: String,
    map: String,
    /// How many tests the coverage map knows, when there is one.
    map_tests: Option<usize>,
}

impl Prepared {
    /// How many tests will run and how many are skipped, as far as the
    /// coverage map can say.
    fn forecast(&self) -> String {
        let expected: usize = self.steps.iter().filter_map(|s| s.expected).sum();
        let unknown = self.steps.iter().filter(|s| s.expected.is_none()).count();
        let rest = match unknown {
            0 => String::new(),
            n => format!(
                "; {n} target(s) the map does not have (doc tests among them) run whole, how many tests is known only then"
            ),
        };
        match self.map_tests {
            Some(total) => format!(
                "tests: about {expected} to run, {} of the {total} in the coverage map skipped{rest}",
                total.saturating_sub(expected)
            ),
            None => {
                "tests: how many run is known only when they have run (no coverage map)".to_owned()
            }
        }
    }

    fn forecast_json(&self) -> serde_json::Value {
        let expected: usize = self.steps.iter().filter_map(|s| s.expected).sum();
        serde_json::json!({
            "expected": expected,
            "in_map": self.map_tests,
            "skipped": self.map_tests.map(|t| t.saturating_sub(expected)),
            "targets_not_in_map": self.steps.iter().filter(|s| s.expected.is_none()).count(),
        })
    }
}

fn prepare(ctx: &Context, opts: &Opts) -> Result<Prepared, String> {
    let root = &ctx.repo.root;
    let ws = debug::timed("cargo metadata", || workspace::Workspace::load(root))?;
    // Nothing changed: no graph is needed, and none is built.
    let nothing = ctx.untested.files.is_empty();

    let (map, map_status) = if opts.no_map {
        (None, "not used (--no-map)".to_owned())
    } else {
        // CARGO_IMPACT_MAP names a map elsewhere: a worktree reads the one
        // kept in the main checkout.
        let path = std::env::var_os("CARGO_IMPACT_MAP")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| root.join(&ctx.cfg.map.path));
        match debug::timed("coverage map: load", || map::Map::load(&path)) {
            // A map this version cannot read is like no map: the selection
            // is wider, never wrong.
            Err(e) => (None, format!("not used: {e}")),
            Ok(None) => (
                None,
                format!("none at {} (whole packages run)", ctx.cfg.map.path),
            ),
            Ok(Some(m)) => match ctx.repo.commits_since(&m.commit) {
                None => (
                    None,
                    format!(
                        "not used: built at {}, which is not an ancestor of HEAD",
                        short(&m.commit)
                    ),
                ),
                Some(age) if age > ctx.cfg.map.max_age_commits => (
                    None,
                    format!(
                        "not used: built {age} commits ago (limit {}); rebuild it",
                        ctx.cfg.map.max_age_commits
                    ),
                ),
                Some(age) => {
                    let s = format!("built at {} ({age} commit(s) ago)", short(&m.commit));
                    (Some(m), s)
                }
            },
        }
    };

    // Asked only when the map cannot answer for a file.
    let lazy = (!opts.no_graph && ctx.cfg.graph.enabled && !nothing)
        .then(|| graph::Lazy::new(root, &ctx.cfg.graph, &ctx.untested.head, ctx.dirty()));

    let has_tests =
        |f: &str| std::fs::read_to_string(root.join(f)).is_ok_and(|t| has_test_attribute(&t));
    // What changed in a file since the map's commit, in that commit's lines.
    let changes = |f: &str| {
        // Only what the branch did itself: places that came with merged
        // commits were tested where they were made.
        debug::timed("git: a file's own changed lines", || {
            map.as_ref().and_then(|m| {
                ctx.repo
                    .own_changes_since(&m.commit, ctx.untested.start.commit(), f)
            })
        })
    };
    let since_map = debug::timed("git: files changed since the map", || {
        map.as_ref()
            .map(|m| ctx.repo.changed_since(&m.commit))
            .unwrap_or_default()
    });
    let type_users = |f: &str| {
        debug::timed(
            "git: a file's changed types and the lines naming them",
            || -> Option<select::Users> {
                map.as_ref()?;
                let names = ctx
                    .repo
                    .changed_types_since(ctx.untested.start.commit(), f)?;
                let pkg = ws.owner(f)?;
                // In the text of the map's commit, whose line numbers the
                // map has: a use that is newer is a change of the file that
                // uses it.
                Some(
                    ctx.repo
                        .lines_naming(&map.as_ref()?.commit, &pkg.dir, f, &names),
                )
            },
        )
    };
    let select_start = std::time::Instant::now();
    let selection = select::select(&select::Inputs {
        ws: &ws,
        cfg: &ctx.cfg,
        changed: &ctx.untested.files,
        graph: lazy.as_ref().map(|g| g as &dyn graph::Dependents),
        map: map.as_ref(),
        has_tests: &has_tests,
        changes: &changes,
        since_map: &since_map,
        type_users: &type_users,
        test_names: &|f| {
            std::fs::read_to_string(root.join(f))
                .ok()
                .and_then(|t| test_names(&t))
        },
    });
    debug::add(
        "selection (with its git and code graph calls)",
        select_start.elapsed().as_secs_f64(),
    );
    let graph_status = match &lazy {
        Some(l) => l.status(),
        None if opts.no_graph => "not used (--no-graph)".to_owned(),
        None if !ctx.cfg.graph.enabled => "not used (off in impact.toml)".to_owned(),
        None => "not needed".to_owned(),
    };
    if !selection.errors.is_empty() {
        return Err(format!("impact.toml:\n  {}", selection.errors.join("\n  ")));
    }
    let mut steps = run::plan(&selection);
    if let Some(m) = &map {
        run::estimate(&mut steps, m);
    }
    Ok(Prepared {
        map_tests: map.as_ref().map(|m| m.tests.len()),
        selection,
        steps,
        graph: graph_status,
        map: map_status,
    })
}

/// Whether Rust source text declares a test.
/// The names of the test functions in Rust source `text`; `None` when a
/// macro makes tests, or a test attribute is not followed by a function.
fn test_names(text: &str) -> Option<Vec<String>> {
    let made = [
        "proptest!",
        "#[quickcheck",
        "#[rstest",
        "#[test_case",
        "macro_rules!",
    ];
    if made.iter().any(|m| text.contains(m)) {
        return None;
    }
    let mut out = Vec::new();
    let mut pending = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("#[")
            && ["#[test]", "::test]", "::test("]
                .iter()
                .any(|m| t.contains(m))
        {
            pending = true;
        } else if pending && !(t.is_empty() || t.starts_with("#[") || t.starts_with("//")) {
            pending = false;
            let name: String = t
                .split("fn ")
                .nth(1)?
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                return None;
            }
            out.push(name);
        }
    }
    Some(out)
}

fn has_test_attribute(text: &str) -> bool {
    [
        "#[test]",
        "::test]",
        "::test(",
        "#[rstest",
        "#[test_case",
        "proptest!",
        "#[quickcheck",
    ]
    .iter()
    .any(|m| text.contains(m))
}

fn dispatch(opts: &Opts) -> Result<ExitCode, String> {
    match opts.command.as_str() {
        "status" => {
            let ctx = Context::load(opts)?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status_json(&ctx)).unwrap()
                );
            } else {
                println!("{}", ctx.header());
                for c in &ctx.untested.commits {
                    println!("  {c}");
                }
                for f in &ctx.untested.files {
                    println!("    {f}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "list" => {
            let start = std::time::Instant::now();
            let ctx = Context::load(opts)?;
            let p = prepare(&ctx, opts)?;
            if opts.json {
                let mut v = status_json(&ctx);
                v["graph"] = p.graph.clone().into();
                v["map"] = p.map.clone().into();
                v["notes"] = p.selection.notes.clone().into();
                v["tests"] = p.forecast_json();
                v["skipped"] = p
                    .selection
                    .skipped
                    .iter()
                    .map(|(f, why)| serde_json::json!({"file": f, "reason": why}))
                    .collect();
                v["steps"] = p
                    .steps
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "package": s.package,
                            "kind": s.kind.map_or("doc", |k| k.as_str()),
                            "target": s.target,
                            "filters": s.filters,
                            "expected": s.expected,
                            "known": s.known,
                            "reasons": s.reasons,
                            "command": s.command(&opts.cargo_args, &opts.test_args),
                        })
                    })
                    .collect();
                if debug::on() {
                    v["debug"] = debug_json(opts, &ctx, &p, start, None);
                }
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
            } else {
                print_plan(&ctx, &p, true);
            }
            if debug::on() {
                if !opts.json {
                    eprint!("{}", debug_text(&p, start));
                }
                debug::write(&debug_json(opts, &ctx, &p, start, None));
            }
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let start = std::time::Instant::now();
            let ctx = Context::load(opts)?;
            let p = prepare(&ctx, opts)?;
            let selected_secs = start.elapsed().as_secs_f64();
            print_plan(&ctx, &p, false);
            if debug::on() {
                eprint!("{}", debug_text(&p, start));
            }
            let run::Outcome { failed, times } = run::run(
                &ctx.repo.root,
                &ctx.cfg.run,
                &p.steps,
                &run::Options {
                    cargo_args: &opts.cargo_args,
                    test_args: &opts.test_args,
                    keep_going: opts.keep_going,
                    debug: debug::on(),
                },
            );
            if debug::on() {
                let sum = |f: &dyn Fn(&run::StepTime) -> f64| times.iter().map(f).sum::<f64>();
                eprintln!(
                    "\nimpact: debug: {} of {} step(s) run in {:.1} s: selection {:.1} s, build {:.1} s, tests {:.1} s, after-target {:.1} s",
                    times.len(),
                    p.steps.len(),
                    start.elapsed().as_secs_f64(),
                    selected_secs,
                    sum(&|t| t.build_secs.unwrap_or(0.0)),
                    sum(&|t| t.test_secs),
                    sum(&|t| t.after_secs),
                );
                for t in &times {
                    eprintln!("  {}", t.line());
                }
                debug::write(&debug_json(opts, &ctx, &p, start, Some(&times)));
            }
            let sum = run::Totals::of(&times);
            // Tests the map knows in targets that were not selected at all.
            let elsewhere = p.map_tests.map(|total| {
                total.saturating_sub(p.steps.iter().filter_map(|s| s.known).sum::<usize>())
            });
            eprintln!(
                "\nimpact: tests: {} run ({} passed, {} failed), {} ignored; skipped: {} in the {} target(s) that ran{}; {} of {} step(s) done in {:.0} s",
                sum.passed + sum.failed,
                sum.passed,
                sum.failed,
                sum.ignored,
                sum.skipped,
                times.len(),
                elsewhere.map_or(String::new(), |n| format!(
                    ", {n} in targets of the coverage map that were not selected"
                )),
                times.len(),
                p.steps.len(),
                start.elapsed().as_secs_f64()
            );
            if !failed.is_empty() {
                eprintln!("\nimpact: FAILED: {}", failed.join(", "));
                return Ok(ExitCode::from(1));
            }
            eprintln!("\nimpact: {} test target(s) passed", p.steps.len());
            let u = &ctx.untested;
            match &u.branch {
                _ if opts.no_mark => {}
                // The state that passed is HEAD only when nothing else is
                // in the working tree.
                _ if ctx.dirty() => {
                    eprintln!("impact: not recorded as tested: commit the changes first")
                }
                None => eprintln!("impact: not recorded as tested: HEAD is not on a branch"),
                Some(b) => {
                    ctx.repo.mark(b, &u.head)?;
                    eprintln!("impact: {} recorded as tested for {b}", short(&u.head));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "mark" => {
            let ctx = Context::load(opts)?;
            let branch = ctx
                .untested
                .branch
                .as_deref()
                .ok_or("HEAD is not on a branch")?;
            ctx.repo.mark(branch, &ctx.untested.head)?;
            println!(
                "{} recorded as tested for {branch}",
                short(&ctx.untested.head)
            );
            Ok(ExitCode::SUCCESS)
        }
        "graph" => {
            let ctx = Context::load(opts)?;
            let (_, state) = graph::ensure(
                &ctx.repo.root,
                &ctx.cfg.graph,
                &ctx.untested.head,
                ctx.dirty(),
            )?;
            println!(
                "{}: {}",
                ctx.cfg.graph.path,
                if state == graph::State::Built {
                    "built"
                } else {
                    "current"
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        "map" => match opts.sub.as_deref() {
            Some("build") => {
                let ctx = Context::load(opts)?;
                if ctx.dirty() {
                    return Err(
                        "the map is built for a commit: commit or stash the changes first".into(),
                    );
                }
                let ws = workspace::Workspace::load(&ctx.repo.root)?;
                let jobs = opts.jobs.unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map_or(2, |n| n.get() / 2)
                        .max(1)
                });
                let map = mapbuild::build(
                    &ctx.repo.root,
                    &ws,
                    &ctx.cfg,
                    &ctx.untested.head,
                    &mapbuild::Options {
                        packages: opts.packages.clone(),
                        jobs,
                    },
                )?;
                println!(
                    "{}: {} test(s) of {} target(s), {} file(s), at {}",
                    ctx.cfg.map.path,
                    map.tests.len(),
                    map.targets.len(),
                    map.files.len(),
                    short(&map.commit)
                );
                Ok(ExitCode::SUCCESS)
            }
            Some("update") => {
                let ctx = Context::load(opts)?;
                if ctx.dirty() {
                    return Err(
                        "the map is brought to a commit: commit or stash the changes first".into(),
                    );
                }
                let root = &ctx.repo.root;
                let head = &ctx.untested.head;
                let path = root.join(&ctx.cfg.map.path);
                let old = map::Map::load(&path)?.ok_or_else(|| {
                    format!("no map at {}: run `map build` first", ctx.cfg.map.path)
                })?;
                if ctx.repo.commits_since(&old.commit).is_none() {
                    return Err(format!(
                        "the map was built at {}, which is not an ancestor of HEAD: run `map build`",
                        short(&old.commit)
                    ));
                }
                let ws = workspace::Workspace::load(root)?;
                let packages: Vec<String> = if opts.workspace {
                    ws.packages.iter().map(|p| p.name.clone()).collect()
                } else {
                    opts.packages.clone()
                };
                let changed = ctx.repo.changed_since(&old.commit);
                let changes: std::collections::BTreeMap<String, Vec<map::Change>> = changed
                    .iter()
                    .filter_map(|f| Some((f.clone(), ctx.repo.changes_since(&old.commit, f)?)))
                    .collect();
                // The tests the changes can affect: what a check would run
                // for them, without the tests that always run.
                let mut cfg = ctx.cfg.clone();
                cfg.always.clear();
                let has_tests = |f: &str| {
                    std::fs::read_to_string(root.join(f)).is_ok_and(|t| has_test_attribute(&t))
                };
                let hunks = |f: &str| changes.get(f).cloned();
                let selection = select::select(&select::Inputs {
                    ws: &ws,
                    cfg: &cfg,
                    changed: &changed,
                    graph: None,
                    map: Some(&old),
                    has_tests: &has_tests,
                    changes: &hunks,
                    since_map: &changed,
                    type_users: &|_| None,
                    test_names: &|_| None,
                });
                if !selection.errors.is_empty() {
                    return Err(format!("impact.toml:\n  {}", selection.errors.join("\n  ")));
                }
                let jobs = opts.jobs.unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map_or(2, |n| n.get() / 2)
                        .max(1)
                });
                let done = mapbuild::update(
                    root,
                    &ws,
                    &ctx.cfg,
                    head,
                    &mapbuild::Since {
                        old: &old,
                        changes: &changes,
                        selection: &selection,
                    },
                    &mapbuild::Options { packages, jobs },
                )?;
                println!(
                    "{}: from {} to {}: {} changed file(s), {} test(s) of {} target(s) mapped again, {} removed; now {} test(s) of {} target(s)",
                    ctx.cfg.map.path,
                    short(&old.commit),
                    short(head),
                    changed.len(),
                    done.rerun,
                    done.targets,
                    done.removed,
                    done.map.tests.len(),
                    done.map.targets.len()
                );
                Ok(ExitCode::SUCCESS)
            }
            Some("stats") => {
                let ctx = Context::load(opts)?;
                let path = ctx.repo.root.join(&ctx.cfg.map.path);
                let map = map::Map::load(&path)?
                    .ok_or_else(|| format!("no map at {}", ctx.cfg.map.path))?;
                println!(
                    "built at {}: {} test(s) of {} target(s), {} file(s)",
                    short(&map.commit),
                    map.tests.len(),
                    map.targets.len(),
                    map.files.len()
                );
                for (file, n) in mapbuild::stats(&map).into_iter().take(40) {
                    println!("{n:>7}  {file}");
                }
                Ok(ExitCode::SUCCESS)
            }
            _ => Err(format!("map needs `build`, `update` or `stats`\n\n{USAGE}")),
        },
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    }
}

fn status_json(ctx: &Context) -> serde_json::Value {
    let u = &ctx.untested;
    let kind = match &u.start {
        git::Start::Marker(_) => "marker",
        git::Start::Base(_) => "base",
        git::Start::Given(_) => "given",
    };
    serde_json::json!({
        "branch": u.branch,
        "head": u.head,
        "since": {"kind": kind, "commit": u.start.commit()},
        "commits": u.commits,
        "files": u.files,
        "uncommitted": ctx.dirty(),
    })
}

/// The debug data for people: the phases, then the changed files by how
/// much each selected.
fn debug_text(p: &Prepared, start: std::time::Instant) -> String {
    let mut out = format!(
        "\nimpact: debug: selection took {:.2} s\n",
        start.elapsed().as_secs_f64()
    );
    for (name, secs, calls) in debug::phases() {
        out.push_str(&format!("  {secs:>8.3} s  {calls:>5} call(s)  {name}\n"));
    }
    let mut files: Vec<&select::FileEffect> = p
        .selection
        .files
        .iter()
        .filter(|f| f.tests > 0 || !f.whole.is_empty())
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse((f.whole.len(), f.tests)));
    out.push_str(&format!(
        "impact: debug: {} of {} changed file(s) selected tests (tests: filters no earlier file had added):\n",
        files.iter().filter(|f| f.file != "(always)").count(),
        p.selection.files.len().saturating_sub(1),
    ));
    for f in files.iter().take(40) {
        out.push_str(&format!(
            "  {}: {} test(s), {} whole target(s), {:.3} s\n",
            f.file,
            f.tests,
            f.whole.len(),
            f.secs
        ));
        for w in f.whole.iter().take(6) {
            out.push_str(&format!("      whole {w}\n"));
        }
        for r in f.reasons.iter().take(3) {
            out.push_str(&format!("      because {r}\n"));
        }
        if f.reasons.len() > 3 {
            out.push_str(&format!(
                "      ... and {} more reason(s)\n",
                f.reasons.len() - 3
            ));
        }
    }
    if files.len() > 40 {
        out.push_str(&format!(
            "  ... and {} more (all of them with --json or --debug-file)\n",
            files.len() - 40
        ));
    }
    out
}

/// The debug data as JSON: one record per command.
fn debug_json(
    opts: &Opts,
    ctx: &Context,
    p: &Prepared,
    start: std::time::Instant,
    times: Option<&[run::StepTime]>,
) -> serde_json::Value {
    let u = &ctx.untested;
    let mut v = serde_json::json!({
        "time": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        "command": opts.command,
        "branch": u.branch,
        "head": u.head,
        "since": u.start.commit(),
        "changed_files": u.files.len(),
        "uncommitted": ctx.dirty(),
        "map": p.map,
        "graph": p.graph,
        "secs": debug::round(start.elapsed().as_secs_f64()),
        "tests": p.forecast_json(),
        "phases": debug::phases_json(),
        "files": p.selection.files.iter().map(|f| serde_json::json!({
            "file": f.file,
            "tests": f.tests,
            "whole": f.whole,
            "reasons": f.reasons.iter().take(12).collect::<Vec<_>>(),
            "reason_count": f.reasons.len(),
            "secs": debug::round(f.secs),
        })).collect::<Vec<_>>(),
        "steps": p.steps.iter().map(|s| serde_json::json!({
            "step": s.label(),
            "whole": s.filters.is_empty(),
            "filters": s.filters.len(),
            "expected": s.expected,
            "known": s.known,
        })).collect::<Vec<_>>(),
    });
    if let Some(times) = times {
        v["run"] = times.iter().map(run::StepTime::json).collect();
        v["passed"] = (times.len() == p.steps.len() && times.iter().all(|t| t.ok)).into();
    }
    v
}

/// The plan for people, on stderr when tests follow (`full` false) so that
/// stdout carries only what `list` was asked for.
fn print_plan(ctx: &Context, p: &Prepared, full: bool) {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    line(ctx.header());
    if full {
        for c in &ctx.untested.commits {
            line(format!("  {c}"));
        }
    }
    line(format!("code graph: {}", p.graph));
    line(format!("coverage map: {}", p.map));
    for n in &p.selection.notes {
        line(format!("note: {n}"));
    }
    let packages: std::collections::BTreeSet<&str> =
        p.steps.iter().map(|s| s.package.as_str()).collect();
    if p.steps.is_empty() {
        line("nothing to run".into());
    } else {
        line(format!(
            "{} test target(s) in {} package(s):",
            p.steps.len(),
            packages.len()
        ));
        line(p.forecast());
    }
    for s in &p.steps {
        let scope = match s.filters.len() {
            0 => "all".to_owned(),
            n => format!("{n} filter(s)"),
        };
        let count = match (s.expected, s.known) {
            (Some(e), Some(k)) => format!("  about {e} of {k} test(s)"),
            _ => String::new(),
        };
        line(format!("  {:<44} {scope}{count}", s.label()));
        if full {
            for f in s.filters.iter().take(6) {
                line(format!("      only {f}"));
            }
            if s.filters.len() > 6 {
                line(format!("      ... and {} more", s.filters.len() - 6));
            }
            for r in s.reasons.iter().take(4) {
                line(format!("      because {r}"));
            }
            if s.reasons.len() > 4 {
                line(format!(
                    "      ... and {} more reason(s)",
                    s.reasons.len() - 4
                ));
            }
        }
    }
    if full && !p.selection.skipped.is_empty() {
        line(format!(
            "{} changed file(s) select nothing:",
            p.selection.skipped.len()
        ));
        for (f, why) in p.selection.skipped.iter().take(20) {
            line(format!("  {f} ({why})"));
        }
        if p.selection.skipped.len() > 20 {
            line(format!("  ... and {} more", p.selection.skipped.len() - 20));
        }
    }
    if full {
        print!("{out}");
    } else {
        eprint!("{out}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_and_passed_through_arguments_parse() {
        let o = parse(&args(
            "impact run --base dev --keep-going -- --release -- --nocapture",
        ))
        .unwrap();
        assert_eq!(o.command, "run");
        assert_eq!(o.base.as_deref(), Some("dev"));
        assert!(o.keep_going && !o.no_mark);
        assert_eq!(o.cargo_args, ["--release"]);
        assert_eq!(o.test_args, ["--nocapture"]);
        assert_eq!(parse(&args("list --json")).unwrap().command, "list");
        assert!(parse(&args("list --frob")).is_err());
        let m = parse(&args("map build -p api --package cli --jobs 3")).unwrap();
        assert_eq!(
            (m.command.as_str(), m.sub.as_deref()),
            ("map", Some("build"))
        );
        assert_eq!(m.packages, ["api", "cli"]);
        assert_eq!(m.jobs, Some(3));
        assert!(parse(&args("list build")).is_err());
        assert!(parse(&args("list --since")).is_err());
        let d = parse(&args("run --debug-file .impact/debug.jsonl --debug")).unwrap();
        assert!(d.debug);
        assert_eq!(d.debug_file.as_deref(), Some(".impact/debug.jsonl"));
    }

    #[test]
    fn test_attributes_are_recognised() {
        assert!(has_test_attribute("#[tokio::test]\nasync fn x() {}"));
        assert!(has_test_attribute(
            "#[tokio::test(flavor = \"multi_thread\")]"
        ));
        assert!(has_test_attribute("#[test]\nfn x() {}"));
        assert!(!has_test_attribute("#[cfg(test)]\nmod helpers;"));
    }
}
