//! Builds the coverage map: every test of the chosen packages runs once, in
//! a process of its own, built with `-C instrument-coverage`; the lines each
//! one executed are read from its profile with `llvm-cov`.
//!
//! The instrumented build has its own target directory (`[map] target_dir`),
//! so the ordinary build is not disturbed. Progress is saved after each test
//! target (`<map path>.partial`), and a run at the same commit continues
//! where the last one stopped.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::map::{self, FileCov, Map, VERSION};
use crate::workspace::{Kind, Package, Target, Workspace};

pub struct Options {
    /// Only these packages; empty for all.
    pub packages: Vec<String>,
    pub jobs: usize,
}

/// A source file as one test saw it: the lines that hold code and the lines
/// the test executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLines {
    pub file: String,
    pub exec: BTreeSet<u32>,
    pub hit: BTreeSet<u32>,
}

/// Whether a test passed, and the files it executed.
type Ran = Result<(bool, Vec<FileLines>), String>;

/// One mapped test, as kept in the progress file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TestRun {
    name: String,
    passed: bool,
    /// File and the lines executed, as flat ranges.
    files: Vec<(String, Vec<u32>)>,
}

#[derive(Default, Serialize, Deserialize)]
struct Partial {
    version: u32,
    commit: String,
    /// Targets finished, with their tests.
    done: BTreeMap<String, Vec<TestRun>>,
    /// File to its executable lines, as flat ranges.
    exec: BTreeMap<String, Vec<u32>>,
}

struct Tools {
    profdata: PathBuf,
    cov: PathBuf,
    /// The host's target triple.
    host: String,
}

