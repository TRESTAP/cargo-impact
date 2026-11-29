//! Path patterns of `impact.toml`: `*` and `?` inside one path segment,
//! `**` for any number of whole segments (none included).

pub fn matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    segments(&pat, &segs)
}

pub fn any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| matches(p, path))
}

fn segments(pat: &[&str], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments(rest, &path[skip..])),
        Some((first, rest)) => match path.split_first() {
            Some((seg, tail)) => segment(first.as_bytes(), seg.as_bytes()) && segments(rest, tail),
            None => false,
        },
    }
}

fn segment(pat: &[u8], text: &[u8]) -> bool {
    match pat.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| segment(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && segment(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && segment(rest, &text[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn a_star_stays_inside_one_segment() {
        assert!(matches("*.md", "README.md"));
        assert!(!matches("*.md", "docs/DEV.md"));
        assert!(matches("docs/*", "docs/DEV.md"));
        assert!(!matches("docs/*", "docs/a/b.md"));
        assert!(matches("rust-toolchain*", "rust-toolchain.toml"));
    }

    #[test]
    fn a_double_star_spans_segments_and_may_be_empty() {
        assert!(matches("**/Cargo.toml", "Cargo.toml"));
        assert!(matches("**/Cargo.toml", "crates/a/Cargo.toml"));
        assert!(matches("docs/**", "docs/a/b.md"));
        assert!(matches(
            "**/migrations/**",
            "crates/store/migrations/0001_init.sql"
        ));
        assert!(!matches("**/migrations/**", "crates/store/src/migrate.rs"));
        assert!(matches("**/*.md", "a/b/c.md"));
    }

    #[test]
    fn a_question_mark_is_one_character() {
        assert!(matches("a?c", "abc"));
        assert!(!matches("a?c", "ac"));
    }
}
