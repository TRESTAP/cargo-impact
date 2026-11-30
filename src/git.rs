//! What has not been tested yet: the commits since the branch's last tested
//! state, and the files they and the working tree changed.
//!
//! A passing run records HEAD in `refs/impact/tested/<branch>`. The next run
//! starts from that marker, or from the merge base with the base branch
//! (whose state counts as tested), whichever leaves fewer changed files.
//! On the base branch itself only the marker counts.

use std::collections::BTreeSet;

use crate::map::Change;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Repo {
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// The branch's marker of its last passing run.
    Marker(String),
    /// The merge base with the base branch.
    Base(String),
    /// Given with `--since`.
    Given(String),
}

impl Start {
    pub fn commit(&self) -> &str {
        match self {
            Start::Marker(c) | Start::Base(c) | Start::Given(c) => c,
        }
    }

    pub fn describe(&self, base: &str) -> String {
        match self {
            Start::Marker(c) => format!("last tested commit {}", short(c)),
            Start::Base(c) => format!("merge base with {base} {}", short(c)),
            Start::Given(c) => format!("--since {}", short(c)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Untested {
    pub head: String,
    pub branch: Option<String>,
    pub start: Start,
    /// `<short hash> <subject>` of each commit after the start, newest first.
    pub commits: Vec<String>,
    /// Files changed since the start, committed or not, old and new names of
    /// a rename both.
    pub files: Vec<String>,
    /// Files that differ from HEAD in the working tree, untracked ones
    /// included.
    pub uncommitted: Vec<String>,
}

pub fn short(commit: &str) -> &str {
    &commit[..commit.len().min(9)]
}

impl Repo {
    /// The repository containing `dir`.
    pub fn discover(dir: &Path) -> Result<Repo, String> {
        let out = git_in(dir, &["rev-parse", "--show-toplevel"])?;
        Ok(Repo {
            root: PathBuf::from(out.trim()),
        })
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        git_in(&self.root, args)
    }

    fn rev(&self, name: &str) -> Option<String> {
        let spec = format!("{name}^{{commit}}");
        self.git(&["rev-parse", "--verify", "--quiet", &spec])
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub fn head(&self) -> Result<String, String> {
        self.rev("HEAD")
            .ok_or_else(|| "the repository has no commit yet".to_owned())
    }

    pub fn branch(&self) -> Option<String> {
        self.git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub fn marker_ref(branch: &str) -> String {
        format!("refs/impact/tested/{branch}")
    }

    fn is_ancestor(&self, ancestor: &str, of: &str) -> bool {
        self.git(&["merge-base", "--is-ancestor", ancestor, of])
            .is_ok()
    }

    fn zlist(&self, args: &[&str]) -> Result<Vec<String>, String> {
        Ok(self
            .git(args)?
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The files touched by the commits of `from..head` that are not on
    /// `base`; of a merge commit, the files that differ from every parent.
    fn own_files(&self, from: &str, head: &str, base: &str) -> Result<BTreeSet<String>, String> {
        Ok(self
            .git(&[
                "log",
                "--format=",
                "--name-only",
                "--no-renames",
                "-c",
                "-z",
                head,
                "--not",
                from,
                base,
            ])?
            .split(['\0', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn committed(&self, from: &str, head: &str) -> Result<Vec<String>, String> {
        self.zlist(&["diff", "--name-only", "--no-renames", "-z", from, head])
    }

    /// The untested commits and files. `since` overrides the start.
    pub fn untested(&self, base: &str, since: Option<&str>) -> Result<Untested, String> {
        let head = self.head()?;
        let branch = self.branch();
        let mut candidates = Vec::new();
        if let Some(since) = since {
            let c = self
                .rev(since)
                .ok_or_else(|| format!("--since {since}: no such commit"))?;
            candidates.push(Start::Given(c));
        } else {
            if let Some(b) = &branch
                && let Some(m) = self.rev(&Repo::marker_ref(b))
                && self.is_ancestor(&m, &head)
            {
                candidates.push(Start::Marker(m));
            }
            // On the base branch itself the merge base is HEAD and says
            // nothing: there only the marker knows what was tested.
            let on_base = branch.as_deref() == Some(base);
            if !(on_base && !candidates.is_empty())
                && self.rev(base).is_some()
                && let Ok(mb) = self.git(&["merge-base", base, "HEAD"])
            {
                candidates.push(Start::Base(mb.trim().to_owned()));
            }
            if candidates.is_empty() {
                return Err(format!(
                    "nothing to compare with: no branch `{base}` and no tested marker; set `base` in impact.toml or pass --since"
                ));
            }
        }
        // Either start is a tested state; the nearer one leaves less to test.
        let mut best: Option<(Start, Vec<String>)> = None;
        for start in candidates {
            let mut files = self.committed(start.commit(), &head)?;
            // Since the marker the branch may have merged the base branch:
            // what came in with that merge was tested where it was made and
            // is not this branch's work. Only files that the branch's own
            // commits touched (for a merge: what it resolved by hand) count.
            if matches!(start, Start::Marker(_))
                && branch.as_deref() != Some(base)
                && self.rev(base).is_some()
                && let Ok(own) = self.own_files(start.commit(), &head, base)
            {
                files.retain(|f| own.contains(f));
            }
            if best.as_ref().is_none_or(|(_, f)| files.len() < f.len()) {
                best = Some((start, files));
            }
        }
        let (start, committed) = best.expect("at least one candidate");
        let mut files: BTreeSet<String> = committed.into_iter().collect();
        let uncommitted = self.zlist(&["diff", "--name-only", "--no-renames", "-z", "HEAD"])?;
        let untracked = self.zlist(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        let mut uncommitted = uncommitted;
        uncommitted.extend(untracked);
        files.extend(uncommitted.iter().cloned());
        let range = format!("{}..{head}", start.commit());
        let commits = self
            .git(&["log", "--format=%h %s", &range])?
            .lines()
            .map(str::to_owned)
            .collect();
        Ok(Untested {
            head,
            branch,
            start,
            commits,
            files: files.into_iter().collect(),
            uncommitted,
        })
    }

    /// Records `commit` as the branch's tested state.
    pub fn mark(&self, branch: &str, commit: &str) -> Result<(), String> {
        self.git(&["update-ref", &Repo::marker_ref(branch), commit])
            .map(|_| ())
    }

    /// The changed places of `file` between `commit` and the working tree,
    /// in the line numbers `file` has at `commit`. `None` when git cannot
    /// say.
    pub fn changes_since(&self, commit: &str, file: &str) -> Option<Vec<Change>> {
        Some(
            self.hunks_since(commit, file)?
                .into_iter()
                .map(|h| h.change)
                .collect(),
        )
    }

    /// Of the changed places of `file` between `commit` and the working
    /// tree, those that the changes since `start` touch: what a branch did
    /// itself since `start`, in the line numbers of `commit`. The other
    /// places came with commits that `start` already has.
    pub fn own_changes_since(&self, commit: &str, start: &str, file: &str) -> Option<Vec<Change>> {
        let all = self.hunks_since(commit, file)?;
        if commit == start {
            return Some(all.into_iter().map(|h| h.change).collect());
        }
        // Where a change sits in the working tree's text; lines removed sit
        // between two lines.
        let span = |h: &Hunk| match h.change.new_count {
            0 => (h.new_start, h.new_start + 1),
            n => (h.new_start, h.new_start + n - 1),
        };
        let own: Vec<(u32, u32)> = self.hunks_since(start, file)?.iter().map(span).collect();
        Some(
            all.into_iter()
                .filter(|h| {
                    let (a, b) = span(h);
                    own.iter().any(|(c, d)| a <= *d && *c <= b)
                })
                .map(|h| h.change)
                .collect(),
        )
    }

    fn hunks_since(&self, commit: &str, file: &str) -> Option<Vec<Hunk>> {
        let diff = self
            .git(&[
                "diff",
                "-U0",
                "--no-renames",
                "--no-color",
                "--no-ext-diff",
                commit,
                "--",
                file,
            ])
            .ok()?;
        let mut found = hunks(&diff);
        // A file git does not track yet is not in the diff: it is new, like
        // a committed file that `commit` does not have.
        if found.is_empty()
            && self
                .git(&["cat-file", "-e", &format!("{commit}:{file}")])
                .is_err()
            && let Ok(text) = std::fs::read_to_string(self.root.join(file))
        {
            return Some(vec![Hunk {
                change: Change {
                    start: 0,
                    count: 0,
                    trivial: false,
                    declares: false,
                    new_fn: false,
                    new_count: u32::try_from(text.lines().count()).unwrap_or(u32::MAX),
                    doc: false,
                },
                new_start: 1,
            }]);
        }
        // An import spread over several lines: a changed line inside it is
        // not recognisable alone, so the statements are found in the file's
        // old and new text.
        if file.ends_with(".rs") && found.iter().any(|h| !h.change.trivial) {
            let new_text = std::fs::read_to_string(self.root.join(file)).unwrap_or_default();
            let old_text = self
                .git(&["show", &format!("{commit}:{file}")])
                .unwrap_or_default();
            let (new_uses, old_uses) = (import_lines(&new_text), import_lines(&old_text));
            for h in found.iter_mut().filter(|h| !h.change.trivial) {
                let c = &h.change;
                let old_in = (c.start..c.start + c.count).all(|l| old_uses.contains(&l));
                let new_in =
                    (h.new_start..h.new_start + c.new_count).all(|l| new_uses.contains(&l));
                if old_in && new_in {
                    h.change.trivial = true;
                    h.change.declares = false;
                }
            }
        }
        Some(found)
    }

    /// The names of the types whose declarations hold every line of `file`
    /// changed between `commit` and the working tree (comments, blank lines
    /// and imports aside). `None` when a changed line is anywhere else, when
    /// nothing changed, or when git cannot say.
    pub fn changed_types_since(&self, commit: &str, file: &str) -> Option<Vec<String>> {
        let diff = self
            .git(&[
                "diff",
                "-U0",
                "--no-renames",
                "--no-color",
                "--no-ext-diff",
                commit,
                "--",
                file,
            ])
            .ok()?;
        let text = std::fs::read_to_string(self.root.join(file)).ok()?;
        let uses = import_lines(&text);
        let mut lines = BTreeSet::new();
        for h in hunks(&diff).iter().filter(|h| !h.change.trivial) {
            if h.change.new_count == 0 {
                // Lines were removed: the place they were in.
                lines.insert(h.new_start.max(1));
            }
            lines.extend(
                (h.new_start..h.new_start + h.change.new_count).filter(|l| !uses.contains(l)),
            );
        }
        let names = type_names(&text, &lines)?;
        (!names.is_empty()).then_some(names)
    }

    /// Where the Rust files under `dir` name one of `names` as a whole word
    /// in the text they have at `commit`: each file other than `except`
    /// with its lines (from 1), imports and comments left out.
    pub fn lines_naming(
        &self,
        commit: &str,
        dir: &str,
        except: &str,
        names: &[String],
    ) -> Vec<(String, Vec<u32>)> {
        let mut args = vec!["grep", "-n", "-w", "-F", "--no-color"];
        for n in names {
            args.extend(["-e", n.as_str()]);
        }
        let spec = if dir.is_empty() {
            ":(glob)**/*.rs".to_owned()
        } else {
            format!(":(glob){dir}/**/*.rs")
        };
        args.extend([commit, "--", spec.as_str()]);
        // git grep fails when nothing matches.
        let out = self.git(&args).unwrap_or_default();
        let mut found: std::collections::BTreeMap<String, Vec<u32>> = Default::default();
        for line in out.lines() {
            // <commit>:<path>:<line>:<text>
            let mut parts = line.splitn(4, ':');
            let (Some(_), Some(path), Some(n), Some(text)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let t = item(text);
            if path == except || t.starts_with("use ") || t.starts_with("//") {
                continue;
            }
            if let Ok(n) = n.parse() {
                found.entry(path.to_owned()).or_default().push(n);
            }
        }
        found.into_iter().collect()
    }

    /// The files that differ between `commit` and the working tree; empty
    /// when git cannot say.
    pub fn changed_since(&self, commit: &str) -> Vec<String> {
        self.zlist(&["diff", "--name-only", "--no-renames", "-z", commit])
            .unwrap_or_default()
    }

    /// Commits between `from` and HEAD; `None` when `from` is unknown here
    /// or not an ancestor of HEAD.
    pub fn commits_since(&self, from: &str) -> Option<u32> {
        let c = self.rev(from)?;
        if !self.is_ancestor(&c, "HEAD") {
            return None;
        }
        let range = format!("{c}..HEAD");
        self.git(&["rev-list", "--count", &range])
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// A change with where its new lines begin in the new text.
struct Hunk {
    change: Change,
    new_start: u32,
}

/// The hunks of a `git diff -U0` of one file.
#[cfg(test)]
pub fn parse_hunks(diff: &str) -> Vec<Change> {
    hunks(diff).into_iter().map(|h| h.change).collect()
}

/// The types of Rust source `text` whose declarations hold the given lines
/// (from 1). `None` when a line with code is in anything but a type
/// declaration at the top level (a function, an impl, a macro...).
pub fn type_names(text: &str, lines: &BTreeSet<u32>) -> Option<Vec<String>> {
    // Where each top-level item begins, with its name when it is a type.
    let mut items: Vec<(u32, Option<String>)> = Vec::new();
    let all: Vec<&str> = text.lines().collect();
    let lead = |l: &str| l.starts_with("#[") || l.starts_with("//");
    for (i, l) in all.iter().enumerate() {
        if l.is_empty()
            || l.starts_with(|c: char| c.is_whitespace() || "})]".contains(c))
            || lead(l)
        {
            continue;
        }
        let mut t = *l;
        if let Some(r) = t.strip_prefix("pub") {
            t = match r.strip_prefix('(') {
                Some(p) => p.split_once(')').map_or("", |x| x.1),
                None => r,
            }
            .trim_start();
        }
        let name = [
            "struct ", "enum ", "union ", "type ", "trait ", "const ", "static ",
        ]
        .iter()
        .find_map(|k| t.strip_prefix(k))
        .map(|r| r.trim_start_matches("mut "))
        .map(|r| {
            r.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect::<String>()
        })
        .filter(|n| !n.is_empty() && n != "fn" && n != "unsafe" && n != "async" && n != "extern");
        items.push((i as u32 + 1, name));
    }
    let mut out = BTreeSet::new();
    for &n in lines {
        let Some(l) = all.get(n as usize - 1) else {
            continue;
        };
        if l.trim().is_empty() {
            continue;
        }
        // An attribute or a doc comment belongs to the item below it.
        let item = if lead(l) {
            items.iter().find(|(at, _)| *at >= n)
        } else {
            items.iter().rev().find(|(at, _)| *at <= n)
        };
        out.insert(item?.1.clone()?);
    }
    Some(out.into_iter().collect())
}

/// The lines (from 1) of `text` that belong to an import or a module
/// declaration: `use ...;` over one or several lines, `mod name;`,
/// `extern crate ...;`.
pub fn import_lines(text: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut inside = false;
    for (i, line) in text.lines().enumerate() {
        let t = item(line);
        if !inside {
            let starts = t.starts_with("use ")
                || t.starts_with("extern crate ")
                || (t.starts_with("mod ") && t.trim_end().ends_with(';'));
            if !starts {
                continue;
            }
        }
        out.insert(i as u32 + 1);
        inside = !line.contains(';');
    }
    out
}

fn hunks(diff: &str) -> Vec<Hunk> {
    let mut out: Vec<Hunk> = Vec::new();
    // Whether a changed line with code has been seen in the current hunk,
    // and whether the first added one begins a function.
    let mut first_added = true;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            let old = rest.split(' ').next().unwrap_or("");
            let new_count = rest
                .split(' ')
                .nth(1)
                .and_then(|n| n.strip_prefix('+'))
                .map_or(0, |n| {
                    n.split_once(',').map_or(1, |(_, c)| c.parse().unwrap_or(1))
                });
            let new_start = rest
                .split(' ')
                .nth(1)
                .and_then(|n| n.strip_prefix('+'))
                .and_then(|n| n.split(',').next()?.parse().ok())
                .unwrap_or(0);
            let (start, count) = match old.split_once(',') {
                Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(1)),
                None => (old.parse().unwrap_or(0), 1),
            };
            out.push(Hunk {
                change: Change {
                    start,
                    count,
                    trivial: true,
                    declares: false,
                    new_fn: false,
                    new_count,
                    doc: false,
                },
                new_start,
            });
            first_added = true;
            continue;
        }
        let Some(hunk) = out.last_mut().map(|h| &mut h.change) else {
            continue; // the file header, before the first hunk
        };
        let (added, text) = match line.as_bytes().first() {
            Some(b'+') => (true, &line[1..]),
            Some(b'-') => (false, &line[1..]),
            _ => continue,
        };
        let text = text.trim();
        if text.starts_with("///") || text.starts_with("//!") {
            hunk.doc = true;
        }
        if text.is_empty() || text.starts_with("//") || harmless(text) {
            continue;
        }
        hunk.trivial = false;
        if declares(text) {
            hunk.declares = true;
        }
        if added && first_added {
            first_added = false;
            hunk.new_fn = begins_fn(text);
        }
    }
    out
}

/// The line without a leading visibility.
fn item(text: &str) -> &str {
    let t = text.trim_start();
    match t.strip_prefix("pub") {
        Some(rest) if rest.starts_with('(') => {
            rest.split_once(')').map_or(rest, |(_, r)| r).trim_start()
        }
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => t,
    }
}

/// Whether a line of Rust declares something other than a function: its
/// effect is decided at compile time, not by the lines a test executes.
fn declares(text: &str) -> bool {
    let t = item(text);
    [
        "struct ",
        "enum ",
        "union ",
        "trait ",
        "impl ",
        "impl<",
        "type ",
        "const ",
        "static ",
        "macro_rules!",
        "#[",
        "#![",
        "unsafe impl",
        "unsafe trait",
    ]
    .iter()
    .any(|k| t.starts_with(k))
        && !t.starts_with("const fn ")
}

/// Whether a changed line of Rust cannot change what existing code does: an
/// import or module declaration on one line, or an attribute that only
/// marks tests, lints or documentation.
fn harmless(text: &str) -> bool {
    let t = item(text);
    let one_line = t.trim_end().ends_with(';');
    (one_line && (t.starts_with("use ") || t.starts_with("mod ") || t.starts_with("extern crate ")))
        || [
            "#[test]",
            "#[tokio::test",
            "#[cfg(test)]",
            "#[allow(",
            "#[expect(",
            "#[doc",
            "#[must_use",
            "#[inline",
            "#[ignore",
            "#[should_panic",
            "#[rustfmt::",
        ]
        .iter()
        .any(|a| t.starts_with(a))
}

fn begins_fn(text: &str) -> bool {
    let mut t = item(text);
    for word in ["const ", "async ", "unsafe "] {
        t = t.strip_prefix(word).unwrap_or(t).trim_start();
    }
    t.starts_with("fn ")
}

fn git_in(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("git {}: {e}", args.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository in a fresh temporary directory, removed on drop.
    struct Fixture {
        repo: Repo,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let dir =
                std::env::temp_dir().join(format!("cargo-impact-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let f = Fixture {
                repo: Repo { root: dir },
            };
            f.git(&["init", "--quiet", "--initial-branch", "main"]);
            f.commit("a.rs", "first");
            f
        }

        fn git(&self, args: &[&str]) -> String {
            let mut full = vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ];
            full.extend(args);
            git_in(&self.repo.root, &full).unwrap()
        }

        fn write(&self, file: &str, text: &str) {
            std::fs::write(self.repo.root.join(file), text).unwrap();
        }

        fn commit(&self, file: &str, text: &str) {
            self.write(file, text);
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", "-m", &format!("change {file}")]);
        }

        fn untested(&self) -> Untested {
            self.repo.untested("main", None).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.repo.root);
        }
    }

    #[test]
    fn a_branch_is_untested_since_its_base_then_since_its_marker() {
        let f = Fixture::new("marker");
        f.git(&["checkout", "--quiet", "-b", "card"]);
        let u = f.untested();
        assert!(u.commits.is_empty() && u.files.is_empty());
        f.commit("b.rs", "one");
        f.commit("c.rs", "two");
        let u = f.untested();
        assert!(matches!(u.start, Start::Base(_)));
        assert_eq!(u.files, ["b.rs", "c.rs"]);
        assert_eq!(u.commits.len(), 2);
        assert_eq!(u.branch.as_deref(), Some("card"));

        f.repo.mark("card", &u.head).unwrap();
        let u = f.untested();
        assert!(matches!(u.start, Start::Marker(_)));
        assert!(u.commits.is_empty() && u.files.is_empty());

        f.commit("c.rs", "three");
        let u = f.untested();
        assert_eq!(u.files, ["c.rs"]);
        assert_eq!(u.commits.len(), 1);
        // --since overrides the marker.
        let all = f.repo.untested("main", Some("main")).unwrap();
        assert_eq!(all.files, ["b.rs", "c.rs"]);
        assert!(f.repo.untested("main", Some("nope")).is_err());
    }

    #[test]
    fn uncommitted_and_untracked_files_count_and_renames_name_both_paths() {
        let f = Fixture::new("dirty");
        f.git(&["checkout", "--quiet", "-b", "card"]);
        f.write("a.rs", "edited");
        f.write("new.rs", "x");
        let u = f.untested();
        assert_eq!(u.files, ["a.rs", "new.rs"]);
        assert_eq!(u.uncommitted, ["a.rs", "new.rs"]);
        f.git(&["add", "-A"]);
        f.git(&["commit", "--quiet", "-m", "x"]);
        f.git(&["mv", "new.rs", "moved.rs"]);
        f.git(&["commit", "--quiet", "-m", "move"]);
        let u = f.untested();
        assert_eq!(u.files, ["a.rs", "moved.rs"]);
        assert!(u.uncommitted.is_empty());
        f.repo.mark("card", &u.head).unwrap();
        f.git(&["mv", "moved.rs", "again.rs"]);
        f.git(&["commit", "--quiet", "-m", "move again"]);
        assert_eq!(f.untested().files, ["again.rs", "moved.rs"]);
    }

    #[test]
    fn a_marker_that_is_not_an_ancestor_is_not_used_and_the_nearer_start_wins() {
        let f = Fixture::new("rewritten");
        f.git(&["checkout", "--quiet", "-b", "card"]);
        f.commit("b.rs", "one");
        let old = f.untested().head;
        f.repo.mark("card", &old).unwrap();
        // The branch is rewritten: the marked commit is no longer in it.
        f.git(&["commit", "--quiet", "--amend", "-m", "rewritten"]);
        let u = f.untested();
        assert!(matches!(u.start, Start::Base(_)));
        assert_eq!(u.files, ["b.rs"]);

        // main moves on and is merged in: its files were tested there and
        // are not the branch's work, so since the marker nothing is
        // untested.
        f.repo.mark("card", &u.head).unwrap();
        f.git(&["checkout", "--quiet", "main"]);
        f.commit("m1.rs", "x");
        f.commit("m2.rs", "x");
        f.git(&["checkout", "--quiet", "card"]);
        f.git(&["merge", "--quiet", "--no-edit", "main"]);
        let u = f.untested();
        assert!(matches!(u.start, Start::Marker(_)), "{:?}", u.start);
        assert!(u.files.is_empty(), "{:?}", u.files);
        // A commit of the branch after the merge is its work again; main's
        // files still are not.
        f.commit("c.rs", "two");
        let u = f.untested();
        assert!(matches!(u.start, Start::Marker(_)), "{:?}", u.start);
        assert_eq!(u.files, ["c.rs"]);
        assert_eq!(f.repo.commits_since(&old), None);
        assert_eq!(f.repo.commits_since("main"), Some(3));
    }

    #[test]
    fn hunks_give_old_lines_and_what_kind_of_change_it_is() {
        let diff = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n\
@@ -12,2 +12,3 @@ fn handler() {\n-    let a = 1;\n-    old();\n+    let a = 2;\n+    new();\n+    more();\n\
@@ -30 +31 @@\n-    // a comment\n+    // another comment\n\
@@ -40,0 +42,4 @@\n+\n+pub(crate) async fn added() {\n+    body();\n+}\n\
@@ -50 +55 @@\n-    pub name: String,\n+    pub name: Option<String>,\n\
@@ -60,0 +66 @@\n+#[derive(Debug)]\n\
@@ -70,3 +76,0 @@\n-    gone();\n-\n-    // with a comment\n";
        let h = parse_hunks(diff);
        let brief: Vec<(u32, u32, bool, bool, bool)> = h
            .iter()
            .map(|c| (c.start, c.count, c.trivial, c.declares, c.new_fn))
            .collect();
        assert_eq!(
            brief,
            [
                (12, 2, false, false, false),
                (30, 1, true, false, false),
                (40, 0, false, false, true),
                (50, 1, false, false, false),
                (60, 0, false, true, false),
                (70, 3, false, false, false),
            ]
        );
        let new_counts: Vec<u32> = h.iter().map(|c| c.new_count).collect();
        assert_eq!(new_counts, [3, 1, 4, 1, 1, 0]);
        assert!(parse_hunks("").is_empty());
    }

    #[test]
    fn changed_lines_name_the_types_they_are_declared_in() {
        let text = "use a::b;\n\n/// Doc.\n#[derive(Debug)]\npub struct One {\n    pub a: u32,\n}\n\npub(crate) enum Two {\n    A,\n}\n\nimpl One {\n    fn f(&self) {}\n}\npub const fn g() {}\npub const LIMIT: u32 = 3;\n";
        let at = |l: &[u32]| type_names(text, &l.iter().copied().collect());
        assert_eq!(at(&[6]), Some(vec!["One".to_owned()]));
        assert_eq!(
            at(&[4, 7, 10]),
            Some(vec!["One".to_owned(), "Two".to_owned()])
        );
        assert_eq!(at(&[17]), Some(vec!["LIMIT".to_owned()]));
        assert_eq!(at(&[8]), Some(Vec::new()));
        // In an impl, in a function: not a type declaration.
        assert_eq!(at(&[6, 14]), None);
        assert_eq!(at(&[16]), None);
    }

    #[test]
    fn declarations_and_functions_are_recognised_by_their_first_words() {
        for d in [
            "pub struct A {",
            "impl<T> A<T> {",
            "#[serde(default)]",
            "#[derive(Debug)]",
            "pub(crate) const N: u32 = 3;",
            "type X = Y;",
        ] {
            assert!(declares(d), "{d}");
        }
        for n in [
            "let x = 1;",
            "pub fn a() {",
            "const fn a() {}",
            "construct(a);",
            "implement();",
            "used = true;",
        ] {
            assert!(!declares(n), "{n}");
        }
        for f in [
            "fn a() {",
            "pub async fn a() {",
            "pub(in crate::x) const unsafe fn a() {",
        ] {
            assert!(begins_fn(f), "{f}");
        }
        assert!(!begins_fn("fnord();") && !begins_fn("let f = fn_ptr;"));
    }

    #[test]
    fn imports_test_marks_and_lint_attributes_change_nothing() {
        for h in [
            "use std::fmt;",
            "pub use a::b;",
            "mod x;",
            "pub(crate) mod y;",
            "#[test]",
            "#[tokio::test(flavor = \"multi_thread\")]",
            "#[cfg(test)]",
            "#[allow(dead_code)]",
        ] {
            assert!(harmless(h), "{h}");
            assert!(!declares(h) || h.starts_with("#["), "{h}");
        }
        for n in [
            "use a::{",
            "mod tests {",
            "#[derive(Debug)]",
            "#[serde(default)]",
            "let x = 1;",
        ] {
            assert!(!harmless(n), "{n}");
        }
        let diff = "@@ -3 +3,2 @@\n-use a::b;\n+use a::b;\n+use a::c;\n@@ -9,0 +11 @@\n+#[test]\n";
        assert!(parse_hunks(diff).iter().all(|c| c.trivial && !c.declares));
        let text = "use a::b;\nuse c::{\n    d,\n    e,\n};\n\nmod x;\nmod y {\n}\nfn f() {}\n";
        assert_eq!(
            import_lines(text).into_iter().collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 7]
        );
    }

    #[test]
    fn a_changed_line_inside_a_many_line_import_changes_nothing() {
        let f = Fixture::new("imports");
        f.commit(
            "a.rs",
            "use c::{\n    d,\n    e,\n};\n\nfn a() {\n    one();\n}\n",
        );
        let at = f.untested().head;
        // One name added to the import, one line of code changed.
        f.write(
            "a.rs",
            "use c::{\n    d,\n    e,\n    g,\n};\n\nfn a() {\n    two();\n}\n",
        );
        let c = f.repo.changes_since(&at, "a.rs").unwrap();
        assert_eq!(c.len(), 2);
        assert!(c[0].trivial, "{:?}", c[0]);
        assert!(!c[1].trivial && (c[1].start, c[1].count) == (7, 1));
    }

    #[test]
    fn own_changes_leave_out_what_the_start_already_has() {
        let f = Fixture::new("own");
        f.commit(
            "a.rs",
            "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n",
        );
        let map = f.untested().head;
        // Merged from elsewhere after the map: line 2 and a new line.
        f.commit(
            "a.rs",
            "fn a() {\n    1;\n    more();\n}\n\nfn b() {\n    two();\n}\n",
        );
        let start = f.untested().head;
        // The branch's own change: `two()`, line 6 of the map's text.
        f.write(
            "a.rs",
            "fn a() {\n    1;\n    more();\n}\n\nfn b() {\n    2;\n}\n",
        );
        assert_eq!(f.repo.changes_since(&map, "a.rs").unwrap().len(), 2);
        let own = f.repo.own_changes_since(&map, &start, "a.rs").unwrap();
        assert_eq!(own.len(), 1);
        assert_eq!((own[0].start, own[0].count), (6, 1));
        assert_eq!(
            f.repo.own_changes_since(&map, &map, "a.rs").unwrap().len(),
            2
        );
    }

    #[test]
    fn the_lines_naming_a_type_are_found_in_the_text_of_a_commit() {
        let f = Fixture::new("naming");
        f.commit("model.rs", "pub struct One {}\n");
        f.commit(
            "ops.rs",
            "use crate::One;\n\n// One is here.\nfn a() -> One {\n    One {}\n}\nfn b() -> OneMore {}\n",
        );
        let at = f.untested().head;
        let names = ["One".to_owned()];
        assert_eq!(
            f.repo.lines_naming(&at, "", "model.rs", &names),
            [("ops.rs".to_owned(), vec![4, 5])]
        );
        assert!(
            f.repo
                .lines_naming(&at, "", "model.rs", &["Two".to_owned()])
                .is_empty()
        );
    }

    #[test]
    fn changes_since_a_commit_include_the_working_tree() {
        let f = Fixture::new("hunks");
        f.commit("a.rs", "fn a() {\n    one();\n    two();\n}\n");
        let at = f.untested().head;
        f.commit("a.rs", "fn a() {\n    one();\n    2;\n}\n");
        f.write("a.rs", "fn a() {\n    1;\n    2;\n}\n");
        let c = f.repo.changes_since(&at, "a.rs").unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].start, c[0].count), (2, 2));
        assert!(f.repo.changes_since(&at, "none.rs").unwrap().is_empty());
        assert!(f.repo.changes_since("nope", "a.rs").is_none());
    }

    #[test]
    fn on_the_base_branch_only_the_marker_gives_untested_commits() {
        let f = Fixture::new("base");
        assert!(f.untested().files.is_empty());
        let first = f.untested().head;
        f.repo.mark("main", &first).unwrap();
        f.commit("b.rs", "one");
        // The merge base with main is HEAD itself (no files); the marker
        // is what knows b.rs was never tested. The start with fewer files
        // must not hide it.
        let u = f.untested();
        assert_eq!(u.files, ["b.rs"], "{:?}", u.start);
    }
}
