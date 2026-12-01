//! The selection as `cargo test` commands, one test target at a time.

use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::config;
use crate::map::{Map, TestId};
use crate::select::Selection;
use crate::workspace::Kind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub package: String,
    /// `None` for the package's doc tests.
    pub kind: Option<Kind>,
    pub target: String,
    /// Empty: the whole target.
    pub filters: Vec<String>,
    pub reasons: Vec<String>,
    /// How many tests of this target the coverage map knows; `None` when
    /// the map does not have the target (doc tests are never in it).
    pub known: Option<usize>,
    /// Of those, how many the filters select (all, without filters), and
    /// one for each filter that matches none: a test newer than the map.
    pub expected: Option<usize>,
}

impl Step {
    /// What is about to run, for the log.
    pub fn forecast(&self) -> String {
        match (self.expected, self.known) {
            (Some(e), Some(k)) => format!(
                "about {e} of {k} test(s) to run, {} skipped",
                k.saturating_sub(e)
            ),
            _ if self.kind.is_none() => {
                "doc tests: how many is known only when they have run".to_owned()
            }
            _ => "not in the coverage map: every test of the target runs, how many is known only then"
                .to_owned(),
        }
    }

    pub fn label(&self) -> String {
        match self.kind {
            Some(Kind::Lib) => format!("{} lib", self.package),
            Some(k) => format!("{} {} {}", self.package, k.as_str(), self.target),
            None => format!("{} doc", self.package),
        }
    }

    /// The command without the configured wrapper. `cargo_args` go before
    /// `--`, `test_args` after the filters.
    pub fn command(&self, cargo_args: &[String], test_args: &[String]) -> Vec<String> {
        let mut c: Vec<String> = ["cargo", "test", "-p", &self.package]
            .map(str::to_owned)
            .into();
        match self.kind {
            Some(Kind::Lib) => c.push("--lib".into()),
            Some(Kind::Bin) => c.extend(["--bin".to_owned(), self.target.clone()]),
            Some(Kind::Test) => c.extend(["--test".to_owned(), self.target.clone()]),
            None => c.push("--doc".into()),
        }
        c.extend(cargo_args.iter().cloned());
        if !self.filters.is_empty() || !test_args.is_empty() {
            c.push("--".into());
            c.extend(self.filters.iter().cloned());
            c.extend(test_args.iter().cloned());
        }
        c
    }
}

/// The steps in the order they run: per package its library, binaries,
/// integration tests, then doc tests.
pub fn plan(sel: &Selection) -> Vec<Step> {
    let mut steps: Vec<Step> = sel
        .targets
        .iter()
        .map(|((package, kind, target), e)| Step {
            package: package.clone(),
            kind: Some(*kind),
            target: target.clone(),
            filters: e.filters.iter().cloned().collect(),
            reasons: e.reasons.iter().cloned().collect(),
            known: None,
            expected: None,
        })
        .collect();
    steps.extend(sel.doc.iter().map(|(package, reasons)| Step {
        package: package.clone(),
        kind: None,
        target: String::new(),
        filters: Vec::new(),
        reasons: reasons.iter().cloned().collect(),
        known: None,
        expected: None,
    }));
    steps.sort_by(|a, b| {
        let rank = |s: &Step| {
            (
                s.package.clone(),
                s.kind.map_or(3, |k| k as u8),
                s.target.clone(),
            )
        };
        rank(a).cmp(&rank(b))
    });
    steps
}

/// Fills in, for the targets the map has, how many tests it knows and how
/// many of them the step's filters select.
pub fn estimate(steps: &mut [Step], map: &Map) {
    let mut by_target: std::collections::HashMap<String, Vec<&str>> =
        std::collections::HashMap::new();
    for t in &map.tests {
        if let Some(id) = TestId::parse(t) {
            by_target
                .entry(Map::target_id(id.package, id.kind, id.target))
                .or_default()
                .push(id.test);
        }
    }
    for s in steps {
        let Some(kind) = s.kind else { continue };
        if !map.has_target(&s.package, kind, &s.target) {
            continue;
        }
        let names: &[&str] = by_target
            .get(&Map::target_id(&s.package, kind, &s.target))
            .map_or(&[], Vec::as_slice);
        s.known = Some(names.len());
        s.expected = Some(if s.filters.is_empty() {
            names.len()
        } else {
            let hit = |n: &&str, f: &String| n.contains(f.as_str());
            let matched = names
                .iter()
                .filter(|n| s.filters.iter().any(|f| hit(n, f)))
                .count();
            let new = s
                .filters
                .iter()
                .filter(|f| !names.iter().any(|n| hit(n, f)))
                .count();
            matched + new
        });
    }
}

