//! The graphify code graph, reduced to "which files depend on this file".
//!
//! graphify writes `graphify-out/graph.json`: nodes carry the file they are
//! defined in, links carry the file the relation was found in. A link found
//! in file E that touches a node of another file F means E depends on F.
//! Names are matched by graphify without type information, so the result
//! has false edges and misses calls it could not resolve (methods on a
//! value, anything reached through a string such as an HTTP path). It is
//! used to add tests, never as the only reason to leave one out.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use crate::config;

pub trait Dependents {
    /// Files that depend on `file`, following at most `depth` steps, each
    /// with the file it depends on directly (the step that reached it).
    fn dependents(&self, file: &str, depth: usize) -> Vec<(String, String)>;
    /// Whether there is a graph to ask: without one, no dependents does not
    /// mean that nothing depends on a file.
    fn known(&self) -> bool {
        true
    }
}

/// A graph that is loaded, and built when it has to be, only when the
/// selection first asks it something: most changes are answered by the
/// coverage map alone, and building the graph takes a minute or two.
pub struct Lazy<'a> {
    root: &'a Path,
    cfg: &'a config::Graph,
    head: &'a str,
    dirty: bool,
    got: std::cell::OnceCell<Result<(Graph, State), String>>,
}

impl<'a> Lazy<'a> {
    pub fn new(root: &'a Path, cfg: &'a config::Graph, head: &'a str, dirty: bool) -> Self {
        Lazy {
            root,
            cfg,
            head,
            dirty,
            got: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> &Result<(Graph, State), String> {
        self.got.get_or_init(|| {
            crate::debug::timed("code graph: load or build", || {
                ensure(self.root, self.cfg, self.head, self.dirty)
            })
        })
    }

    /// What happened, for the report.
    pub fn status(&self) -> String {
        match self.got.get() {
            None => "not needed".to_owned(),
            Some(Ok((_, State::Current))) => "current".to_owned(),
            Some(Ok((_, State::Built))) => "built for this run".to_owned(),
            Some(Err(e)) => format!("not used: {e}"),
        }
    }
}

impl Dependents for Lazy<'_> {
    fn dependents(&self, file: &str, depth: usize) -> Vec<(String, String)> {
        match self.get() {
            Ok((g, _)) => g.dependents(file, depth),
            Err(_) => Vec::new(),
        }
    }

    fn known(&self) -> bool {
        self.get().is_ok()
    }
}

#[derive(Debug, Default)]
pub struct Graph {
    pub built_at_commit: Option<String>,
    /// File to the files that depend on it.
    reverse: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    built_at_commit: Option<String>,
    #[serde(default)]
    nodes: Vec<RawNode>,
    #[serde(default)]
    links: Vec<RawLink>,
}

#[derive(Deserialize)]
struct RawNode {
    id: String,
    #[serde(default)]
    source_file: Option<String>,
}

#[derive(Deserialize)]
struct RawLink {
    source: String,
    target: String,
    #[serde(default)]
    source_file: Option<String>,
}

impl Graph {
    pub fn parse(json: &[u8]) -> Result<Graph, String> {
        let raw: Raw = serde_json::from_slice(json).map_err(|e| e.to_string())?;
        let file_of: HashMap<&str, &str> = raw
            .nodes
            .iter()
            .filter_map(|n| Some((n.id.as_str(), n.source_file.as_deref()?)))
            .filter(|(_, f)| !f.is_empty())
            .collect();
        let mut reverse: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for l in &raw.links {
            let Some(found_in) = l.source_file.as_deref().filter(|f| !f.is_empty()) else {
                continue;
            };
            for end in [&l.source, &l.target] {
                if let Some(defined_in) = file_of.get(end.as_str())
                    && *defined_in != found_in
                {
                    reverse
                        .entry((*defined_in).to_owned())
                        .or_default()
                        .insert(found_in.to_owned());
                }
            }
        }
        Ok(Graph {
            built_at_commit: raw.built_at_commit,
            reverse,
        })
    }

    pub fn load(path: &Path) -> Result<Graph, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Graph::parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }
}

