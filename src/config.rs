//! `impact.toml` at the repository root. Every key is optional.

use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The branch whose state counts as tested when a branch has no marker.
    pub base: String,
    /// Tests that run whatever changed: `package`, `package/lib`,
    /// `package/test/NAME`, `package/bin/NAME`, each optionally followed by
    /// `::FILTER`.
    pub always: Vec<String>,
    /// Changed paths that select nothing.
    pub ignore: Vec<String>,
    pub widen: Widen,
    /// Extra tests for changed paths, wherever the paths are: `[[also]]`
    /// tables of `paths` and `tests` (written as in `always`).
    pub also: Vec<Also>,
    pub graph: Graph,
    pub map: Map,
    pub run: Run,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Widen {
    /// A changed path matching one of these selects its whole package.
    pub package: Vec<String>,
    /// A changed path matching one of these selects every package.
    pub workspace: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Also {
    pub paths: Vec<String>,
    pub tests: Vec<String>,
    /// The tests are all that a matching file that is not Rust source
    /// selects: its package does not run whole.
    #[serde(default)]
    pub only: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Graph {
    pub enabled: bool,
    /// The command that builds or updates the graph, run at the repository
    /// root.
    pub command: Vec<String>,
    pub path: String,
    /// How many steps of "depends on" to follow from a changed file.
    pub depth: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Map {
    pub path: String,
    /// A map built more than this many commits before HEAD is not used.
    pub max_age_commits: u32,
    /// Where `map build` keeps its instrumented build.
    pub target_dir: String,
    /// `map build` stops a test that runs longer than this.
    pub test_timeout_secs: u64,
    /// When a file changes, also run whole the test targets the map was not
    /// built from in the packages that depend on the file's package. Off:
    /// only those of the file's own package (other packages' tests are left
    /// to the full suite).
    pub unmapped_users: bool,
    /// Whether a changed file selects the mapped tests of other packages
    /// that executed it. Off: only tests of the file's own package (other
    /// packages' tests are left to the full suite).
    pub other_packages: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Run {
    /// Put in front of every `cargo test` command (a build-slot wrapper, for
    /// example).
    pub wrapper: Vec<String>,
    /// Run after each test target, whatever its result (cleanup of the
    /// linked test binary, for example). Its own failure is ignored.
    pub after_target: Vec<String>,
    /// Run a package's doc tests when the whole package is selected.
    pub doc_tests: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            base: "main".into(),
            always: Vec::new(),
            ignore: strings(&["graphify-out/**", ".impact/**"]),
            widen: Widen::default(),
            also: Vec::new(),
            graph: Graph::default(),
            map: Map::default(),
            run: Run::default(),
        }
    }
}

impl Default for Widen {
    fn default() -> Self {
        Widen {
            package: strings(&["**/build.rs", "**/Cargo.toml"]),
            workspace: strings(&["Cargo.toml", "Cargo.lock", ".cargo/**", "rust-toolchain*"]),
        }
    }
}

impl Default for Graph {
    fn default() -> Self {
        Graph {
            enabled: true,
            command: strings(&["graphify", "update", "."]),
            path: "graphify-out/graph.json".into(),
            depth: 2,
        }
    }
}

impl Default for Map {
    fn default() -> Self {
        Map {
            path: ".impact/map.json".into(),
            max_age_commits: 200,
            target_dir: ".impact/target".into(),
            test_timeout_secs: 600,
            unmapped_users: true,
            other_packages: true,
        }
    }
}

impl Default for Run {
    fn default() -> Self {
        Run {
            wrapper: Vec::new(),
            after_target: Vec::new(),
            doc_tests: true,
        }
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

impl Config {
    /// Reads `impact.toml` under `root`; the defaults when there is none.
    pub fn load(root: &Path) -> Result<Config, String> {
        let path = root.join("impact.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn a_partial_file_keeps_the_other_defaults() {
        let c: Config = toml::from_str(
            "always = [\"api/test/isolation\"]\n[graph]\ndepth = 3\n[run]\nwrapper = [\"scripts/slot.sh\"]\n",
        )
        .unwrap();
        assert_eq!(c.base, "main");
        assert_eq!(c.always, ["api/test/isolation"]);
        assert_eq!(c.graph.depth, 3);
        assert!(c.graph.enabled);
        assert_eq!(c.run.wrapper, ["scripts/slot.sh"]);
        assert!(c.widen.workspace.contains(&"Cargo.lock".to_owned()));
    }

    #[test]
    fn an_unknown_key_is_an_error() {
        assert!(toml::from_str::<Config>("basee = \"main\"\n").is_err());
    }
}
