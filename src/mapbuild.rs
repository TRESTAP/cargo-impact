//! Builds the coverage map: every test of the chosen packages runs once, in
//! a process of its own, built with `-C instrument-coverage`; the files each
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
use crate::map::{Map, VERSION};
use crate::workspace::{Kind, Package, Target, Workspace};

pub struct Options {
    /// Only these packages; empty for all.
    pub packages: Vec<String>,
    pub jobs: usize,
}

/// Whether a test passed and the files it executed.
type Ran = Result<(bool, Vec<String>), String>;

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

/// The files with executed code, from `llvm-cov export --summary-only`.
pub fn parse_covered(json: &[u8]) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Export {
        data: Vec<Data>,
    }
    #[derive(Deserialize)]
    struct Data {
        files: Vec<File>,
    }
    #[derive(Deserialize)]
    struct File {
        filename: String,
        summary: Summary,
    }
    #[derive(Deserialize)]
    struct Summary {
        regions: Count,
    }
    #[derive(Deserialize)]
    struct Count {
        covered: u64,
    }
    let e: Export = serde_json::from_slice(json).map_err(|e| format!("llvm-cov export: {e}"))?;
    Ok(e.data
        .into_iter()
        .flat_map(|d| d.files)
        .filter(|f| f.summary.regions.covered > 0)
        .map(|f| f.filename)
        .collect())
}

#[derive(Default, Serialize, Deserialize)]
struct Partial {
    commit: String,
    /// Targets finished, with their tests and what each executed.
    done: BTreeMap<String, Vec<(String, Vec<String>)>>,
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

    /// Runs one test alone and returns whether it passed and the files of
    /// the repository it executed.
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
        cov.args(["export", "--summary-only", "--instr-profile"])
            .arg(&profdata)
            .arg(exe);
        for o in others {
            cov.arg("-object").arg(o);
        }
        let out = cov.output().map_err(|e| format!("llvm-cov: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "llvm-cov export: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let files = parse_covered(&out.stdout)?
            .into_iter()
            .filter_map(|f| self.relative(&f))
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

    /// Every test of one target, `jobs` at a time.
    fn target(&self, pkg: &Package, t: &Target) -> Result<Vec<(String, Vec<String>)>, String> {
        let (exe, others) = self.compile(pkg, t)?;
        let cwd = self.root.join(&pkg.dir);
        let names = parse_list(&output(
            Command::new(&exe)
                .args(["--list", "--format", "terse"])
                .current_dir(&cwd)
                .env("LLVM_PROFILE_FILE", self.discard()),
        )?);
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
            out.push((name, files));
        }
        if !failed.is_empty() {
            // What a failing test executed still counts: it is the better
            // guess, and the map must not lose the test.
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
        .filter(|p: &Partial| p.commit == head)
        .unwrap_or_default();
    partial.commit = head.to_owned();
    if !partial.done.is_empty() {
        eprintln!(
            "impact: continuing: {} target(s) already mapped at this commit",
            partial.done.len()
        );
    }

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
        let tests = ctx.target(pkg, t)?;
        eprintln!(
            "impact: {id}: {} test(s) in {:.0?} (total {:.0?})",
            tests.len(),
            at.elapsed(),
            started.elapsed()
        );
        partial.done.insert(id, tests);
        let bytes = serde_json::to_vec(&partial).map_err(|e| e.to_string())?;
        std::fs::write(&partial_path, bytes)
            .map_err(|e| format!("{}: {e}", partial_path.display()))?;
    }

    let wanted: BTreeSet<String> = todo
        .iter()
        .map(|(p, t)| Map::target_id(&p.name, t.kind, &t.name))
        .collect();
    let mut map = Map {
        version: VERSION,
        commit: head.to_owned(),
        ..Map::default()
    };
    for (id, tests) in partial.done.iter().filter(|(id, _)| wanted.contains(*id)) {
        map.targets.push(id.clone());
        for (name, files) in tests {
            let index = map.tests.len() as u32;
            map.tests.push(format!("{id}::{name}"));
            for f in files {
                map.files.entry(f.clone()).or_default().push(index);
            }
        }
    }
    let bytes = serde_json::to_vec(&map).map_err(|e| e.to_string())?;
    std::fs::write(&map_path, bytes).map_err(|e| format!("{}: {e}", map_path.display()))?;
    let _ = std::fs::remove_file(&partial_path);
    Ok(map)
}

/// How many tests each file selects, largest first: a file that most tests
/// execute narrows nothing.
pub fn stats(map: &Map) -> Vec<(String, usize)> {
    let mut v: Vec<(String, usize)> = map
        .files
        .iter()
        .map(|(f, t)| (f.clone(), t.len()))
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
    fn only_files_with_an_executed_region_are_covered() {
        let json = br#"{"data":[{"files":[
            {"filename":"/r/src/a.rs","summary":{"regions":{"count":4,"covered":2},"lines":{"covered":3}}},
            {"filename":"/r/src/b.rs","summary":{"regions":{"count":4,"covered":0}}}],"totals":{}}],"type":"llvm.coverage.json.export","version":"2.0.1"}"#;
        assert_eq!(parse_covered(json).unwrap(), ["/r/src/a.rs"]);
        assert!(parse_covered(b"{}").is_err());
    }

    #[test]
    fn stats_put_the_files_most_tests_run_first() {
        let map = Map {
            files: [
                ("a.rs".to_owned(), vec![0]),
                ("b.rs".to_owned(), vec![0, 1, 2]),
                ("c.rs".to_owned(), vec![1]),
            ]
            .into(),
            ..Map::default()
        };
        assert_eq!(stats(&map)[0], ("b.rs".to_owned(), 3));
        assert_eq!(stats(&map)[1].0, "a.rs");
    }
}
