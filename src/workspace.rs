//! The packages and test-bearing targets of the Cargo workspace, with paths
//! relative to the repository root.

use std::path::Path;
use std::process::Command;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Lib,
    Bin,
    Test,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Lib => "lib",
            Kind::Bin => "bin",
            Kind::Test => "test",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "lib" => Some(Kind::Lib),
            "bin" => Some(Kind::Bin),
            "test" => Some(Kind::Test),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: Kind,
    pub name: String,
    /// The target's root source file.
    pub src: String,
}

impl Target {
    /// The directory of the root source file.
    pub fn dir(&self) -> &str {
        parent(&self.src)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    /// The manifest's directory; empty for a package at the repository root.
    pub dir: String,
    pub targets: Vec<Target>,
}

impl Package {
    pub fn owns(&self, path: &str) -> bool {
        self.dir.is_empty() || under(path, &self.dir)
    }

    pub fn tests_dir(&self) -> String {
        join(&self.dir, "tests")
    }

    pub fn has_lib(&self) -> bool {
        self.targets.iter().any(|t| t.kind == Kind::Lib)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Workspace {
    pub packages: Vec<Package>,
}

impl Workspace {
    /// The package whose directory is the longest prefix of `path`.
    pub fn owner(&self, path: &str) -> Option<&Package> {
        self.packages
            .iter()
            .filter(|p| p.owns(path))
            .max_by_key(|p| p.dir.len())
    }

    pub fn package(&self, name: &str) -> Option<&Package> {
        self.packages.iter().find(|p| p.name == name)
    }

    /// Reads the workspace with `cargo metadata`, run at `root`.
    pub fn load(root: &Path) -> Result<Workspace, String> {
        let out = Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(root)
            .output()
            .map_err(|e| format!("cargo metadata: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        Workspace::from_metadata(&out.stdout, &root)
    }

    pub fn from_metadata(json: &[u8], root: &Path) -> Result<Workspace, String> {
        let meta: serde_json::Value =
            serde_json::from_slice(json).map_err(|e| format!("cargo metadata: {e}"))?;
        let rel = |abs: &str| -> Option<String> {
            let p = Path::new(abs);
            let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let r = p.strip_prefix(root).ok()?;
            Some(r.to_string_lossy().replace('\\', "/"))
        };
        let mut packages = Vec::new();
        for p in meta["packages"].as_array().into_iter().flatten() {
            let (Some(name), Some(manifest)) = (p["name"].as_str(), p["manifest_path"].as_str())
            else {
                continue;
            };
            // A package outside the repository (a path dependency made a
            // member) has no files a diff of this repository can name.
            let Some(manifest) = rel(manifest) else {
                continue;
            };
            let mut targets = Vec::new();
            for t in p["targets"].as_array().into_iter().flatten() {
                if t["test"].as_bool() == Some(false) {
                    continue;
                }
                let kinds: Vec<&str> = t["kind"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|k| k.as_str())
                    .collect();
                let kind = if kinds.contains(&"test") {
                    Kind::Test
                } else if kinds.contains(&"bin") {
                    Kind::Bin
                } else if kinds.iter().any(|k| {
                    matches!(
                        *k,
                        "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
                    )
                }) {
                    Kind::Lib
                } else {
                    continue;
                };
                let (Some(tname), Some(src)) = (t["name"].as_str(), t["src_path"].as_str()) else {
                    continue;
                };
                let Some(src) = rel(src) else { continue };
                targets.push(Target {
                    kind,
                    name: tname.to_owned(),
                    src,
                });
            }
            targets.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
            packages.push(Package {
                name: name.to_owned(),
                dir: parent(&manifest).to_owned(),
                targets,
            });
        }
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Workspace { packages })
    }
}

/// The directory part of a relative path; empty when there is none.
pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Whether `path` is inside directory `dir` (not the directory itself).
pub fn under(path: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// The module path of `file` below the target rooted in directory `root_dir`:
/// `a/b.rs` and `a/b/mod.rs` give `a::b`. `None` for the root's own files
/// (`lib.rs`, `main.rs`, `mod.rs` directly in the root) and files outside.
pub fn module_path(root_dir: &str, file: &str) -> Option<String> {
    if !under(file, root_dir) {
        return None;
    }
    let rel = if root_dir.is_empty() {
        file
    } else {
        &file[root_dir.len() + 1..]
    };
    let rel = rel.strip_suffix(".rs")?;
    let mut parts: Vec<&str> = rel.split('/').collect();
    if parts.last() == Some(&"mod") {
        parts.pop();
    }
    if parts.is_empty() || (parts.len() == 1 && matches!(parts[0], "lib" | "main")) {
        return None;
    }
    Some(parts.join("::"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_paths_follow_the_file_layout() {
        assert_eq!(
            module_path("c/src", "c/src/a/b.rs").as_deref(),
            Some("a::b")
        );
        assert_eq!(module_path("c/src", "c/src/a/mod.rs").as_deref(), Some("a"));
        assert_eq!(module_path("c/src", "c/src/lib.rs"), None);
        assert_eq!(module_path("c/src", "c/tests/x.rs"), None);
        assert_eq!(
            module_path("c/tests/it", "c/tests/it/invitations.rs").as_deref(),
            Some("invitations")
        );
        assert_eq!(module_path("", "src/a.rs").as_deref(), Some("src::a"));
    }

    #[test]
    fn the_longest_package_directory_owns_a_file() {
        let ws = Workspace {
            packages: vec![
                Package {
                    name: "root".into(),
                    dir: String::new(),
                    targets: vec![],
                },
                Package {
                    name: "a".into(),
                    dir: "crates/a".into(),
                    targets: vec![],
                },
                Package {
                    name: "ab".into(),
                    dir: "crates/ab".into(),
                    targets: vec![],
                },
            ],
        };
        assert_eq!(ws.owner("crates/a/src/x.rs").unwrap().name, "a");
        assert_eq!(ws.owner("crates/ab/src/x.rs").unwrap().name, "ab");
        assert_eq!(ws.owner("docs/x.md").unwrap().name, "root");
    }

    #[test]
    fn metadata_gives_relative_paths_and_test_bearing_targets() {
        let json = br#"{"packages":[{"name":"api","manifest_path":"/r/crates/api/Cargo.toml","targets":[
            {"kind":["lib"],"name":"api","src_path":"/r/crates/api/src/lib.rs","test":true},
            {"kind":["test"],"name":"grants","src_path":"/r/crates/api/tests/grants.rs","test":true},
            {"kind":["bench"],"name":"b","src_path":"/r/crates/api/benches/b.rs","test":false},
            {"kind":["custom-build"],"name":"build-script-build","src_path":"/r/crates/api/build.rs","test":false}]}]}"#;
        let ws = Workspace::from_metadata(json, Path::new("/r")).unwrap();
        let p = &ws.packages[0];
        assert_eq!(p.dir, "crates/api");
        assert_eq!(p.targets.len(), 2);
        assert_eq!(p.targets[1].src, "crates/api/tests/grants.rs");
        assert_eq!(p.targets[1].dir(), "crates/api/tests");
    }
}
