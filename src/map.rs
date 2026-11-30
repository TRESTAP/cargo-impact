//! The coverage map: for each source file, the tests that executed it when
//! the map was built, and which of its lines each one executed. Built on the
//! base branch (`cargo impact map build`).
//!
//! A test is named `PACKAGE/KIND/TARGET::TEST`, for example
//! `trestap-api/test/invitations::invite_list_accept` or
//! `trestap-api/lib/trestap_api::fair::tests::a_freed_place_goes_to_the_poorest`
//! (TARGET is the target's name, TEST the name `cargo test` prints).
//!
//! Lines are kept as flat lists of inclusive ranges: `[3, 5, 9, 9]` is lines
//! 3 to 5 and line 9.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::workspace::Kind;

pub const VERSION: u32 = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Map {
    pub version: u32,
    /// The commit the map was built at; line numbers are that commit's.
    pub commit: String,
    /// The test targets the map was built from, as `PACKAGE/KIND/TARGET`.
    /// What a target outside this list runs is unknown.
    #[serde(default)]
    pub targets: Vec<String>,
    pub tests: Vec<String>,
    /// Indexes of tests that did not pass while the map was built. What they
    /// would have executed after the failure is unknown.
    #[serde(default)]
    pub failed: Vec<u32>,
    pub files: BTreeMap<String, FileCov>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCov {
    /// The lines that hold executable code.
    pub exec: Vec<u32>,
    /// Each test that executed the file (index into `tests`) with the lines
    /// it executed.
    pub tests: Vec<(u32, Vec<u32>)>,
}

/// One changed place of a file, in the line numbers of the map's commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The first old line replaced or removed; for an insertion, the old
    /// line it comes after (0: at the top).
    pub start: u32,
    /// How many old lines were replaced or removed; 0 for an insertion.
    pub count: u32,
    /// Only blank lines and comments differ.
    pub trivial: bool,
    /// A changed line declares something (a type, an impl, an attribute, an
    /// import...): what that affects cannot be read from executed lines.
    pub declares: bool,
    /// The new lines begin a function. Inserted where no code is (between
    /// items), that is a new function, which only other changes can reach.
    pub new_fn: bool,
    /// How many lines the change put in the place of the old ones.
    pub new_count: u32,
    /// A changed line is a doc comment (`///`, `//!`): it may hold a doc
    /// test.
    pub doc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestId<'a> {
    pub package: &'a str,
    pub kind: Kind,
    pub target: &'a str,
    pub test: &'a str,
}

impl<'a> TestId<'a> {
    pub fn parse(s: &'a str) -> Option<TestId<'a>> {
        let (package, rest) = s.split_once('/')?;
        let (kind, rest) = rest.split_once('/')?;
        let (target, test) = rest.split_once("::")?;
        Some(TestId {
            package,
            kind: Kind::parse(kind)?,
            target,
            test,
        })
    }
}

/// Sorted line numbers as a flat list of inclusive ranges.
pub fn ranges(lines: &BTreeSet<u32>) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for &l in lines {
        match out.last_mut() {
            Some(end) if *end + 1 == l => *end = l,
            _ => out.extend([l, l]),
        }
    }
    out
}

/// The lines of a flat range list.
pub fn lines(ranges: &[u32]) -> impl Iterator<Item = u32> + '_ {
    ranges.chunks_exact(2).flat_map(|r| r[0]..=r[1])
}

/// Whether any line of `from..=to` is in the flat range list.
pub fn overlaps(ranges: &[u32], from: u32, to: u32) -> bool {
    ranges.chunks_exact(2).any(|r| r[0] <= to && from <= r[1])
}