fn output(cmd: &mut Command) -> Result<String, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    if !out.status.success() {
        return Err(format!(
            "{:?} failed: {}",
            cmd.get_program(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `llvm-profdata` and `llvm-cov` of the toolchain that compiles the tests
/// (profiles are only readable by the matching LLVM).
fn tools(root: &Path) -> Result<Tools, String> {
    let sysroot = output(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .current_dir(root),
    )?;
    let version = output(Command::new("rustc").arg("-vV").current_dir(root))?;
    let host = version
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or("rustc -vV names no host")?;
    let dir = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(host.trim())
        .join("bin");
    let t = Tools {
        profdata: dir.join("llvm-profdata"),
        cov: dir.join("llvm-cov"),
        host: host.trim().to_owned(),
    };
    if !t.profdata.is_file() || !t.cov.is_file() {
        return Err(format!(
            "llvm-profdata and llvm-cov are not in {}: run `rustup component add llvm-tools`",
            dir.display()
        ));
    }
    Ok(t)
}

/// The environment variable and value that turn coverage instrumentation on.
///
/// The host's own `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, not `RUSTFLAGS`: a build
/// script that runs cargo for another target (WebAssembly guests, for
/// example) inherits the environment, and that target has no profiler
/// runtime. Only when `RUSTFLAGS` is already set, which cargo would prefer
/// over the other variable, the flag is added to it.
pub fn coverage_flags(host: &str, rustflags: Option<String>) -> (String, String) {
    match rustflags.filter(|f| !f.trim().is_empty()) {
        Some(f) => (
            "RUSTFLAGS".to_owned(),
            format!("{} -C instrument-coverage", f.trim()),
        ),
        None => (
            format!(
                "CARGO_TARGET_{}_RUSTFLAGS",
                host.to_uppercase().replace(['-', '.'], "_")
            ),
            "-C instrument-coverage".to_owned(),
        ),
    }
}

/// The test executable of a target and the other executables its build made
/// (binaries the tests start), from cargo's JSON messages.
pub fn parse_artifacts(messages: &str, kind: Kind, name: &str) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut exe = None;
    let mut others = Vec::new();
    for line in messages.lines() {
        let Ok(m) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if m["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(path) = m["executable"].as_str() else {
            continue;
        };
        let kinds: Vec<&str> = m["target"]["kind"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .collect();
        let is_test = m["profile"]["test"].as_bool() == Some(true);
        let same_kind = match kind {
            Kind::Test => kinds.contains(&"test"),
            Kind::Bin => kinds.contains(&"bin"),
            Kind::Lib => !kinds.contains(&"test") && !kinds.contains(&"bin"),
        };
        if is_test && same_kind && m["target"]["name"] == name {
            exe = Some(PathBuf::from(path));
        } else if !is_test {
            others.push(PathBuf::from(path));
        }
    }
    (exe, others)
}

/// Test names from `<test binary> --list --format terse`.
pub fn parse_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .map(str::to_owned)
        .collect()
}

/// The files of an `llvm-cov export -format=lcov` report that have at least
/// one executed line. A line reported more than once (generic code has one
/// record per instance) is executed if any record says so.
pub fn parse_lcov(text: &str) -> Vec<FileLines> {
    let mut out: Vec<FileLines> = Vec::new();
    let mut current: Option<FileLines> = None;
    for line in text.lines() {
        if let Some(file) = line.strip_prefix("SF:") {
            current = Some(FileLines {
                file: file.to_owned(),
                exec: BTreeSet::new(),
                hit: BTreeSet::new(),
            });
        } else if let Some(da) = line.strip_prefix("DA:") {
            let mut parts = da.split(',');
            if let (Some(f), Some(Ok(n)), Some(count)) = (
                current.as_mut(),
                parts.next().map(str::parse::<u32>),
                parts.next(),
            ) {
                f.exec.insert(n);
                if count.trim() != "0" {
                    f.hit.insert(n);
                }
            }
        } else if line == "end_of_record"
            && let Some(f) = current.take()
            && !f.hit.is_empty()
        {
            out.push(f);
        }
    }
    out
}

struct Ctx<'a> {
    root: &'a Path,
    cfg: &'a Config,
    tools: Tools,
    target_dir: PathBuf,
    work: PathBuf,
    jobs: usize,
}

impl Ctx<'_> {
    /// Where instrumented processes that are not a mapped test (build
    /// scripts, listing the tests) write their profile: without this they
    /// leave `default_*.profraw` files among the sources.
    fn discard(&self) -> PathBuf {
        self.work.join("discard").join("%p-%m.profraw")
    }

    /// Builds the target's test executable with coverage instrumentation.
    fn compile(&self, pkg: &Package, t: &Target) -> Result<(PathBuf, Vec<PathBuf>), String> {
        let mut argv = self.cfg.run.wrapper.clone();
        argv.extend(["cargo", "test", "-p", &pkg.name].map(str::to_owned));
        match t.kind {
            Kind::Lib => argv.push("--lib".into()),
            Kind::Bin => argv.extend(["--bin".to_owned(), t.name.clone()]),
            Kind::Test => argv.extend(["--test".to_owned(), t.name.clone()]),
        }
        argv.extend(["--no-run", "--message-format=json"].map(str::to_owned));
        let (flags_var, flags) = coverage_flags(&self.tools.host, std::env::var("RUSTFLAGS").ok());
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(self.root)
            .env(flags_var, flags)
            .env("CARGO_TARGET_DIR", &self.target_dir)
            .env("CARGO_BUILD_BUILD_DIR", self.target_dir.join("build"))
            .env("LLVM_PROFILE_FILE", self.discard())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| format!("{}: {e}", argv[0]))?;
        if !out.status.success() {
            return Err(format!("`{}` failed", argv.join(" ")));
        }
        let (exe, others) = parse_artifacts(&String::from_utf8_lossy(&out.stdout), t.kind, &t.name);
        let exe = exe.ok_or_else(|| format!("`{}` built no test executable", argv.join(" ")))?;
        Ok((exe, others))
    }

    /// Runs one test alone and returns whether it passed and the lines of
    /// the repository's files it executed.
    fn one(&self, exe: &Path, others: &[PathBuf], cwd: &Path, name: &str, dir: &Path) -> Ran {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        // %p and %m: one file per process and binary, so a binary the test
        // starts (which inherits the variable) does not overwrite it.
        let mut child = Command::new(exe)
            .args(["--exact", name])
            .current_dir(cwd)
            .env("LLVM_PROFILE_FILE", dir.join("%p-%m.profraw"))
            .env("CARGO_MANIFEST_DIR", cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{}: {e}", exe.display()))?;
        let deadline = Instant::now() + Duration::from_secs(self.cfg.map.test_timeout_secs);
        let passed = loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => break status.success(),
                None if Instant::now() > deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let raw: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "profraw"))
            .collect();
        if raw.is_empty() {
            return Ok((passed, Vec::new()));
        }
        let profdata = dir.join("test.profdata");
        output(
            Command::new(&self.tools.profdata)
                .args(["merge", "-sparse", "-o"])
                .arg(&profdata)
                .args(&raw),
        )?;
        let mut cov = Command::new(&self.tools.cov);
        cov.args(["export", "-format=lcov", "--instr-profile"])
            .arg(&profdata)
            .arg(exe);
        for o in others {
            cov.arg("-object").arg(o);
        }
        // Only the repository's own sources: not the dependencies'.
        cov.arg(self.root);
        let out = cov.output().map_err(|e| format!("llvm-cov: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "llvm-cov export: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let files = parse_lcov(&String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .filter_map(|mut f| {
                f.file = self.relative(&f.file)?;
                Some(f)
            })
            .collect();
        let _ = std::fs::remove_dir_all(dir);
        Ok((passed, files))
    }

    /// A path of the repository's own sources, relative to its root.
    fn relative(&self, file: &str) -> Option<String> {
        let p = Path::new(file);
        if p.starts_with(&self.target_dir) {
            return None;
        }
        let rel = p.strip_prefix(self.root).ok()?;
        Some(rel.to_string_lossy().replace('\\', "/"))
    }

    /// Every test of one target, `jobs` at a time. The executable lines of
    /// the files they ran are added to `exec`.
    fn target(
        &self,
        pkg: &Package,
        t: &Target,
        exec: &mut BTreeMap<String, BTreeSet<u32>>,
        only: Option<&[String]>,
    ) -> Result<Vec<TestRun>, String> {
        let (exe, others) = self.compile(pkg, t)?;
        let cwd = self.root.join(&pkg.dir);
        let mut names = parse_list(&output(
            Command::new(&exe)
                .args(["--list", "--format", "terse"])
                .current_dir(&cwd)
                .env("LLVM_PROFILE_FILE", self.discard()),
        )?);
        if let Some(filters) = only {
            names.retain(|n| matches(n, filters));
        }
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<Ran>>> = Mutex::new(vec![None; names.len()]);
        std::thread::scope(|s| {
            for worker in 0..self.jobs.max(1).min(names.len().max(1)) {
                let (next, results, names, exe, others, cwd) =
                    (&next, &results, &names, &exe, &others, &cwd);
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(name) = names.get(i) else { break };
                        let dir = self.work.join(format!("w{worker}"));
                        let r = self.one(exe, others, cwd, name, &dir);
                        results.lock().unwrap()[i] = Some(r);
                    }
                });
            }
        });
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for (name, r) in names.into_iter().zip(results.into_inner().unwrap()) {
            let (passed, files) = r.expect("every test ran")?;
            if !passed {
                failed.push(name.clone());
            }
            let mut ran = Vec::new();
            for f in files {
                exec.entry(f.file.clone()).or_default().extend(&f.exec);
                ran.push((f.file, map::ranges(&f.hit)));
            }
            out.push(TestRun {
                name,
                passed,
                files: ran,
            });
        }
        if !failed.is_empty() {
            // What a failing test executed still counts, but it is not
            // everything it would have executed: the map marks the test.
            eprintln!(
                "impact: {} test(s) of {} {} did not pass while mapped: {}",
                failed.len(),
                pkg.name,
                t.name,
                failed
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let _ = std::fs::remove_dir_all(self.work.join("discard"));
        // The executable is not needed again; a large suite has hundreds.
        let _ = std::fs::remove_file(&exe);
        Ok(out)
    }
}

/// Builds the map at `head`. With `opts.packages`, only those packages'
/// targets are in it (the selection treats the others as unknown).
pub fn build(
    root: &Path,
    ws: &Workspace,
    cfg: &Config,
    head: &str,
    opts: &Options,
) -> Result<Map, String> {
    for p in &opts.packages {
        if ws.package(p).is_none() {
            return Err(format!("no package `{p}` in the workspace"));
        }
    }
    let root = &root.canonicalize().map_err(|e| e.to_string())?;
    let map_path = root.join(&cfg.map.path);
    let partial_path = PathBuf::from(format!("{}.partial", map_path.display()));
    let target_dir = root.join(&cfg.map.target_dir);
    let ctx = Ctx {
        root,
        cfg,
        tools: tools(root)?,
        work: target_dir.join("impact-work"),
        target_dir,
        jobs: opts.jobs,
    };
    let mut partial: Partial = std::fs::read(&partial_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|p: &Partial| p.commit == head && p.version == VERSION)
        .unwrap_or_default();
    partial.commit = head.to_owned();
    partial.version = VERSION;
    if !partial.done.is_empty() {
        eprintln!(
            "impact: continuing: {} target(s) already mapped at this commit",
            partial.done.len()
        );
    }
    let mut exec: BTreeMap<String, BTreeSet<u32>> = partial
        .exec
        .iter()
        .map(|(f, r)| (f.clone(), map::lines(r).collect()))
        .collect();

    let todo: Vec<(&Package, &Target)> = ws
        .packages
        .iter()
        .filter(|p| opts.packages.is_empty() || opts.packages.contains(&p.name))
        .flat_map(|p| p.targets.iter().map(move |t| (p, t)))
        .collect();
    if let Some(dir) = map_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let started = Instant::now();
    for (i, (pkg, t)) in todo.iter().enumerate() {
        let id = Map::target_id(&pkg.name, t.kind, &t.name);
        if partial.done.contains_key(&id) {
            continue;
        }
        eprintln!("\n==> [{}/{}] mapping {id}", i + 1, todo.len());
        let at = Instant::now();
        let tests = ctx.target(pkg, t, &mut exec, None)?;
        eprintln!(
            "impact: {id}: {} test(s) in {:.0?} (total {:.0?})",
            tests.len(),
            at.elapsed(),
            started.elapsed()
        );
        partial.done.insert(id, tests);
        partial.exec = exec
            .iter()
            .map(|(f, l)| (f.clone(), map::ranges(l)))
            .collect();
        let bytes = serde_json::to_vec(&partial).map_err(|e| e.to_string())?;
        std::fs::write(&partial_path, bytes)
            .map_err(|e| format!("{}: {e}", partial_path.display()))?;
    }

    let wanted: BTreeSet<String> = todo
        .iter()
        .map(|(p, t)| Map::target_id(&p.name, t.kind, &t.name))
        .collect();
    let map = assemble(head, &partial, &wanted, &exec);
    let bytes = serde_json::to_vec(&map).map_err(|e| e.to_string())?;
    std::fs::write(&map_path, bytes).map_err(|e| format!("{}: {e}", map_path.display()))?;
    let _ = std::fs::remove_file(&partial_path);
    Ok(map)
}

/// Whether a test name matches one of the filters, as `cargo test` matches:
/// by substring.
fn matches(name: &str, filters: &[String]) -> bool {
    filters.iter().any(|f| name.contains(f.as_str()))
}

/// A map taken apart again: its tests by target, and the executable lines.
fn disassemble(
    map: &Map,
) -> (
    BTreeMap<String, Vec<TestRun>>,
    BTreeMap<String, BTreeSet<u32>>,
) {
    let mut runs: Vec<Option<(String, TestRun)>> = map
        .tests
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let t = map::TestId::parse(id)?;
            let target = Map::target_id(t.package, t.kind, t.target);
            let run = TestRun {
                name: t.test.to_owned(),
                passed: !map.failed.contains(&(i as u32)),
                files: Vec::new(),
            };
            Some((target, run))
        })
        .collect();
    let mut exec = BTreeMap::new();
    for (file, cov) in &map.files {
        exec.insert(file.clone(), map::lines(&cov.exec).collect());
        for (index, hit) in &cov.tests {
            if let Some(Some((_, run))) = runs.get_mut(*index as usize) {
                run.files.push((file.clone(), hit.clone()));
            }
        }
    }
    let mut done: BTreeMap<String, Vec<TestRun>> = map
        .targets
        .iter()
        .map(|t| (t.clone(), Vec::new()))
        .collect();
    for (target, run) in runs.into_iter().flatten() {
        done.entry(target).or_default().push(run);
    }
    (done, exec)
}

