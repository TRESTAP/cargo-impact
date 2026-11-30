//! `cargo impact`: run only the tests that a branch's untested commits can
//! affect. See README.md.

mod config;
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
        let untested = repo.untested(&cfg.base, opts.since.as_deref())?;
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
}

fn prepare(ctx: &Context, opts: &Opts) -> Result<Prepared, String> {
    let root = &ctx.repo.root;
    let ws = workspace::Workspace::load(root)?;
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
        match map::Map::load(&path) {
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

    let (graph, graph_status) = if opts.no_graph {
        (None, "not used (--no-graph)".to_owned())
    } else if !ctx.cfg.graph.enabled {
        (None, "not used (off in impact.toml)".to_owned())
    } else if nothing {
        (None, "not needed".to_owned())
    } else {
        match graph::ensure(root, &ctx.cfg.graph, &ctx.untested.head, ctx.dirty()) {
            Ok((g, graph::State::Current)) => (Some(g), "current".to_owned()),
            Ok((g, graph::State::Built)) => (Some(g), "built for this run".to_owned()),
            Err(e) => (None, format!("not used: {e}")),
        }
    };

    let has_tests =
        |f: &str| std::fs::read_to_string(root.join(f)).is_ok_and(|t| has_test_attribute(&t));
    // What changed in a file since the map's commit, in that commit's lines.
    let changes = |f: &str| {
        // Only what the branch did itself: places that came with merged
        // commits were tested where they were made.
        map.as_ref().and_then(|m| {
            ctx.repo
                .own_changes_since(&m.commit, ctx.untested.start.commit(), f)
        })
    };
    let since_map = map
        .as_ref()
        .map(|m| ctx.repo.changed_since(&m.commit))
        .unwrap_or_default();
    let type_users = |f: &str| {
        map.as_ref()?;
        let names = ctx
            .repo
            .changed_types_since(ctx.untested.start.commit(), f)?;
        let pkg = ws.owner(f)?;
        // In the text of the map's commit, whose line numbers the map has:
        // a use that is newer is a change of the file that uses it.
        Some(
            ctx.repo
                .lines_naming(&map.as_ref()?.commit, &pkg.dir, f, &names),
        )
    };
    let selection = select::select(&select::Inputs {
        ws: &ws,
        cfg: &ctx.cfg,
        changed: &ctx.untested.files,
        graph: graph.as_ref().map(|g| g as &dyn graph::Dependents),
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
    if !selection.errors.is_empty() {
        return Err(format!("impact.toml:\n  {}", selection.errors.join("\n  ")));
    }
    let steps = run::plan(&selection);
    Ok(Prepared {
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
            let ctx = Context::load(opts)?;
            let p = prepare(&ctx, opts)?;
            if opts.json {
                let mut v = status_json(&ctx);
                v["graph"] = p.graph.clone().into();
                v["map"] = p.map.clone().into();
                v["notes"] = p.selection.notes.clone().into();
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
                            "reasons": s.reasons,
                            "command": s.command(&opts.cargo_args, &opts.test_args),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
            } else {
                print_plan(&ctx, &p, true);
            }
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let ctx = Context::load(opts)?;
            let p = prepare(&ctx, opts)?;
            print_plan(&ctx, &p, false);
            let failed = run::run(
                &ctx.repo.root,
                &ctx.cfg.run,
                &p.steps,
                &run::Options {
                    cargo_args: &opts.cargo_args,
                    test_args: &opts.test_args,
                    keep_going: opts.keep_going,
                },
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
    }
    for s in &p.steps {
        let scope = match s.filters.len() {
            0 => "all".to_owned(),
            n => format!("{n} filter(s)"),
        };
        line(format!("  {:<44} {scope}", s.label()));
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
