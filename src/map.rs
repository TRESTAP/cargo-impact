//! The coverage map: for each source file, the tests that executed it when
//! the map was built. Built on the base branch (`cargo impact map build`).
//!
//! A test is named `PACKAGE/KIND/TARGET::TEST`, for example
//! `trestap-api/test/invitations::invite_list_accept` or
//! `trestap-api/lib/trestap_api::fair::tests::a_freed_place_goes_to_the_poorest`
//! (TARGET is the target's name, TEST the name `cargo test` prints).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::workspace::Kind;

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Map {
    pub version: u32,
    /// The commit the map was built at.
    pub commit: String,
    /// The test targets the map was built from, as `PACKAGE/KIND/TARGET`.
    /// What a target outside this list runs is unknown.
    #[serde(default)]
    pub targets: Vec<String>,
    pub tests: Vec<String>,
    /// File path to indexes into `tests`.
    pub files: BTreeMap<String, Vec<u32>>,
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

impl Map {
    pub fn load(path: &Path) -> Result<Option<Map>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let map: Map =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if map.version != VERSION {
            return Err(format!(
                "{}: version {} (this tool reads version {VERSION}); rebuild the map",
                path.display(),
                map.version
            ));
        }
        Ok(Some(map))
    }

    pub fn target_id(package: &str, kind: Kind, target: &str) -> String {
        format!("{package}/{}/{target}", kind.as_str())
    }

    pub fn has_target(&self, package: &str, kind: Kind, target: &str) -> bool {
        let id = Map::target_id(package, kind, target);
        self.targets.contains(&id)
    }

    /// The tests that executed `file`; `None` when the map has no entry.
    pub fn tests_for(&self, file: &str) -> Option<Vec<TestId<'_>>> {
        let idx = self.files.get(file)?;
        Some(
            idx.iter()
                .filter_map(|i| self.tests.get(*i as usize))
                .filter_map(|t| TestId::parse(t))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_file_without_an_entry_is_none() {
        let map: Map = serde_json::from_str(
            r#"{"version":1,"commit":"c","tests":["a/test/t::x","a/test/t::y"],"files":{"a/src/lib.rs":[1]}}"#,
        )
        .unwrap();
        assert_eq!(map.tests_for("a/src/lib.rs").unwrap()[0].test, "y");
        assert!(map.tests_for("a/src/other.rs").is_none());
    }
}