/// What an update starts from.
#[derive(Clone, Copy)]
pub struct Since<'a> {
    pub old: &'a Map,
    pub changes: &'a BTreeMap<String, Vec<map::Change>>,
    pub selection: &'a crate::select::Selection,
}

/// What `update` did.
pub struct Updated {
    pub map: Map,
    /// Test targets compiled and listed again.
    pub targets: usize,
    /// Tests run again or for the first time.
    pub rerun: usize,
    /// Tests that are in the map no longer.
    pub removed: usize,
}

/// The part of an update that needs no build: line numbers of `done` and
/// `exec` moved from the old text of each changed file to its new text, and
/// targets that are gone dropped.
fn carry_over(
    done: &mut BTreeMap<String, Vec<TestRun>>,
    exec: &mut BTreeMap<String, BTreeSet<u32>>,
    changes: &BTreeMap<String, Vec<map::Change>>,
    exists: &dyn Fn(&str) -> bool,
) {
    done.retain(|id, _| exists(id));
    for run in done.values_mut().flatten() {
        for (file, hit) in &mut run.files {
            if let Some(c) = changes.get(file) {
                *hit = map::translate(hit, c);
            }
        }
        run.files.retain(|(_, hit)| !hit.is_empty());
    }
    for (file, c) in changes {
        if let Some(lines) = exec.get_mut(file) {
            let moved = map::translate(&map::ranges(lines), c);
            *lines = map::lines(&moved).collect();
        }
    }
    exec.retain(|_, lines| !lines.is_empty());
}

