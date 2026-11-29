//! The selection as `cargo test` commands, one test target at a time.

use std::path::Path;
use std::process::Command;

use crate::config;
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
}

impl Step {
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
        })
        .collect();
    steps.extend(sel.doc.iter().map(|(package, reasons)| Step {
        package: package.clone(),
        kind: None,
        target: String::new(),
        filters: Vec::new(),
        reasons: reasons.iter().cloned().collect(),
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

pub struct Options<'a> {
    pub cargo_args: &'a [String],
    pub test_args: &'a [String],
    pub keep_going: bool,
}

/// Runs the steps at `root`; returns the labels of those that failed. Stops
/// at the first failure unless `keep_going`.
pub fn run(root: &Path, cfg: &config::Run, steps: &[Step], opts: &Options<'_>) -> Vec<String> {
    let mut failed = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let mut argv = cfg.wrapper.clone();
        argv.extend(step.command(opts.cargo_args, opts.test_args));
        eprintln!("\n==> [{}/{}] {}", i + 1, steps.len(), argv.join(" "));
        let ok = status(root, &argv);
        if !cfg.after_target.is_empty() {
            status(root, &cfg.after_target);
        }
        if !ok {
            failed.push(step.label());
            if !opts.keep_going {
                break;
            }
        }
    }
    failed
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