/// Lines of a file's old text as lines of its new text: lines after a change
/// move by what the change added or removed, lines a change replaced or
/// removed are dropped.
pub fn translate(old: &[u32], changes: &[Change]) -> Vec<u32> {
    let mut sorted: Vec<&Change> = changes.iter().collect();
    sorted.sort_by_key(|c| (c.start, c.count));
    let mut out = BTreeSet::new();
    'line: for l in lines(old) {
        let mut delta: i64 = 0;
        for c in &sorted {
            if c.start > l {
                break;
            }
            if c.count == 0 {
                // An insertion after line `start`: nothing for that line.
                if c.start < l {
                    delta += i64::from(c.new_count);
                }
            } else if c.start + c.count - 1 < l {
                delta += i64::from(c.new_count) - i64::from(c.count);
            } else {
                continue 'line;
            }
        }
        out.insert((i64::from(l) + delta) as u32);
    }
    ranges(&out)
}

/// The last line at or before `line`, and the first at or after it.
fn nearest(ranges: &[u32], line: u32) -> (Option<u32>, Option<u32>) {
    let mut before = None;
    let mut after = None;
    for r in ranges.chunks_exact(2) {
        if r[0] <= line {
            before = Some(r[1].min(line));
        }
        if after.is_none() && r[1] >= line {
            after = Some(r[0].max(line));
        }
    }
    (before, after)
}

impl FileCov {
    /// The tests (indexes) a set of changes can affect; `None` when that
    /// cannot be told from lines and every test that executed the file must
    /// run.
    pub fn affected(&self, changes: &[Change]) -> Option<BTreeSet<u32>> {
        let mut out = BTreeSet::new();
        for c in changes {
            if c.trivial {
                continue;
            }
            if c.declares {
                return None;
            }
            // The lines whose execution means "this test passes through the
            // changed place".
            let spans: Vec<(u32, u32)> = if c.count > 0 {
                let (from, to) = (c.start, c.start + c.count - 1);
                if !overlaps(&self.exec, from, to) {
                    // Changed lines without executable code and not a
                    // comment: not something executed lines can answer.
                    return None;
                }
                vec![(from, to)]
            } else if overlaps(&self.exec, c.start, c.start + 1) {
                // New lines inside code, between `start` and `start + 1`: a
                // test passes there if it executed the code just before or
                // just after.
                let (before, _) = nearest(&self.exec, c.start);
                let (_, after) = nearest(&self.exec, c.start + 1);
                before.into_iter().chain(after).map(|l| (l, l)).collect()
            } else if c.new_fn {
                continue;
            } else {
                // New lines where no code is, and not a function: a field, a
                // variant, a constant.
                return None;
            };
            if spans.is_empty() {
                return None;
            }
            for (test, hit) in &self.tests {
                if spans.iter().any(|(a, b)| overlaps(hit, *a, *b)) {
                    out.insert(*test);
                }
            }
        }
        Some(out)
    }
}

/// What `Map::tests_for_changes` found.
pub struct Affected<'a> {
    pub tests: Vec<TestId<'a>>,
    /// The answer came from changed lines; otherwise it is every test that
    /// executed the file.
    pub by_line: bool,
}