/// Puts the fresh runs of one target in the place of the old ones: with
/// `only`, of the tests whose names match; otherwise of all. A test that
/// matched and did not run again is gone from the target. Returns how many
/// were removed without a replacement.
fn replace(list: &mut Vec<TestRun>, fresh: Vec<TestRun>, only: Option<&[String]>) -> usize {
    let replaced = |t: &TestRun| only.is_none_or(|f| matches(&t.name, f));
    let removed = list
        .iter()
        .filter(|t| replaced(t) && !fresh.iter().any(|f| f.name == t.name))
        .count();
    list.retain(|t| !replaced(t));
    list.extend(fresh);
    list.sort_by(|a, b| a.name.cmp(&b.name));
    removed
}

/// Brings the map at `[map] path` from its commit to `head`: the tests the
/// changes since then can affect (the same selection a check makes, with the
/// old map) run again, tests of changed test code are listed again so new
/// ones are added and deleted ones removed, and every other test keeps its
/// record with the line numbers moved to the new text.
///
/// `from.changes` are the hunks of the files that differ between the map's
/// commit and `head`, `from.selection` what `select` picks for those files
/// with the old map and nothing forced.
pub fn update(
    root: &Path,
    ws: &Workspace,
    cfg: &Config,
    head: &str,
    from: &Since<'_>,
    opts: &Options,
) -> Result<Updated, String> {
    let Since {
        old,
        changes,
        selection,
    } = *from;
    let root = &root.canonicalize().map_err(|e| e.to_string())?;
    let map_path = root.join(&cfg.map.path);
    let target_dir = root.join(&cfg.map.target_dir);
    let ctx = Ctx {
        root,
        cfg,
        tools: tools(root)?,
        work: target_dir.join("impact-work"),
        target_dir,
        jobs: opts.jobs,
    };
    let (mut done, mut exec) = disassemble(old);
    let exists = |id: &str| {
        ws.packages.iter().any(|p| {
            p.targets
                .iter()
                .any(|t| Map::target_id(&p.name, t.kind, &t.name) == id)
        })
    };
    let before: usize = done.values().map(Vec::len).sum();
    carry_over(&mut done, &mut exec, changes, &exists);
    let after_carry: usize = done.values().map(Vec::len).sum();

    // The map keeps its scope: the packages it has targets of, and those
    // asked for.
    let covered: BTreeSet<&str> = old
        .targets
        .iter()
        .filter_map(|t| t.split('/').next())
        .chain(opts.packages.iter().map(String::as_str))
        .collect();
    // First the tests the changes can affect; then, in full, every target
    // of a covered package that the map does not have yet (a new target, a
    // package asked for with `-p` or `--workspace`).
    struct Item<'a> {
        pkg: &'a Package,
        target: &'a Target,
        only: Option<Vec<String>>,
    }
    let mut affected: Vec<Item<'_>> = Vec::new();
    for ((pkg_name, kind, name), entry) in &selection.targets {
        if !covered.contains(pkg_name.as_str()) {
            continue;
        }
        let Some(pkg) = ws.package(pkg_name) else {
            continue;
        };
        let Some(target) = pkg
            .targets
            .iter()
            .find(|t| t.kind == *kind && t.name == *name)
        else {
            continue;
        };
        let only = (!entry.all).then(|| entry.filters.iter().cloned().collect());
        affected.push(Item { pkg, target, only });
    }
    let mut missing: Vec<Item<'_>> = Vec::new();
    for pkg in ws
        .packages
        .iter()
        .filter(|p| covered.contains(p.name.as_str()))
    {
        for target in &pkg.targets {
            let id = Map::target_id(&pkg.name, target.kind, &target.name);
            let whole = affected
                .iter()
                .any(|i| i.only.is_none() && std::ptr::eq(i.target, target));
            if !old.targets.contains(&id) && !whole {
                missing.push(Item {
                    pkg,
                    target,
                    only: None,
                });
            }
        }
    }

    let save = |done: &BTreeMap<String, Vec<TestRun>>,
                exec: &BTreeMap<String, BTreeSet<u32>>|
     -> Result<Map, String> {
        let wanted: BTreeSet<String> = done.keys().cloned().collect();
        let partial = Partial {
            version: VERSION,
            commit: head.to_owned(),
            done: done.clone(),
            exec: BTreeMap::new(),
        };
        let map = assemble(head, &partial, &wanted, exec);
        let bytes = serde_json::to_vec(&map).map_err(|e| e.to_string())?;
        let tmp = PathBuf::from(format!("{}.new", map_path.display()));
        std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &map_path).map_err(|e| format!("{}: {e}", map_path.display()))?;
        Ok(map)
    };

    let started = Instant::now();
    let total = affected.len() + missing.len();
    let (mut rerun, mut removed) = (0, before - after_carry);
    for (i, item) in affected.iter().enumerate() {
        let id = Map::target_id(&item.pkg.name, item.target.kind, &item.target.name);
        eprintln!(
            "\n==> [{}/{total}] mapping {id} ({})",
            i + 1,
            item.only
                .as_ref()
                .map_or("all its tests".to_owned(), |f| format!(
                    "{} filter(s)",
                    f.len()
                ))
        );
        let fresh = ctx.target(item.pkg, item.target, &mut exec, item.only.as_deref())?;
        rerun += fresh.len();
        removed += replace(done.entry(id).or_default(), fresh, item.only.as_deref());
    }
    // From here the map is true for `head`: it is saved now and after every
    // further target, so a run that stops loses only the target it was on.
    let mut map = save(&done, &exec)?;
    let mut skipped = 0;
    for (i, item) in missing.iter().enumerate() {
        let id = Map::target_id(&item.pkg.name, item.target.kind, &item.target.name);
        eprintln!(
            "\n==> [{}/{total}] mapping {id} (not in the map yet)",
            affected.len() + i + 1
        );
        // A target that cannot be built or listed stays outside the map,
        // where it runs whole with its package.
        match ctx.target(item.pkg, item.target, &mut exec, None) {
            Ok(fresh) => {
                rerun += fresh.len();
                done.insert(id, fresh);
                map = save(&done, &exec)?;
            }
            Err(e) => {
                skipped += 1;
                eprintln!("impact: {id} is left out of the map: {e}");
            }
        }
    }
    eprintln!(
        "impact: {rerun} test(s) of {} target(s) mapped in {:.0?}{}",
        total - skipped,
        started.elapsed(),
        if skipped > 0 {
            format!("; {skipped} target(s) left out")
        } else {
            String::new()
        }
    );
    Ok(Updated {
        map,
        targets: total - skipped,
        rerun,
        removed,
    })
}