/// What ran so far, over the steps.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Totals {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    /// Tests of the targets that ran which the filters left out.
    pub skipped: u64,
}

impl Totals {
    pub fn of(times: &[StepTime]) -> Totals {
        let mut t = Totals::default();
        for c in times.iter().filter_map(|s| s.counts.as_ref()) {
            t.passed += c.passed;
            t.failed += c.failed;
            t.ignored += c.ignored;
            t.skipped += c.filtered_out;
        }
        t
    }
}

pub struct Options<'a> {
    pub cargo_args: &'a [String],
    pub test_args: &'a [String],
    pub keep_going: bool,
    /// Build each target first (`--no-run`) so that building and running
    /// are timed apart.
    pub debug: bool,
}

/// What the test harness said it did, summed over a step's `test result:`
/// lines.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Counts {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    pub filtered_out: u64,
    /// The harness's own `finished in`.
    pub secs: f64,
}

/// What one step took.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StepTime {
    pub label: String,
    pub ok: bool,
    /// Seconds of `cargo test --no-run` (debug, not for doc tests).
    pub build_secs: Option<f64>,
    /// Seconds of the test command; with the build when that was not done
    /// apart.
    pub test_secs: f64,
    /// Seconds of `after_target`.
    pub after_secs: f64,
    /// `None` when the tests were not started (the build failed).
    pub counts: Option<Counts>,
}

impl StepTime {
    pub fn line(&self) -> String {
        let mut s = format!("{}: ", self.label);
        if let Some(b) = self.build_secs {
            s.push_str(&format!("build {b:.1} s, "));
        }
        s.push_str(&format!("tests {:.1} s", self.test_secs));
        if let Some(c) = &self.counts {
            s.push_str(&format!(
                " ({} passed, {} failed, {} ignored, {} skipped; harness {:.1} s)",
                c.passed, c.failed, c.ignored, c.filtered_out, c.secs
            ));
        }
        if self.after_secs >= 0.05 {
            s.push_str(&format!(", after-target {:.1} s", self.after_secs));
        }
        if !self.ok {
            s.push_str(", FAILED");
        }
        s
    }

    pub fn json(&self) -> serde_json::Value {
        let r = crate::debug::round;
        let mut v = serde_json::json!({
            "step": self.label,
            "ok": self.ok,
            "build_secs": self.build_secs.map(r),
            "test_secs": r(self.test_secs),
            "after_secs": r(self.after_secs),
        });
        if let Some(c) = &self.counts {
            v["passed"] = c.passed.into();
            v["failed"] = c.failed.into();
            v["ignored"] = c.ignored.into();
            v["filtered_out"] = c.filtered_out.into();
            v["harness_secs"] = r(c.secs).into();
        }
        v
    }
}

pub struct Outcome {
    /// The labels of the steps that failed.
    pub failed: Vec<String>,
    /// One per step that was started.
    pub times: Vec<StepTime>,
}