impl Map {
    /// `Ok(None)` when there is no file; `Err` for a file this version
    /// cannot read (the caller goes on without a map).
    pub fn load(path: &Path) -> Result<Option<Map>, String> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        #[derive(Deserialize)]
        struct Head {
            version: u32,
        }
        let head: Head =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        if head.version != VERSION {
            return Err(format!(
                "{} has version {} (this tool reads version {VERSION}): rebuild it",
                path.display(),
                head.version
            ));
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn target_id(package: &str, kind: Kind, target: &str) -> String {
        format!("{package}/{}/{target}", kind.as_str())
    }

    pub fn has_target(&self, package: &str, kind: Kind, target: &str) -> bool {
        let id = Map::target_id(package, kind, target);
        self.targets.contains(&id)
    }

    fn ids<'a>(&'a self, indexes: impl Iterator<Item = u32>) -> Vec<TestId<'a>> {
        indexes
            .filter_map(|i| self.tests.get(i as usize))
            .filter_map(|t| TestId::parse(t))
            .collect()
    }

    /// The tests that executed `file`; `None` when the map has no entry.
    pub fn tests_for(&self, file: &str) -> Option<Vec<TestId<'_>>> {
        let f = self.files.get(file)?;
        Some(self.ids(f.tests.iter().map(|(i, _)| *i)))
    }

    /// The tests that executed one of `lines` of `file`, or one of the three
    /// lines after it (a signature ends where its body begins); `None` when
    /// the map has no entry for the file.
    pub fn tests_at(&self, file: &str, lines: &[u32]) -> Option<Vec<TestId<'_>>> {
        let f = self.files.get(file)?;
        let hit = f
            .tests
            .iter()
            .filter(|(_, ran)| lines.iter().any(|l| overlaps(ran, *l, *l + 3)))
            .map(|(i, _)| *i);
        Some(self.ids(hit))
    }

    /// The tests that `changes` of `file` can affect; without changes
    /// (unknown), or when lines cannot answer, every test that executed the
    /// file. `None` when the map has no entry for the file.
    pub fn tests_for_changes(
        &self,
        file: &str,
        changes: Option<&[Change]>,
    ) -> Option<Affected<'_>> {
        let f = self.files.get(file)?;
        match changes.and_then(|c| f.affected(c)) {
            Some(tests) => Some(Affected {
                tests: self.ids(tests.into_iter()),
                by_line: true,
            }),
            None => Some(Affected {
                tests: self.ids(f.tests.iter().map(|(i, _)| *i)),
                by_line: false,
            }),
        }
    }

    /// The tests that did not pass while the map was built.
    pub fn failed_tests(&self) -> Vec<TestId<'_>> {
        self.ids(self.failed.iter().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(start: u32, count: u32) -> Change {
        Change {
            start,
            count,
            trivial: false,
            declares: false,
            new_fn: false,
            new_count: 0,
            doc: false,
        }
    }

    /// Lines 10-20 are a handler only test 0 runs, 30-40 one only test 1
    /// runs, 50-52 set-up both run; 1-9 and the gaps hold no code.
    fn file() -> FileCov {
        FileCov {
            exec: vec![10, 20, 30, 40, 50, 52],
            tests: vec![(0, vec![10, 20, 50, 52]), (1, vec![30, 35, 50, 52])],
        }
    }

    fn affected(changes: &[Change]) -> Option<Vec<u32>> {
        file().affected(changes).map(|s| s.into_iter().collect())
    }

    #[test]
    fn test_ids_parse() {
        let t = TestId::parse("trestap-api/lib/trestap_api::fair::tests::places").unwrap();
        assert_eq!(
            (t.package, t.kind, t.target, t.test),
            (
                "trestap-api",
                Kind::Lib,
                "trestap_api",
                "fair::tests::places"
            )
        );
        assert!(TestId::parse("trestap-api/bench/x::y").is_none());
        assert!(TestId::parse("nothing").is_none());
    }

    #[test]
    fn ranges_round_trip() {
        let set: BTreeSet<u32> = [3, 4, 5, 9, 11, 12].into();
        let r = ranges(&set);
        assert_eq!(r, [3, 5, 9, 9, 11, 12]);
        assert_eq!(lines(&r).collect::<BTreeSet<u32>>(), set);
        assert!(
            overlaps(&r, 5, 8)
                && overlaps(&r, 1, 3)
                && !overlaps(&r, 6, 8)
                && !overlaps(&r, 13, 99)
        );
    }

    #[test]
    fn lines_move_with_the_changes_before_them_and_changed_lines_go() {
        let c = |start, count, new_count| Change {
            new_count,
            doc: false,
            ..change(start, count)
        };
        // Lines 1-10; two lines inserted after 3, lines 6-7 replaced by one.
        let changes = [c(6, 2, 1), c(3, 0, 2)];
        assert_eq!(translate(&[1, 10], &changes), [1, 3, 6, 7, 9, 11]);
        // 1-3 stay, 4-5 move to 6-7, 6-7 are gone, 8-10 move to 9-11.
        assert_eq!(translate(&[6, 7], &changes), [] as [u32; 0]);
        assert_eq!(translate(&[4, 4, 8, 8], &changes), [6, 6, 9, 9]);
        // A removal, and an insertion at the top of the file.
        assert_eq!(translate(&[1, 5], &[c(2, 2, 0)]), [1, 3]);
        assert_eq!(translate(&[1, 2], &[c(0, 0, 3)]), [4, 5]);
        assert_eq!(translate(&[1, 2], &[]), [1, 2]);
        // An insertion after a line and a replacement of that same line.
        assert_eq!(translate(&[5, 6], &[c(5, 0, 2), c(5, 1, 1)]), [8, 8]);
    }

    #[test]
    fn a_changed_line_selects_the_tests_that_executed_it() {
        assert_eq!(affected(&[change(12, 2)]), Some(vec![0]));
        assert_eq!(affected(&[change(33, 1)]), Some(vec![1]));
        assert_eq!(affected(&[change(51, 1)]), Some(vec![0, 1]));
        assert_eq!(affected(&[change(12, 1), change(33, 1)]), Some(vec![0, 1]));
        // Executable, but no test ran it: nothing to run for it.
        assert_eq!(affected(&[change(38, 2)]), Some(vec![]));
    }

    #[test]
    fn an_insertion_selects_the_tests_that_pass_either_side_of_it() {
        // After line 15, inside the first handler.
        assert_eq!(affected(&[change(15, 0)]), Some(vec![0]));
        // Right after the first handler's last line: the code before it
        // (test 0) and the next code after it (test 1).
        assert_eq!(affected(&[change(20, 0)]), Some(vec![0, 1]));
        // Between the handlers, where no code is: a new function there is
        // reached only through other changes; anything else is unknown.
        let new_fn = Change {
            new_fn: true,
            ..change(25, 0)
        };
        assert_eq!(affected(&[new_fn]), Some(vec![]));
        assert_eq!(affected(&[change(25, 0)]), None);
        assert_eq!(affected(&[change(0, 0)]), None);
    }

    #[test]
    fn what_lines_cannot_answer_falls_back_to_the_whole_file() {
        // Changed lines that hold no executable code (a type, a constant).
        assert_eq!(affected(&[change(3, 2)]), None);
        // A declaration among the changed lines, wherever it is.
        let decl = Change {
            declares: true,
            ..change(12, 1)
        };
        assert_eq!(affected(&[decl]), None);
        // Comments and blank lines change nothing.
        let trivial = Change {
            trivial: true,
            ..change(3, 2)
        };
        assert_eq!(affected(std::slice::from_ref(&trivial)), Some(vec![]));
        assert_eq!(affected(&[trivial, change(33, 1)]), Some(vec![1]));
        // A file with no executable line at all.
        assert_eq!(FileCov::default().affected(&[change(1, 0)]), None);
    }

    #[test]
    fn the_map_answers_by_line_or_by_file() {
        let map = Map {
            version: VERSION,
            tests: vec!["a/test/t::x".into(), "a/test/t::y".into()],
            failed: vec![1],
            files: [("a/src/lib.rs".to_owned(), file())].into(),
            ..Map::default()
        };
        let hit = map
            .tests_for_changes("a/src/lib.rs", Some(&[change(12, 1)]))
            .unwrap();
        assert!(hit.by_line);
        assert_eq!(hit.tests.iter().map(|t| t.test).collect::<Vec<_>>(), ["x"]);
        let all = map.tests_for_changes("a/src/lib.rs", None).unwrap();
        assert!(!all.by_line);
        assert_eq!(all.tests.len(), 2);
        assert_eq!(map.tests_for("a/src/lib.rs").unwrap().len(), 2);
        assert!(map.tests_for_changes("a/src/other.rs", None).is_none());
        assert_eq!(map.failed_tests()[0].test, "y");
    }

    #[test]
    fn a_map_of_another_version_is_refused_with_a_reason() {
        let dir = std::env::temp_dir().join(format!("cargo-impact-mapv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.json");
        std::fs::write(
            &path,
            r#"{"version":1,"commit":"c","tests":[],"files":{"a.rs":[0]}}"#,
        )
        .unwrap();
        assert!(Map::load(&path).unwrap_err().contains("version 1"));
        assert!(Map::load(&dir.join("none.json")).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