/// The map of the finished targets among `wanted`.
fn assemble(
    head: &str,
    partial: &Partial,
    wanted: &BTreeSet<String>,
    exec: &BTreeMap<String, BTreeSet<u32>>,
) -> Map {
    let mut map = Map {
        version: VERSION,
        commit: head.to_owned(),
        ..Map::default()
    };
    for (id, tests) in partial.done.iter().filter(|(id, _)| wanted.contains(*id)) {
        map.targets.push(id.clone());
        for t in tests {
            let index = map.tests.len() as u32;
            map.tests.push(format!("{id}::{}", t.name));
            if !t.passed {
                map.failed.push(index);
            }
            for (file, hit) in &t.files {
                map.files
                    .entry(file.clone())
                    .or_default()
                    .tests
                    .push((index, hit.clone()));
            }
        }
    }
    for (file, cov) in &mut map.files {
        if let Some(lines) = exec.get(file) {
            cov.exec = map::ranges(lines);
        }
    }
    map
}

/// How many tests each file selects when the changed lines cannot narrow it,
/// largest first.
pub fn stats(map: &Map) -> Vec<(String, usize)> {
    let mut v: Vec<(String, usize)> = map
        .files
        .iter()
        .map(|(f, c): (&String, &FileCov)| (f.clone(), c.tests.len()))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_executable_and_started_binaries_are_told_apart() {
        let msgs = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"api"},"profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"cli"},"profile":{"test":false},"executable":"/t/debug/cli"}
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"cli"},"profile":{"test":true},"executable":"/t/debug/deps/cli-1"}
{"reason":"compiler-artifact","target":{"kind":["test"],"name":"flow"},"profile":{"test":true},"executable":"/t/debug/deps/flow-2"}
{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"api"},"profile":{"test":true},"executable":"/t/debug/deps/api-3"}
{"reason":"build-finished","success":true}
not json"#;
        let (exe, others) = parse_artifacts(msgs, Kind::Test, "flow");
        assert_eq!(exe.unwrap(), Path::new("/t/debug/deps/flow-2"));
        assert_eq!(others, [Path::new("/t/debug/cli")]);
        assert_eq!(
            parse_artifacts(msgs, Kind::Bin, "cli").0.unwrap(),
            Path::new("/t/debug/deps/cli-1")
        );
        assert_eq!(
            parse_artifacts(msgs, Kind::Lib, "api").0.unwrap(),
            Path::new("/t/debug/deps/api-3")
        );
        assert!(parse_artifacts(msgs, Kind::Test, "other").0.is_none());
    }

    #[test]
    fn coverage_is_turned_on_for_the_host_target_only() {
        assert_eq!(
            coverage_flags("x86_64-unknown-linux-gnu", None),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
                "-C instrument-coverage".to_owned()
            )
        );
        assert_eq!(
            coverage_flags("x", Some("  ".into())).0,
            "CARGO_TARGET_X_RUSTFLAGS"
        );
        assert_eq!(
            coverage_flags("x", Some("-D warnings".into())),
            (
                "RUSTFLAGS".to_owned(),
                "-D warnings -C instrument-coverage".to_owned()
            )
        );
    }

    #[test]
    fn test_names_come_from_the_terse_list() {
        let text = "a::tests::x: test\nplain: test\nsome_bench: benchmark\n\n";
        assert_eq!(parse_list(text), ["a::tests::x", "plain"]);
    }

    #[test]
    fn lcov_gives_executable_and_executed_lines_of_files_that_ran() {
        let text = "SF:/r/src/a.rs\nFN:3,_name\nFNDA:1,_name\nDA:3,1\nDA:4,0\nDA:5,12\nDA:4,2\nLF:3\nLH:2\nend_of_record\n\
                    SF:/r/src/b.rs\nDA:1,0\nDA:2,0\nend_of_record\n";
        let files = parse_lcov(text);
        assert_eq!(files.len(), 1, "a file nothing executed is left out");
        assert_eq!(files[0].file, "/r/src/a.rs");
        assert_eq!(files[0].exec.iter().copied().collect::<Vec<_>>(), [3, 4, 5]);
        // Line 4 has two records (two instances of generic code): one ran.
        assert_eq!(files[0].hit.iter().copied().collect::<Vec<_>>(), [3, 4, 5]);
    }

    #[test]
    fn an_update_carries_records_over_and_replaces_what_ran_again() {
        let run = |name: &str, files: &[(&str, &[u32])]| TestRun {
            name: name.into(),
            passed: true,
            files: files
                .iter()
                .map(|(f, r)| ((*f).to_owned(), r.to_vec()))
                .collect(),
        };
        let partial = Partial {
            version: VERSION,
            commit: "c".into(),
            done: [
                (
                    "a/test/t".to_owned(),
                    vec![
                        run("m::x", &[("a/src/lib.rs", &[1, 3])]),
                        run("m::y", &[("a/src/lib.rs", &[7, 8])]),
                        run("n::z", &[("a/src/gone.rs", &[1, 2])]),
                    ],
                ),
                (
                    "a/test/old".to_owned(),
                    vec![run("w", &[("a/src/lib.rs", &[1, 1])])],
                ),
            ]
            .into(),
            exec: BTreeMap::new(),
        };
        let exec: BTreeMap<String, BTreeSet<u32>> = [
            ("a/src/lib.rs".to_owned(), (1..=8).collect()),
            ("a/src/gone.rs".to_owned(), [1, 2].into()),
        ]
        .into();
        let map = assemble(
            "c",
            &partial,
            &partial.done.keys().cloned().collect(),
            &exec,
        );

        // Taken apart, it is what it was made from.
        let (mut done, mut exec) = disassemble(&map);
        assert_eq!(done["a/test/t"].len(), 3);
        assert_eq!(
            done["a/test/t"][1].files,
            [("a/src/lib.rs".to_owned(), vec![7, 8])]
        );

        // Two lines inserted after line 4 of lib.rs; gone.rs deleted; the
        // target `old` removed from the workspace.
        let c = |start, count, new_count| map::Change {
            start,
            count,
            new_count,
            doc: false,
            trivial: false,
            declares: false,
            new_fn: false,
        };
        let changes: BTreeMap<String, Vec<map::Change>> = [
            ("a/src/lib.rs".to_owned(), vec![c(4, 0, 2)]),
            ("a/src/gone.rs".to_owned(), vec![c(1, 2, 0)]),
        ]
        .into();
        carry_over(&mut done, &mut exec, &changes, &|id| id != "a/test/old");
        assert!(!done.contains_key("a/test/old"));
        assert_eq!(
            done["a/test/t"][0].files,
            [("a/src/lib.rs".to_owned(), vec![1, 3])]
        );
        assert_eq!(
            done["a/test/t"][1].files,
            [("a/src/lib.rs".to_owned(), vec![9, 10])]
        );
        assert!(
            done["a/test/t"][2].files.is_empty(),
            "the deleted file is gone from the record"
        );
        assert_eq!(map::ranges(&exec["a/src/lib.rs"]), [1, 4, 7, 10]);
        assert!(!exec.contains_key("a/src/gone.rs"));

        // Module `m` ran again: x changed, y was deleted, a new test v came.
        let list = done.get_mut("a/test/t").unwrap();
        let fresh = vec![
            run("m::x", &[("a/src/lib.rs", &[5, 6])]),
            run("m::v", &[("a/src/lib.rs", &[2, 2])]),
        ];
        let removed = replace(list, fresh, Some(&["m::".to_owned()]));
        assert_eq!(removed, 1);
        assert_eq!(
            list.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["m::v", "m::x", "n::z"]
        );
        assert_eq!(list[1].files, [("a/src/lib.rs".to_owned(), vec![5, 6])]);
        // A whole target: everything is replaced.
        assert_eq!(replace(list, vec![run("only", &[])], None), 3);
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn the_map_is_assembled_from_the_wanted_targets_and_marks_failed_tests() {
        let run = |name: &str, passed: bool, files: &[(&str, &[u32])]| TestRun {
            name: name.into(),
            passed,
            files: files
                .iter()
                .map(|(f, r)| ((*f).to_owned(), r.to_vec()))
                .collect(),
        };
        let partial = Partial {
            version: VERSION,
            commit: "c".into(),
            done: [
                (
                    "a/test/t".to_owned(),
                    vec![
                        run("x", true, &[("a/src/lib.rs", &[1, 3])]),
                        run("y", false, &[("a/src/lib.rs", &[7, 7])]),
                    ],
                ),
                (
                    "b/lib/b".to_owned(),
                    vec![run("z", true, &[("b/src/lib.rs", &[1, 1])])],
                ),
            ]
            .into(),
            exec: BTreeMap::new(),
        };
        let exec: BTreeMap<String, BTreeSet<u32>> =
            [("a/src/lib.rs".to_owned(), [1, 2, 3, 7, 8].into())].into();
        let map = assemble("c", &partial, &["a/test/t".to_owned()].into(), &exec);
        assert_eq!(map.targets, ["a/test/t"]);
        assert_eq!(map.tests, ["a/test/t::x", "a/test/t::y"]);
        assert_eq!(map.failed, [1]);
        let cov = &map.files["a/src/lib.rs"];
        assert_eq!(cov.exec, [1, 3, 7, 8]);
        assert_eq!(cov.tests, [(0, vec![1, 3]), (1, vec![7, 7])]);
        assert!(!map.files.contains_key("b/src/lib.rs"));
        assert_eq!(stats(&map), [("a/src/lib.rs".to_owned(), 2)]);
    }
}
