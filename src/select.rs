//! From changed files to the tests to run.
//!
//! The rule throughout: a test is left out only for a measured reason (the
//! coverage map says it never ran the changed file) or a structural one (the
//! change is in another package, or in another test file). Whenever the
//! answer is unknown the whole package runs. The code graph only adds tests.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::glob;
use crate::graph::Dependents;
use crate::map::{Change, Map, TestId};
use crate::workspace::{Kind, Package, Workspace, module_path, under};

/// Files, each with lines of it.
pub type Users = Vec<(String, Vec<u32>)>;

/// Package, kind, target name.
pub type Key = (String, Kind, String);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Entry {
    pub all: bool,
    /// Test-name filters (substring match, as `cargo test` does).
    pub filters: BTreeSet<String>,
    pub reasons: BTreeSet<String>,
}

#[derive(Debug, Default)]
pub struct Selection {
    pub targets: BTreeMap<Key, Entry>,
    /// Packages whose doc tests run.
    pub doc: BTreeMap<String, BTreeSet<String>>,
    /// Changed files that select nothing, with the reason.
    pub skipped: Vec<(String, String)>,
    pub notes: Vec<String>,
    /// Mistakes in `impact.toml` that would silently drop a test.
    pub errors: Vec<String>,
    /// What each changed file added, in the order they were looked at; the
    /// tests that always run come last, as `(always)`. Debug data.
    pub files: Vec<FileEffect>,
}

/// What one changed file added to the selection.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct FileEffect {
    pub file: String,
    /// Targets that run whole because of this file (and did not before it).
    pub whole: BTreeSet<String>,
    /// Test filters this file added that no earlier file had added.
    pub tests: usize,
    pub reasons: BTreeSet<String>,
    /// Seconds spent deciding for this file.
    pub secs: f64,
}

pub struct Inputs<'a> {
    pub ws: &'a Workspace,
    pub cfg: &'a Config,
    pub changed: &'a [String],
    pub graph: Option<&'a dyn Dependents>,
    pub map: Option<&'a Map>,
    /// Whether the file at this path has tests in it.
    pub has_tests: &'a dyn Fn(&str) -> bool,
    /// What changed in the file at this path since the map's commit, in
    /// that commit's line numbers; `None` when unknown.
    pub changes: &'a dyn Fn(&str) -> Option<Vec<Change>>,
    /// The files changed since the map's commit (empty without a map):
    /// test code among them may hold tests the map does not know.
    pub since_map: &'a [String],
    /// For a file whose changes since the map's commit are all inside type
    /// declarations: the other files of its package that name one of those
    /// types, each with the lines that do, in the map's line numbers.
    /// `None` when a change is elsewhere, or unknown.
    pub type_users: &'a dyn Fn(&str) -> Option<Users>,
    /// The names of the test functions in the file at this path; `None`
    /// when they cannot be read from its text (tests made by a macro).
    pub test_names: &'a dyn Fn(&str) -> Option<Vec<String>>,
}

pub fn select(inp: &Inputs<'_>) -> Selection {
    let mut s = Selector {
        inp,
        out: Selection::default(),
        unknown_map_tests: 0,
        cur: FileEffect::default(),
    };
    for f in inp.changed {
        let start = std::time::Instant::now();
        s.file(f);
        s.effect_of(f, start);
    }
    let start = std::time::Instant::now();
    for spec in &inp.cfg.always {
        s.spec(spec, "always (impact.toml)", "always");
    }
    s.effect_of("(always)", start);
    if s.unknown_map_tests > 0 {
        s.out.notes.push(format!(
            "{} test(s) of the coverage map are in targets that no longer exist; rebuild the map",
            s.unknown_map_tests
        ));
    }
    // However many tests are selected, a target never runs whole for that:
    // only the selected tests run (owner rule, 2026-11-30).
    for e in s.out.targets.values_mut() {
        if e.all {
            e.filters.clear();
        }
    }
    s.out
}

struct Selector<'a> {
    inp: &'a Inputs<'a>,
    out: Selection,
    unknown_map_tests: usize,
    /// What the file being looked at has added so far.
    cur: FileEffect,
}