/// Runs the steps at `root`. Stops at the first failure unless
/// `keep_going`.
pub fn run(root: &Path, cfg: &config::Run, steps: &[Step], opts: &Options<'_>) -> Outcome {
    let mut out = Outcome {
        failed: Vec::new(),
        times: Vec::new(),
    };
    let started = Instant::now();
    for (i, step) in steps.iter().enumerate() {
        let mut argv = cfg.wrapper.clone();
        argv.extend(step.command(opts.cargo_args, opts.test_args));
        eprintln!("\n==> [{}/{}] {}", i + 1, steps.len(), argv.join(" "));
        eprintln!(
            "impact: [{}/{}] {}: {}",
            i + 1,
            steps.len(),
            step.label(),
            step.forecast()
        );
        let mut t = StepTime {
            label: step.label(),
            ok: true,
            ..StepTime::default()
        };
        if opts.debug && step.kind.is_some() {
            let mut cargo_args = opts.cargo_args.to_vec();
            cargo_args.push("--no-run".to_owned());
            let whole = Step {
                filters: Vec::new(),
                ..step.clone()
            };
            let mut build = cfg.wrapper.clone();
            build.extend(whole.command(&cargo_args, &[]));
            let start = Instant::now();
            t.ok = status(root, &build);
            t.build_secs = Some(start.elapsed().as_secs_f64());
        }
        if t.ok {
            let start = Instant::now();
            let (ok, counts) = counted(root, &argv);
            t.ok = ok;
            t.counts = Some(counts);
            t.test_secs = start.elapsed().as_secs_f64();
        }
        if !cfg.after_target.is_empty() {
            let start = Instant::now();
            status(root, &cfg.after_target);
            t.after_secs = start.elapsed().as_secs_f64();
        }
        eprintln!("impact: [{}/{}] done: {}", i + 1, steps.len(), t.line());
        let ok = t.ok;
        out.times.push(t);
        let sum = Totals::of(&out.times);
        eprintln!(
            "impact: so far: {} test(s) run ({} passed, {} failed), {} ignored, {} skipped, {} step(s) left, {:.0} s",
            sum.passed + sum.failed,
            sum.passed,
            sum.failed,
            sum.ignored,
            sum.skipped,
            steps.len() - i - 1,
            started.elapsed().as_secs_f64()
        );
        if !ok {
            out.failed.push(step.label());
            if !opts.keep_going {
                break;
            }
        }
    }
    out
}

/// Like `status`, reading the command's standard output on its way through
/// for the `test result:` lines.
fn counted(root: &Path, argv: &[String]) -> (bool, Counts) {
    let mut counts = Counts::default();
    let Some((program, args)) = argv.split_first() else {
        return (true, counts);
    };
    let mut child = match Command::new(program)
        .args(args)
        .current_dir(root)
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("impact: `{program}`: {e}");
            return (false, counts);
        }
    };
    if let Some(pipe) = child.stdout.take() {
        let mut reader = std::io::BufReader::new(pipe);
        let mut stdout = std::io::stdout();
        let mut line = Vec::new();
        // Bytes, not text: a test may print anything.
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let _ = stdout.write_all(&line);
            let _ = stdout.flush();
            if let Some(c) = result_line(&String::from_utf8_lossy(&line)) {
                counts.passed += c.passed;
                counts.failed += c.failed;
                counts.ignored += c.ignored;
                counts.filtered_out += c.filtered_out;
                counts.secs += c.secs;
            }
            line.clear();
        }
    }
    (child.wait().is_ok_and(|s| s.success()), counts)
}

/// `test result: ok. 5 passed; 0 failed; 1 ignored; 0 measured; 59 filtered
/// out; finished in 0.52s`
fn result_line(line: &str) -> Option<Counts> {
    let rest = line.trim().strip_prefix("test result:")?;
    let mut c = Counts::default();
    for part in rest.split(';') {
        let words: Vec<&str> = part.split_whitespace().collect();
        match words.as_slice() {
            [.., n, "passed"] => c.passed = n.parse().ok()?,
            [n, "failed"] => c.failed = n.parse().ok()?,
            [n, "ignored"] => c.ignored = n.parse().ok()?,
            [n, "filtered", "out"] => c.filtered_out = n.parse().ok()?,
            ["finished", "in", t] => c.secs = t.trim_end_matches('s').parse().ok()?,
            _ => {}
        }
    }
    Some(c)
}