impl Dependents for Graph {
    fn dependents(&self, file: &str, depth: usize) -> Vec<(String, String)> {
        let mut seen: BTreeSet<&str> = BTreeSet::from([file]);
        let mut out = Vec::new();
        let mut frontier = vec![file];
        for _ in 0..depth {
            let mut next = Vec::new();
            for f in frontier {
                for d in self.reverse.get(f).into_iter().flatten() {
                    if seen.insert(d) {
                        out.push((d.clone(), f.to_owned()));
                        next.push(d.as_str());
                    }
                }
            }
            frontier = next;
        }
        out
    }
}

/// What `ensure` did, for the report.
#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Current,
    Built,
}

/// Loads the graph, building it first when there is none, when it was built
/// at another commit than `head`, or when the working tree has changes
/// (`dirty`) the graph cannot have seen. `Err` carries the reason there is
/// no usable graph; the caller then selects without it.
pub fn ensure(
    root: &Path,
    cfg: &config::Graph,
    head: &str,
    dirty: bool,
) -> Result<(Graph, State), String> {
    let path = root.join(&cfg.path);
    if path.is_file() && !dirty {
        // A graph that does not parse is rebuilt, like a missing one.
        if let Ok(g) = Graph::load(&path)
            && g.built_at_commit.as_deref() == Some(head)
        {
            return Ok((g, State::Current));
        }
    }
    let Some((program, args)) = cfg.command.split_first() else {
        return Err("[graph] command is empty".into());
    };
    eprintln!(
        "impact: building the code graph ({})",
        cfg.command.join(" ")
    );
    // The builder's progress goes to stderr: stdout stays this tool's own.
    let out = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("`{program}` is not installed"),
            _ => format!("`{program}`: {e}"),
        })?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        let last = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        return Err(format!(
            "`{}` failed ({}): {last}",
            cfg.command.join(" "),
            out.status
        ));
    }
    if !path.is_file() {
        return Err(format!(
            "`{}` did not write {}",
            cfg.command.join(" "),
            cfg.path
        ));
    }
    Ok((Graph::load(&path)?, State::Built))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: &str = r#"{"built_at_commit":"abc","nodes":[
        {"id":"lib_f","source_file":"a/src/lib.rs"},
        {"id":"mid_g","source_file":"a/src/mid.rs"},
        {"id":"t_x","source_file":"a/tests/t.rs"},
        {"id":"ext","source_file":""}],
      "links":[
        {"source":"mid_g","target":"lib_f","source_file":"a/src/mid.rs","relation":"calls"},
        {"source":"t_x","target":"mid_g","source_file":"a/tests/t.rs","relation":"calls"},
        {"source":"lib_f","target":"t_x","source_file":"a/tests/t.rs","relation":"references"},
        {"source":"t_x","target":"ext","source_file":"a/tests/t.rs","relation":"references"},
        {"source":"lib_f","target":"lib_f","source_file":"a/src/lib.rs","relation":"contains"}]}"#;

    #[test]
    fn the_file_a_link_was_found_in_depends_on_the_other_end() {
        let g = Graph::parse(GRAPH.as_bytes()).unwrap();
        assert_eq!(g.built_at_commit.as_deref(), Some("abc"));
        let one = g.dependents("a/src/mid.rs", 1);
        assert_eq!(
            one,
            [("a/tests/t.rs".to_owned(), "a/src/mid.rs".to_owned())]
        );
        // Whichever end the link names first.
        let lib: Vec<String> = g
            .dependents("a/src/lib.rs", 1)
            .into_iter()
            .map(|d| d.0)
            .collect();
        assert_eq!(lib, ["a/src/mid.rs", "a/tests/t.rs"]);
        assert!(g.dependents("a/tests/t.rs", 3).is_empty());
    }

    #[test]
    fn depth_limits_the_steps() {
        let g = Graph::parse(
            br#"{"nodes":[{"id":"a","source_file":"a.rs"},{"id":"b","source_file":"b.rs"},{"id":"c","source_file":"c.rs"}],
                "links":[{"source":"b","target":"a","source_file":"b.rs"},{"source":"c","target":"b","source_file":"c.rs"}]}"#,
        )
        .unwrap();
        assert_eq!(g.dependents("a.rs", 1).len(), 1);
        assert_eq!(
            g.dependents("a.rs", 2),
            [
                ("b.rs".to_owned(), "a.rs".to_owned()),
                ("c.rs".to_owned(), "b.rs".to_owned())
            ]
        );
        assert!(g.dependents("a.rs", 0).is_empty());
    }
}