impl Selector<'_> {
    /// Closes the record of what `file` added.
    fn effect_of(&mut self, file: &str, start: std::time::Instant) {
        let mut e = std::mem::take(&mut self.cur);
        e.file = file.to_owned();
        e.secs = start.elapsed().as_secs_f64();
        self.out.files.push(e);
    }

    fn add_all(&mut self, pkg: &Package, kind: Kind, name: &str, reason: &str) {
        let e = self
            .out
            .targets
            .entry((pkg.name.clone(), kind, name.to_owned()))
            .or_default();
        if !e.all {
            self.cur
                .whole
                .insert(format!("{} {} {name}", pkg.name, kind.as_str()));
        }
        e.all = true;
        e.reasons.insert(reason.to_owned());
        self.cur.reasons.insert(reason.to_owned());
    }

    fn add_filter(&mut self, pkg: &str, kind: Kind, name: &str, filter: &str, reason: &str) {
        let e = self
            .out
            .targets
            .entry((pkg.to_owned(), kind, name.to_owned()))
            .or_default();
        if e.filters.insert(filter.to_owned()) {
            self.cur.tests += 1;
        }
        e.reasons.insert(reason.to_owned());
        if !self.cur.reasons.contains(reason) {
            self.cur.reasons.insert(reason.to_owned());
        }
    }

    fn add_package(&mut self, pkg: &Package, reason: &str) {
        for t in &pkg.targets {
            self.add_all(pkg, t.kind, &t.name, reason);
        }
        if pkg.has_lib() && self.inp.cfg.run.doc_tests {
            self.out
                .doc
                .entry(pkg.name.clone())
                .or_default()
                .insert(reason.to_owned());
        }
    }

    fn add_package_tests(&mut self, pkg: &Package, reason: &str) {
        for t in pkg.targets.iter().filter(|t| t.kind == Kind::Test) {
            self.add_all(pkg, t.kind, &t.name, reason);
        }
    }

    fn file(&mut self, f: &str) {
        let cfg = self.inp.cfg;
        let ws = self.inp.ws;
        if glob::any(&cfg.ignore, f) {
            self.out
                .skipped
                .push((f.to_owned(), "ignored by impact.toml".into()));
            return;
        }
        let mut by_rule = false;
        let mut only_rule = false;
        for rule in cfg.also.iter().filter(|r| glob::any(&r.paths, f)) {
            by_rule = true;
            only_rule |= rule.only;
            for t in &rule.tests {
                self.spec(t, &format!("{f} changed (rule in impact.toml)"), "also");
            }
        }
        if glob::any(&cfg.widen.workspace, f) {
            let reason = format!("{f} changed (every package)");
            for p in &ws.packages {
                self.add_package(p, &reason);
            }
            return;
        }
        let Some(pkg) = ws.owner(f) else {
            if !by_rule {
                self.out
                    .skipped
                    .push((f.to_owned(), "outside every Cargo package".into()));
            }
            return;
        };
        if glob::any(&cfg.widen.package, f) {
            // Lines only added to a manifest (a new dependency, a new
            // target) change nothing that existing code does.
            let only_adds = f.ends_with("Cargo.toml")
                && (self.inp.changes)(f)
                    .is_some_and(|c| !c.is_empty() && c.iter().all(|h| h.count == 0));
            if only_adds {
                self.out
                    .skipped
                    .push((f.to_owned(), "only lines added to the manifest".into()));
            } else {
                self.add_package(pkg, &format!("{f} changed (its whole package)"));
            }
            return;
        }
        let in_tests = is_test_file(pkg, f);
        if !f.ends_with(".rs") {
            if let Some((target, filter)) = snapshot_owner(pkg, f) {
                let reason = format!("{f} changed (a snapshot of this test)");
                match filter {
                    Some(m) => self.add_filter(&pkg.name, Kind::Test, &target, &m, &reason),
                    None => {
                        let label = format!("{} test {target}", pkg.name);
                        let e = self
                            .out
                            .targets
                            .entry((pkg.name.clone(), Kind::Test, target))
                            .or_default();
                        if !e.all {
                            self.cur.whole.insert(label);
                        }
                        e.all = true;
                        self.cur.reasons.insert(reason.clone());
                        e.reasons.insert(reason);
                    }
                }
            } else if only_rule {
                // The rule names every test that reads the file.
            } else if in_tests {
                self.add_package_tests(pkg, &format!("{f} changed (test data)"));
            } else {
                self.add_package(
                    pkg,
                    &format!("{f} changed (not Rust source: its whole package)"),
                );
            }
        } else if in_tests {
            self.test_file(pkg, f, &format!("{f} changed"));
        } else {
            self.source_file(pkg, f);
        }
    }

    /// A Rust file that belongs to the package's integration tests.
    fn test_file(&mut self, pkg: &Package, f: &str, reason: &str) {
        if let Some(t) = pkg
            .targets
            .iter()
            .find(|t| t.kind == Kind::Test && t.src == f)
        {
            self.add_all(pkg, Kind::Test, &t.name, reason);
            return;
        }
        // A target with a directory of its own (tests/it/main.rs) owns the
        // files below it; anything else under tests/ is shared by them all.
        let tests_dir = pkg.tests_dir();
        let owners: Vec<_> = pkg
            .targets
            .iter()
            .filter(|t| t.kind == Kind::Test && t.dir() != tests_dir && under(f, t.dir()))
            .collect();
        if owners.is_empty() {
            self.add_package_tests(pkg, &format!("{reason} (shared by the package's tests)"));
            return;
        }
        for t in owners {
            let module = module_path(t.dir(), f).filter(|_| (self.inp.has_tests)(f));
            // The graph is asked only when the map does not have the target.
            let has_map = self
                .inp
                .map
                .is_some_and(|m| m.has_target(&pkg.name, Kind::Test, &t.name));
            if let Some(m) = &module
                && !has_map
                && self.used_only_by(f, &t.src)
            {
                self.add_filter(&pkg.name, Kind::Test, &t.name, &format!("{m}::"), reason);
                continue;
            }
            // With a map that has the target: the file's own tests (the
            // map may not know the new ones) and the tests that ran its
            // changed lines, whichever module they are in. A use of the
            // file that is new since the map is a change of the file that
            // uses it, which is selected for itself.
            let mapped = self
                .inp
                .map
                .filter(|m| m.has_target(&pkg.name, Kind::Test, &t.name));
            if let Some(map) = mapped {
                let changes = (self.inp.changes)(f);
                let ran = map.tests_for_changes(f, changes.as_deref());
                if module.is_some() || ran.is_some() {
                    if let Some(m) = &module {
                        self.add_filter(&pkg.name, Kind::Test, &t.name, &format!("{m}::"), reason);
                    }
                    if let Some(hit) = ran {
                        let tests: Vec<TestId<'_>> = hit
                            .tests
                            .into_iter()
                            .filter(|x| x.package == pkg.name)
                            .collect();
                        self.add_tests(
                            &tests,
                            &format!("{reason} (ran it when the coverage map was built)"),
                        );
                    }
                    continue;
                }
            }
            self.add_all(
                pkg,
                Kind::Test,
                &t.name,
                &format!("{reason} (other test modules may use it)"),
            );
        }
    }

    /// Whether the graph shows no file but `root` depending on `f`. Without
    /// a graph nothing is known, so the answer is no.
    fn used_only_by(&self, f: &str, root: &str) -> bool {
        match self.inp.graph {
            Some(g) => g.known() && g.dependents(f, 1).iter().all(|(d, _)| d == root || d == f),
            None => false,
        }
    }

    /// A Rust file of the package's own code.
    fn source_file(&mut self, pkg: &Package, f: &str) {
        let depth = self.inp.cfg.graph.depth;
        let mut narrowed = false;
        // Only comments, blank lines and imports differ: no test can tell,
        // except a doc test when a doc comment changed.
        if self.inp.map.is_some()
            && let Some(c) = (self.inp.changes)(f)
            && !c.is_empty()
            && c.iter().all(|h| h.trivial)
        {
            if c.iter().any(|h| h.doc) && pkg.has_lib() && self.inp.cfg.run.doc_tests {
                self.out
                    .doc
                    .entry(pkg.name.clone())
                    .or_default()
                    .insert(format!("a doc comment of {f} changed"));
            } else {
                self.out.skipped.push((
                    f.to_owned(),
                    "only comments, blank lines or imports changed".into(),
                ));
            }
            return;
        }
        if let Some(map) = self.inp.map {
            let changes = (self.inp.changes)(f);
            if let Some(hit) = map.tests_for_changes(f, changes.as_deref()) {
                let reason = if hit.by_line {
                    format!("ran the changed lines of {f} when the coverage map was built")
                } else {
                    format!("ran {f} when the coverage map was built")
                };
                let own = |t: &TestId<'_>| self.inp.cfg.map.other_packages || t.package == pkg.name;
                let tests: Vec<TestId<'_>> = hit.tests.into_iter().filter(own).collect();
                self.add_tests(&tests, &reason);
                narrowed = true;
            } else if changes
                .as_deref()
                .is_some_and(|c| c.len() == 1 && c[0].start == 0 && c[0].count == 0)
            {
                // A file that did not exist when the map was built: its
                // code runs only through changed lines of other files.
                narrowed = true;
            } else if let Some(users) = (self.inp.type_users)(f) {
                // Types only: the tests that ran the lines naming a changed
                // type. A type no file names, or one only unexecuted lines
                // name, is run by no mapped test.
                let others = self.inp.cfg.map.other_packages;
                for (d, lines) in &users {
                    if let Some(tests) = map.tests_at(d, lines) {
                        let tests: Vec<TestId<'_>> = tests
                            .into_iter()
                            .filter(|t| others || t.package == pkg.name)
                            .collect();
                        self.add_tests(
                            &tests,
                            &format!("ran the lines of {d} that name a type changed in {f}"),
                        );
                    }
                }
                narrowed = true;
            } else if let Some(g) = self.inp.graph {
                // No test ran the file itself (types only, or new): the
                // tests of what depends on it stand in.
                for (d, _) in g.dependents(f, depth) {
                    if let Some(tests) = map.tests_for(&d) {
                        // Other packages' tests only when the configuration
                        // asks for them, as for a file the map knows.
                        let others = self.inp.cfg.map.other_packages;
                        let tests: Vec<TestId<'_>> = tests
                            .into_iter()
                            .filter(|t| others || t.package == pkg.name)
                            .collect();
                        self.add_tests(&tests, &format!("ran {d}, which depends on {f}"));
                        narrowed = true;
                    }
                }
            }
        }
        if let Some(map) = self.inp.map {
            self.unmapped(map, pkg, f);
            // Doc tests are not in the map.
            if narrowed && pkg.has_lib() && self.inp.cfg.run.doc_tests {
                self.out
                    .doc
                    .entry(pkg.name.clone())
                    .or_default()
                    .insert(format!(
                        "{f} changed (doc tests are not in the coverage map)"
                    ));
            }
        }
        if !narrowed {
            let why = if self.inp.map.is_some() {
                "no test in the coverage map runs it"
            } else {
                "no coverage map"
            };
            self.add_package(pkg, &format!("{f} changed ({why}: its whole package)"));
        } else if (self.inp.has_tests)(f) {
            // Tests added to the file since the map was built.
            self.unit_tests(pkg, f, &format!("tests in {f}, which changed"));
        }
        if self.inp.map.is_none()
            && let Some(g) = self.inp.graph
        {
            // Without a map the package of the change runs whole; the graph
            // adds the tests of other packages that reach the file.
            for (d, _) in g.dependents(f, depth) {
                let Some(dp) = self.inp.ws.owner(&d) else {
                    continue;
                };
                if dp.name == pkg.name || !d.ends_with(".rs") {
                    continue;
                }
                let reason = format!("{d} depends on {f}, which changed");
                if is_test_file(dp, &d) {
                    self.test_file(dp, &d, &reason);
                } else if (self.inp.has_tests)(&d) {
                    self.unit_tests(dp, &d, &reason);
                }
            }
        }
    }

    /// The targets the map was not built from, in the package of changed
    /// file `f` and in every package that depends on it: what they run is
    /// unknown, so they run whole.
    fn unmapped(&mut self, map: &Map, pkg: &Package, f: &str) {
        let ws = self.inp.ws;
        let mut users = if self.inp.cfg.map.other_packages {
            ws.users_of(&pkg.name)
        } else {
            std::collections::BTreeSet::new()
        };
        users.insert(pkg.name.clone());
        // Whose unmapped targets run whole: every user's, or only the
        // package's own.
        let whole: std::collections::BTreeSet<String> = if self.inp.cfg.map.unmapped_users {
            users.clone()
        } else {
            [pkg.name.clone()].into()
        };
        for q in ws.packages.iter().filter(|q| whole.contains(&q.name)) {
            for t in &q.targets {
                if !map.has_target(&q.name, t.kind, &t.name) {
                    let reason = format!("not in the coverage map, and {f} changed");
                    self.add_all(q, t.kind, &t.name, &reason);
                }
            }
        }
        // A test that did not pass while the map was built stopped early:
        // what it runs is not all in the map.
        let failed: Vec<TestId<'_>> = map
            .failed_tests()
            .into_iter()
            .filter(|t| users.contains(t.package))
            .collect();
        self.add_tests(
            &failed,
            &format!("did not pass when the coverage map was built, and {f} changed"),
        );
        // Test code changed since the map was built may hold tests the map
        // does not know: it runs with its package, and with the packages
        // its package depends on, until the map is rebuilt.
        let since = self.inp.since_map;
        for g in since {
            let Some(q) = ws.owner(g) else { continue };
            let mapped = q
                .targets
                .iter()
                .any(|t| map.has_target(&q.name, t.kind, &t.name));
            if !users.contains(&q.name)
                || !(mapped || q.name == pkg.name)
                || !g.ends_with(".rs")
                || !(self.inp.has_tests)(g)
            {
                continue;
            }
            let reason = format!(
                "{g} changed since the coverage map was built (it may hold tests the map does not know), and {f} changed"
            );
            if self.only_new_tests(map, q, g) {
                continue;
            }
            if is_test_file(q, g) {
                self.test_file(q, g, &reason);
            } else {
                self.unit_tests(q, g, &reason);
            }
        }
    }

    /// For test code `g` changed since the map was built: selects its tests
    /// that the map does not know, when the tests can be named and the map
    /// has every target holding the file. The tests the map knows are
    /// selected by what they ran, like any other. False when it cannot.
    fn only_new_tests(&mut self, map: &Map, q: &Package, g: &str) -> bool {
        let Some(names) = (self.inp.test_names)(g) else {
            return false;
        };
        let in_tests = is_test_file(q, g);
        let mut holders: Vec<(Kind, String, Option<String>)> = q
            .targets
            .iter()
            .filter(|t| {
                if in_tests {
                    t.kind == Kind::Test
                        && (t.src == g || (t.dir() != q.tests_dir() && under(g, t.dir())))
                } else {
                    t.kind != Kind::Test && (t.src == g || under(g, t.dir()))
                }
            })
            .map(|t| {
                // The target's own root file is no module of it.
                let module = module_path(t.dir(), g).filter(|_| t.src != g);
                (t.kind, t.name.clone(), module)
            })
            .collect();
        // A module under src/ belongs to the library when there is one.
        if holders.iter().any(|h| h.0 == Kind::Lib) {
            holders.retain(|h| h.0 == Kind::Lib);
        }
        if holders.is_empty()
            || holders
                .iter()
                .any(|(k, n, _)| !map.has_target(&q.name, *k, n))
        {
            return false;
        }
        for (kind, target, module) in holders {
            let prefix = format!("{}::", Map::target_id(&q.name, kind, &target));
            let inside = module.map(|m| format!("{m}::"));
            for n in &names {
                let tail = format!("::{n}");
                let known = map
                    .tests
                    .iter()
                    .filter_map(|x| x.strip_prefix(&prefix))
                    .any(|r| {
                        inside.as_ref().is_none_or(|m| r.starts_with(m.as_str()))
                            && (r == n || r.ends_with(&tail))
                    });
                if !known {
                    self.add_filter(
                        &q.name,
                        kind,
                        &target,
                        n,
                        &format!(
                            "{n} in {g} is not in the coverage map (added since it was built)"
                        ),
                    );
                }
            }
        }
        true
    }

    /// The unit tests inside source file `f`.
    fn unit_tests(&mut self, pkg: &Package, f: &str, reason: &str) {
        let holds = |kind: Kind| {
            pkg.targets
                .iter()
                .filter(move |t| t.kind == kind && (t.src == f || under(f, t.dir())))
        };
        // A module under src/ belongs to the library when there is one.
        let targets: Vec<_> = if holds(Kind::Lib).next().is_some() {
            holds(Kind::Lib).collect()
        } else {
            holds(Kind::Bin).collect()
        };
        for t in targets {
            match module_path(t.dir(), f) {
                Some(m) => self.add_filter(&pkg.name, t.kind, &t.name, &format!("{m}::"), reason),
                None => self.add_all(pkg, t.kind, &t.name, reason),
            }
        }
    }

    fn add_tests(&mut self, tests: &[TestId<'_>], reason: &str) {
        for t in tests {
            let known = self.inp.ws.package(t.package).is_some_and(|p| {
                p.targets
                    .iter()
                    .any(|x| x.kind == t.kind && x.name == t.target)
            });
            if known {
                self.add_filter(t.package, t.kind, t.target, t.test, reason);
            } else {
                self.unknown_map_tests += 1;
            }
        }
    }

    /// `package`, `package/lib`, `package/test/NAME` or `package/bin/NAME`,
    /// a target optionally followed by `::FILTER`.
    fn spec(&mut self, spec: &str, reason: &str, key: &str) {
        let (target, filter) = match spec.split_once("::") {
            Some((t, f)) => (t, Some(f)),
            None => (spec, None),
        };
        let mut parts = target.split('/');
        let pkg_name = parts.next().unwrap_or("");
        let kind = parts.next();
        let name = parts.next();
        let Some(pkg) = self.inp.ws.package(pkg_name) else {
            self.out
                .errors
                .push(format!("{key}: \"{spec}\": no package `{pkg_name}`"));
            return;
        };
        let Some(kind) = kind else {
            if filter.is_some() {
                self.out
                    .errors
                    .push(format!("{key}: \"{spec}\": a filter needs a target"));
            } else {
                self.add_package(pkg, reason);
            }
            return;
        };
        let found = Kind::parse(kind).and_then(|k| {
            pkg.targets.iter().find(|t| {
                t.kind == k
                    && (name.is_none_or(|n| n == t.name))
                    && (name.is_some() || k == Kind::Lib)
            })
        });
        let Some(t) = found.filter(|_| parts.next().is_none()) else {
            self.out
                .errors
                .push(format!("{key}: \"{spec}\": no such target in `{pkg_name}`"));
            return;
        };
        match filter {
            Some(f) => self.add_filter(&pkg.name, t.kind, &t.name, f, reason),
            None => self.add_all(pkg, t.kind, &t.name, reason),
        }
    }
}