fn status(root: &Path, argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return true;
    };
    match Command::new(program).args(args).current_dir(root).status() {
        Ok(s) => s.success(),
        Err(e) => {
            eprintln!("impact: `{program}`: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select::Entry;

    #[test]
    fn the_harness_summary_line_is_read() {
        let c = result_line(
            "test result: ok. 5 passed; 0 failed; 1 ignored; 0 measured; 59 filtered out; finished in 0.52s\n",
        )
        .unwrap();
        assert_eq!(
            c,
            Counts {
                passed: 5,
                failed: 0,
                ignored: 1,
                filtered_out: 59,
                secs: 0.52
            }
        );
        let f = result_line("test result: FAILED. 2 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s").unwrap();
        assert_eq!((f.passed, f.failed), (2, 3));
        assert!(result_line("test a::b ... ok").is_none());
        let t = StepTime {
            label: "api lib".into(),
            ok: true,
            build_secs: Some(12.34),
            test_secs: 1.0,
            after_secs: 0.0,
            counts: Some(c),
        };
        assert_eq!(
            t.line(),
            "api lib: build 12.3 s, tests 1.0 s (5 passed, 0 failed, 1 ignored, 59 skipped; harness 0.5 s)"
        );
        assert_eq!(t.json()["build_secs"], 12.34);
        let sum = Totals::of(&[t.clone(), t]);
        assert_eq!((sum.passed, sum.ignored, sum.skipped), (10, 2, 118));
    }

    #[test]
    fn the_map_says_how_many_tests_a_step_runs_and_skips() {
        let map: Map = serde_json::from_str(
            r#"{"version":2,"commit":"c",
              "targets":["api/lib/api","api/test/it"],
              "tests":["api/test/it::grants::a","api/test/it::grants::b","api/test/it::keys::c","api/lib/api::ops::t"],
              "files":{}}"#,
        )
        .unwrap();
        let step = |kind, target: &str, filters: &[&str]| Step {
            package: "api".into(),
            kind,
            target: target.into(),
            filters: filters.iter().map(|f| (*f).to_owned()).collect(),
            reasons: Vec::new(),
            known: None,
            expected: None,
        };
        let mut steps = [
            step(Some(Kind::Test), "it", &["grants::", "brand_new"]),
            step(Some(Kind::Lib), "api", &[]),
            step(Some(Kind::Test), "other", &[]),
            step(None, "", &[]),
        ];
        estimate(&mut steps, &map);
        // Two known tests match, and one filter names a test the map lacks.
        assert_eq!((steps[0].known, steps[0].expected), (Some(3), Some(3)));
        assert_eq!((steps[1].known, steps[1].expected), (Some(1), Some(1)));
        assert_eq!(steps[2].known, None);
        assert_eq!(
            steps[0].forecast(),
            "about 3 of 3 test(s) to run, 0 skipped"
        );
        assert!(steps[2].forecast().starts_with("not in the coverage map"));
        assert!(steps[3].forecast().starts_with("doc tests"));
    }

    #[test]
    fn steps_become_cargo_commands_in_package_order() {
        let mut sel = Selection::default();
        let all = Entry {
            all: true,
            ..Entry::default()
        };
        let some = Entry {
            filters: ["a::".to_owned(), "b".to_owned()].into(),
            ..Entry::default()
        };
        sel.targets
            .insert(("api".into(), Kind::Test, "grants".into()), all.clone());
        sel.targets
            .insert(("api".into(), Kind::Lib, "api".into()), some);
        sel.targets
            .insert(("cli".into(), Kind::Bin, "cli".into()), all);
        sel.doc.insert("api".into(), Default::default());
        let steps = plan(&sel);
        let labels: Vec<String> = steps.iter().map(Step::label).collect();
        assert_eq!(
            labels,
            ["api lib", "api test grants", "api doc", "cli bin cli"]
        );
        let none: [String; 0] = [];
        assert_eq!(
            steps[0].command(&none, &none).join(" "),
            "cargo test -p api --lib -- a:: b"
        );
        assert_eq!(
            steps[1].command(&none, &none).join(" "),
            "cargo test -p api --test grants"
        );
        assert_eq!(
            steps[2].command(&none, &none).join(" "),
            "cargo test -p api --doc"
        );
        assert_eq!(
            steps[3]
                .command(&["--release".to_owned()], &["--nocapture".to_owned()])
                .join(" "),
            "cargo test -p cli --bin cli --release -- --nocapture"
        );
    }
}