/// The test target a snapshot file belongs to, and the filter of its module
/// when the target has modules: `insta` names snapshots
/// `<target>__<module>__...__<name>.snap` in a `snapshots` directory.
fn snapshot_owner(pkg: &Package, f: &str) -> Option<(String, Option<String>)> {
    let name = f.rsplit('/').next()?.strip_suffix(".snap")?;
    if !f.contains("/snapshots/") {
        return None;
    }
    let parts: Vec<&str> = name.split("__").collect();
    let target = pkg
        .targets
        .iter()
        .find(|t| t.kind == Kind::Test && t.name == parts[0])?;
    let filter = (parts.len() > 2).then(|| format!("{}::", parts[1..parts.len() - 1].join("::")));
    Some((target.name.clone(), filter))
}

/// Whether `f` belongs to the package's integration tests: under `tests/`,
/// or the root of a test target kept elsewhere.
fn is_test_file(pkg: &Package, f: &str) -> bool {
    under(f, &pkg.tests_dir())
        || pkg
            .targets
            .iter()
            .any(|t| t.kind == Kind::Test && t.src == f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Target;

    thread_local! {
        /// The files changed since the map's commit, for the next `run`.
        static SINCE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    struct Deps(Vec<(&'static str, &'static str)>);

    impl Dependents for Deps {
        fn dependents(&self, file: &str, depth: usize) -> Vec<(String, String)> {
            let mut out: Vec<(String, String)> = Vec::new();
            let mut frontier = vec![file.to_owned()];
            for _ in 0..depth {
                let mut next = Vec::new();
                for f in &frontier {
                    for (dependent, on) in &self.0 {
                        if on == f && *dependent != file && !out.iter().any(|(d, _)| d == dependent)
                        {
                            out.push(((*dependent).to_owned(), f.clone()));
                            next.push((*dependent).to_owned());
                        }
                    }
                }
                frontier = next;
            }
            out
        }
    }

    fn target(kind: Kind, name: &str, src: &str) -> Target {
        Target {
            kind,
            name: name.into(),
            src: src.into(),
        }
    }

    /// `api` (lib, tests `grants` and `keys`, a directory target `it`) and
    /// `cli` (lib, test `flow`), which depends on `api`.
    fn ws() -> Workspace {
        Workspace {
            deps: [("cli".to_owned(), ["api".to_owned()].into())].into(),
            packages: vec![
                Package {
                    name: "api".into(),
                    dir: "crates/api".into(),
                    targets: vec![
                        target(Kind::Lib, "api", "crates/api/src/lib.rs"),
                        target(Kind::Test, "grants", "crates/api/tests/grants.rs"),
                        target(Kind::Test, "it", "crates/api/tests/it/main.rs"),
                        target(Kind::Test, "keys", "crates/api/tests/keys.rs"),
                    ],
                },
                Package {
                    name: "cli".into(),
                    dir: "crates/cli".into(),
                    targets: vec![
                        target(Kind::Bin, "cli", "crates/cli/src/main.rs"),
                        target(Kind::Test, "flow", "crates/cli/tests/flow.rs"),
                    ],
                },
            ],
        }
    }

    fn map() -> Map {
        serde_json::from_str(
            r#"{"version":2,"commit":"c",
              "targets":["api/lib/api","api/test/grants","api/test/it","api/test/keys","cli/bin/cli","cli/test/flow"],
              "tests":[
                "api/test/grants::grant_is_listed",
                "api/lib/api::ops::tests::checks",
                "cli/test/flow::flow_apply",
                "gone/test/old::x"],
              "files":{
                "crates/api/src/ops.rs":{"exec":[1,20],"tests":[[0,[1,5]],[1,[6,10]],[2,[11,15]],[3,[1,1]]]},
                "crates/api/src/rest.rs":{"exec":[1,20],"tests":[[0,[1,10]],[2,[5,20]]]}}}"#,
        )
        .unwrap()
    }

    fn run(
        changed: &[&str],
        graph: Option<&dyn Dependents>,
        map: Option<&Map>,
        cfg: &Config,
    ) -> Selection {
        run_with(changed, graph, map, cfg, &|_| None)
    }

    fn run_with(
        changed: &[&str],
        graph: Option<&dyn Dependents>,
        map: Option<&Map>,
        cfg: &Config,
        changes: &dyn Fn(&str) -> Option<Vec<Change>>,
    ) -> Selection {
        let ws = ws();
        let changed: Vec<String> = changed.iter().map(|s| (*s).to_owned()).collect();
        let has_tests =
            |f: &str| f.contains("/tests/") || f.ends_with("ops.rs") || f.ends_with("cmd.rs");
        select(&Inputs {
            ws: &ws,
            cfg,
            changed: &changed,
            graph,
            map,
            has_tests: &has_tests,
            changes,
            since_map: &SINCE.with(|s| s.borrow().clone()),
            type_users: &|_| USERS.with(|u| u.borrow().clone()),
            test_names: &|_| NAMES.with(|u| u.borrow().clone()),
        })
    }

    fn keys(s: &Selection) -> Vec<String> {
        s.targets
            .iter()
            .map(|((p, k, n), e)| {
                let scope = if e.all {
                    "*".to_owned()
                } else {
                    e.filters.iter().cloned().collect::<Vec<_>>().join(",")
                };
                format!("{p}/{}/{n}={scope}", k.as_str())
            })
            .collect()
    }

    #[test]
    fn without_a_map_a_source_change_runs_its_package_only() {
        let s = run(&["crates/api/src/ops.rs"], None, None, &Config::default());
        assert_eq!(
            keys(&s),
            [
                "api/lib/api=*",
                "api/test/grants=*",
                "api/test/it=*",
                "api/test/keys=*"
            ]
        );
        assert!(s.doc.contains_key("api"));
    }

    #[test]
    fn what_each_changed_file_added_is_recorded() {
        let cfg = Config {
            always: vec!["cli/test/flow".into()],
            ..Config::default()
        };
        let m = map();
        let s = run(
            &[
                "crates/api/src/rest.rs",
                "crates/api/tests/keys.rs",
                "docs/x.md",
            ],
            None,
            Some(&m),
            &cfg,
        );
        let files: Vec<&str> = s.files.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(
            files,
            [
                "crates/api/src/rest.rs",
                "crates/api/tests/keys.rs",
                "docs/x.md",
                "(always)"
            ]
        );
        // The map narrows rest.rs to the tests that ran it.
        assert!(s.files[0].tests >= 1, "{:?}", s.files[0]);
        assert!(!s.files[0].reasons.is_empty());
        assert!(
            s.files[1].whole.contains("api test keys"),
            "{:?}",
            s.files[1]
        );
        assert_eq!(
            (s.files[2].tests, s.files[2].whole.len()),
            (0, 0),
            "a file outside every package adds nothing"
        );
        assert!(
            s.files[3].whole.contains("cli test flow"),
            "{:?}",
            s.files[3]
        );
    }

    #[test]
    fn a_changed_test_file_runs_that_target_only() {
        let s = run(
            &["crates/api/tests/keys.rs"],
            None,
            None,
            &Config::default(),
        );
        assert_eq!(keys(&s), ["api/test/keys=*"]);
        assert!(s.doc.is_empty());
    }

    #[test]
    fn a_shared_test_helper_or_test_data_runs_every_test_target_of_the_package() {
        for f in [
            "crates/api/tests/support/mod.rs",
            "crates/api/tests/snapshots/a.snap",
        ] {
            let s = run(&[f], None, None, &Config::default());
            assert_eq!(
                keys(&s),
                ["api/test/grants=*", "api/test/it=*", "api/test/keys=*"],
                "{f}"
            );
        }
    }

    #[test]
    fn a_module_of_a_directory_target_runs_alone_only_when_the_graph_shows_no_other_user() {
        let f = "crates/api/tests/it/invitations.rs";
        // No graph: unknown, so the whole target.
        assert_eq!(
            keys(&run(&[f], None, None, &Config::default())),
            ["api/test/it=*"]
        );
        let alone = Deps(vec![(
            "crates/api/tests/it/main.rs",
            "crates/api/tests/it/invitations.rs",
        )]);
        assert_eq!(
            keys(&run(&[f], Some(&alone), None, &Config::default())),
            ["api/test/it=invitations::"]
        );
        let shared = Deps(vec![(
            "crates/api/tests/it/sessions.rs",
            "crates/api/tests/it/invitations.rs",
        )]);
        assert_eq!(
            keys(&run(&[f], Some(&shared), None, &Config::default())),
            ["api/test/it=*"]
        );
    }

    #[test]
    fn the_map_narrows_a_source_change_to_the_tests_that_ran_the_file() {
        let m = map();
        let s = run(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert_eq!(
            keys(&s),
            [
                "api/test/grants=grant_is_listed",
                "cli/test/flow=flow_apply"
            ]
        );
        assert!(s.doc.contains_key("api"), "doc tests are not in the map");
        // ops.rs has tests of its own: those added since the map run too.
        let s = run(
            &["crates/api/src/ops.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert_eq!(
            keys(&s),
            [
                "api/lib/api=ops::,ops::tests::checks",
                "api/test/grants=grant_is_listed",
                "cli/test/flow=flow_apply"
            ]
        );
        assert_eq!(
            s.notes.len(),
            1,
            "the test of a target that is gone is reported: {:?}",
            s.notes
        );
    }

    #[test]
    fn targets_the_map_was_not_built_from_run_whole_in_the_package_and_its_users() {
        let mut m = map();
        m.targets = vec!["api/test/grants".into(), "cli/test/flow".into()];
        let s = run(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert_eq!(
            keys(&s),
            [
                "api/lib/api=*",
                "api/test/grants=grant_is_listed",
                "api/test/it=*",
                "api/test/keys=*",
                "cli/bin/cli=*",
                "cli/test/flow=flow_apply"
            ]
        );
        // With `unmapped_users` off, only the changed package's own.
        let mut cfg = Config::default();
        cfg.map.unmapped_users = false;
        let s = run(&["crates/api/src/rest.rs"], None, Some(&m), &cfg);
        assert!(
            !keys(&s).contains(&"cli/bin/cli=*".to_owned()),
            "{:?}",
            keys(&s)
        );
        assert!(keys(&s).contains(&"api/test/keys=*".to_owned()));
        // A change in cli does not reach api's unmapped targets.
        let s = run(
            &["crates/cli/src/plain.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert!(
            keys(&s).iter().all(|k| k.starts_with("cli/")),
            "{:?}",
            keys(&s)
        );
    }

    thread_local! {
        static USERS: std::cell::RefCell<Option<Users>> = const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn a_changed_type_runs_the_tests_of_the_files_that_name_it() {
        let m = map();
        let f = "crates/api/src/model.rs";
        USERS.with(|u| {
            *u.borrow_mut() = Some(vec![
                // Line 12 of rest.rs names the type: only cli's flow test ran it.
                ("crates/api/src/rest.rs".into(), vec![12]),
                ("crates/api/src/unrun.rs".into(), vec![1]),
            ])
        });
        let cfg = Config::default();
        let s = run(&[f], None, Some(&m), &cfg);
        assert_eq!(keys(&s), ["cli/test/flow=flow_apply"]);
        // No file names the type: no mapped test runs it.
        USERS.with(|u| *u.borrow_mut() = Some(Vec::new()));
        assert!(keys(&run(&[f], None, Some(&m), &cfg)).is_empty());
        USERS.with(|u| *u.borrow_mut() = None);
        assert_eq!(keys(&run(&[f], None, Some(&m), &cfg)).len(), 4);
    }

    #[test]
    fn a_rule_marked_only_replaces_the_package_of_a_file_that_is_not_rust() {
        let cfg = Config {
            also: vec![crate::config::Also {
                paths: vec!["crates/cli/sdk.pin".into()],
                tests: vec!["api/test/keys::pinned".into()],
                only: true,
            }],
            ..Config::default()
        };
        let s = run(&["crates/cli/sdk.pin"], None, None, &cfg);
        assert_eq!(keys(&s), ["api/test/keys=pinned"]);
    }

    #[test]
    fn a_file_the_map_does_not_know_uses_its_dependents_tests_or_its_package() {
        let m = map();
        let f = "crates/api/src/model.rs";
        let s = run(&[f], None, Some(&m), &Config::default());
        assert_eq!(keys(&s).len(), 4, "whole package: {:?}", keys(&s));
        let g = Deps(vec![("crates/api/src/rest.rs", "crates/api/src/model.rs")]);
        let s = run(&[f], Some(&g), Some(&m), &Config::default());
        assert_eq!(
            keys(&s),
            [
                "api/test/grants=grant_is_listed",
                "cli/test/flow=flow_apply"
            ]
        );
        // Dependents the map does not know either: the package again.
        let g = Deps(vec![("crates/api/src/other.rs", "crates/api/src/model.rs")]);
        assert_eq!(
            keys(&run(&[f], Some(&g), Some(&m), &Config::default())).len(),
            4
        );
    }

    #[test]
    fn without_a_map_the_graph_adds_tests_of_other_packages() {
        let g = Deps(vec![
            ("crates/cli/tests/flow.rs", "crates/api/src/ops.rs"),
            ("crates/cli/src/cmd.rs", "crates/api/src/ops.rs"),
            ("crates/cli/src/plain.rs", "crates/api/src/ops.rs"),
        ]);
        let s = run(
            &["crates/api/src/ops.rs"],
            Some(&g),
            None,
            &Config::default(),
        );
        assert_eq!(
            keys(&s),
            [
                "api/lib/api=*",
                "api/test/grants=*",
                "api/test/it=*",
                "api/test/keys=*",
                "cli/bin/cli=cmd::",
                "cli/test/flow=*"
            ]
        );
    }

    #[test]
    fn widening_and_ignoring_follow_the_configuration() {
        let mut cfg = Config::default();
        cfg.ignore.push("docs/**".into());
        cfg.widen.package.push("**/migrations/**".into());
        let m = map();
        let s = run(
            &["docs/DEV.md", "scripts/x.sh", "crates/api/migrations/1.sql"],
            None,
            Some(&m),
            &cfg,
        );
        assert_eq!(keys(&s).len(), 4);
        assert!(keys(&s).iter().all(|k| k.starts_with("api/")));
        assert_eq!(s.skipped.len(), 2);
        let s = run(&["Cargo.lock"], None, Some(&m), &cfg);
        assert_eq!(keys(&s).len(), 6, "every target of every package");
    }

    #[test]
    fn a_rule_adds_tests_for_paths_of_another_package_or_of_none() {
        let cfg = Config {
            also: vec![crate::config::Also {
                paths: vec![
                    "docs/openapi.json".into(),
                    "crates/cli/migrations/**".into(),
                ],
                tests: vec!["api/test/keys".into()],
                only: false,
            }],
            ..Config::default()
        };
        let s = run(&["docs/openapi.json"], None, None, &cfg);
        assert_eq!(keys(&s), ["api/test/keys=*"]);
        assert!(s.skipped.is_empty());
        let s = run(&["crates/cli/migrations/1.sql"], None, None, &cfg);
        assert_eq!(
            keys(&s),
            ["api/test/keys=*", "cli/bin/cli=*", "cli/test/flow=*"]
        );
    }

    #[test]
    fn always_adds_targets_and_reports_what_it_cannot_find() {
        let cfg = Config {
            always: [
                "api/test/keys",
                "api/lib::ops::",
                "api/test/missing",
                "nope",
            ]
            .map(String::from)
            .into(),
            ..Config::default()
        };
        let s = run(&["crates/cli/tests/flow.rs"], None, None, &cfg);
        assert_eq!(
            keys(&s),
            ["api/lib/api=ops::", "api/test/keys=*", "cli/test/flow=*"]
        );
        assert_eq!(s.errors.len(), 2);
    }

    #[test]
    fn changed_lines_narrow_to_the_tests_that_executed_them() {
        let m = map();
        let change = |start, count| Change {
            start,
            count,
            trivial: false,
            declares: false,
            new_fn: false,
            new_count: 0,
            doc: false,
        };
        let f = "crates/api/src/rest.rs";
        // Lines 12-13: only the CLI test ran them.
        let s = run_with(&[f], None, Some(&m), &Config::default(), &|_| {
            Some(vec![change(12, 2)])
        });
        assert_eq!(keys(&s), ["cli/test/flow=flow_apply"]);
        // Lines 6-7: both.
        let s = run_with(&[f], None, Some(&m), &Config::default(), &|_| {
            Some(vec![change(6, 2)])
        });
        assert_eq!(
            keys(&s),
            [
                "api/test/grants=grant_is_listed",
                "cli/test/flow=flow_apply"
            ]
        );
        // A declaration: every test that ran the file.
        let decl = Change {
            declares: true,
            ..change(12, 1)
        };
        let s = run_with(&[f], None, Some(&m), &Config::default(), &|_| {
            Some(vec![decl.clone()])
        });
        assert_eq!(keys(&s).len(), 2);
        // Only comments changed: nothing at all.
        let trivial = Change {
            trivial: true,
            ..change(12, 1)
        };
        let s = run_with(&[f], None, Some(&m), &Config::default(), &|_| {
            Some(vec![trivial.clone()])
        });
        assert!(keys(&s).is_empty(), "{:?}", keys(&s));
        assert!(s.doc.is_empty(), "{:?}", s.doc);
        assert_eq!(s.skipped.len(), 1);
        // A doc comment changed: the doc tests of the package, nothing else.
        let doc = Change {
            doc: true,
            ..trivial.clone()
        };
        let s = run_with(&[f], None, Some(&m), &Config::default(), &|_| {
            Some(vec![doc.clone()])
        });
        assert!(keys(&s).is_empty(), "{:?}", keys(&s));
        assert!(s.doc.contains_key("api"));
    }

    #[test]
    fn a_test_that_failed_while_mapped_runs_whenever_its_package_or_a_dependency_changes() {
        let mut m = map();
        m.failed = vec![2]; // cli/test/flow::flow_apply
        let change = Change {
            start: 2,
            count: 1,
            trivial: false,
            declares: false,
            new_fn: false,
            new_count: 0,
            doc: false,
        };
        // Line 2 of rest.rs: only the grants test ran it, but cli depends on api.
        let s = run_with(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
            &|_| Some(vec![change.clone()]),
        );
        assert_eq!(
            keys(&s),
            [
                "api/test/grants=grant_is_listed",
                "cli/test/flow=flow_apply"
            ]
        );
        // A failed test of api is not pulled in by a change in cli.
        m.failed = vec![0];
        let s = run(
            &["crates/cli/src/plain.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert!(
            keys(&s).iter().all(|k| k.starts_with("cli/")),
            "{:?}",
            keys(&s)
        );
    }

    #[test]
    fn test_code_changed_since_the_map_was_built_runs_with_its_package_and_dependencies() {
        let m = map();
        let change = Change {
            start: 2,
            count: 1,
            trivial: false,
            declares: false,
            new_fn: false,
            new_count: 0,
            doc: false,
        };
        // Since the map: a test was added to api's keys target and to cli's
        // flow target; a helper without tests and a document changed too.
        SINCE.with(|s| {
            *s.borrow_mut() = [
                "crates/api/tests/keys.rs",
                "crates/cli/tests/flow.rs",
                "crates/api/src/plain.rs",
                "docs/x.md",
            ]
            .map(String::from)
            .into()
        });
        // Line 2 of rest.rs: the map knows only the grants test for it.
        let s = run_with(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
            &|_| Some(vec![change.clone()]),
        );
        assert_eq!(
            keys(&s),
            [
                "api/test/grants=grant_is_listed",
                "api/test/keys=*",
                "cli/test/flow=*"
            ]
        );
        // A change in cli does not pull in api's test file.
        let s = run(
            &["crates/cli/src/plain.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        assert!(
            keys(&s).iter().all(|k| k.starts_with("cli/")),
            "{:?}",
            keys(&s)
        );
        SINCE.with(|s| s.borrow_mut().clear());
    }

    thread_local! {
        static NAMES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn of_test_code_changed_since_the_map_only_the_tests_it_does_not_know_run() {
        let m = map();
        SINCE.with(|s| *s.borrow_mut() = vec!["crates/api/tests/grants.rs".to_owned()]);
        NAMES.with(|n| {
            *n.borrow_mut() = Some(vec!["grant_is_listed".into(), "grant_is_new".into()])
        });
        let change = Change {
            start: 12,
            count: 1,
            trivial: false,
            declares: false,
            new_fn: false,
            new_count: 1,
            doc: false,
        };
        // Line 12 of rest.rs: only cli's flow test ran it.
        let s = run_with(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
            &|_| Some(vec![change.clone()]),
        );
        assert_eq!(
            keys(&s),
            ["api/test/grants=grant_is_new", "cli/test/flow=flow_apply"]
        );
        SINCE.with(|s| s.borrow_mut().clear());
        NAMES.with(|n| *n.borrow_mut() = None);
    }

    #[test]
    fn with_other_packages_off_a_change_selects_only_tests_of_its_own_package() {
        let mut m = map();
        m.failed = vec![2]; // cli/test/flow::flow_apply
        let mut cfg = Config::default();
        cfg.map.other_packages = false;
        SINCE.with(|s| *s.borrow_mut() = vec!["crates/cli/tests/flow.rs".to_owned()]);
        // rest.rs was run by a test of api and one of cli.
        let s = run(&["crates/api/src/rest.rs"], None, Some(&m), &cfg);
        assert_eq!(keys(&s), ["api/test/grants=grant_is_listed"]);
        SINCE.with(|s| s.borrow_mut().clear());
    }

    #[test]
    fn new_files_added_manifest_lines_and_snapshots_select_little() {
        let m = map();
        let cfg = Config::default();
        let whole_file = Change {
            start: 0,
            count: 0,
            new_count: 40,
            doc: false,
            trivial: false,
            declares: true,
            new_fn: false,
        };
        // A source file that is new since the map: nothing by itself.
        let s = run_with(
            &["crates/api/src/brand_new.rs"],
            None,
            Some(&m),
            &cfg,
            &|_| Some(vec![whole_file.clone()]),
        );
        assert!(keys(&s).is_empty(), "{:?}", keys(&s));
        // Lines added to a manifest: nothing; a changed line: the package.
        let added = Change {
            start: 12,
            count: 0,
            new_count: 1,
            doc: false,
            trivial: false,
            declares: false,
            new_fn: false,
        };
        let s = run_with(&["crates/api/Cargo.toml"], None, Some(&m), &cfg, &|_| {
            Some(vec![added.clone()])
        });
        assert!(
            keys(&s).is_empty() && s.skipped.len() == 1,
            "{:?}",
            keys(&s)
        );
        let edited = Change {
            count: 1,
            ..added.clone()
        };
        let s = run_with(&["crates/api/Cargo.toml"], None, Some(&m), &cfg, &|_| {
            Some(vec![edited.clone()])
        });
        assert_eq!(keys(&s).len(), 4);
        // A snapshot belongs to one test target, and to one module of a
        // target that has modules.
        let s = run(
            &["crates/api/tests/snapshots/keys__rotation.snap"],
            None,
            Some(&m),
            &cfg,
        );
        assert_eq!(keys(&s), ["api/test/keys=*"]);
        let s = run(
            &["crates/api/tests/it/snapshots/it__invitations__accept.snap"],
            None,
            Some(&m),
            &cfg,
        );
        assert_eq!(keys(&s), ["api/test/it=invitations::"]);
        let s = run(
            &["crates/api/tests/snapshots/unknown__x.snap"],
            None,
            Some(&m),
            &cfg,
        );
        assert_eq!(keys(&s).len(), 3, "every test target of the package");
    }

    #[test]
    fn many_selected_tests_never_become_the_whole_target() {
        let tests: Vec<String> = (0..=400)
            .map(|i| format!("api/test/grants::t{i}"))
            .collect();
        let m = Map {
            version: 2,
            commit: "c".into(),
            targets: map().targets,
            files: [(
                "crates/api/src/rest.rs".to_owned(),
                crate::map::FileCov {
                    exec: vec![1, 9],
                    tests: (0..tests.len() as u32).map(|i| (i, vec![1, 9])).collect(),
                },
            )]
            .into(),
            tests,
            failed: Vec::new(),
        };
        let s = run(
            &["crates/api/src/rest.rs"],
            None,
            Some(&m),
            &Config::default(),
        );
        let k = keys(&s);
        assert!(k.iter().all(|k| !k.ends_with("=*")), "{k:?}");
        let e = s.targets.values().next().unwrap();
        assert!(!e.all);
        assert_eq!(e.filters.len(), 401);
    }
}
