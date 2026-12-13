//! Directories whose transcripts must never reach this instance's history.
//!
//! Phantom's personal instance and the Bexa workspace share `$HOME`. The Bexa
//! setup links `~/.claude/projects/<encoded>` to `~/Bexa/claude/...`, so the
//! personal history readers would otherwise list and persist the confidential
//! space's conversations. Readers skip any *symlink* whose resolved target
//! falls inside an excluded directory; real entries are never skipped, so a
//! setup without Bexa links behaves exactly as before.
//!
//! Exclusions come from `PHANTOM_EXCLUDE_HISTORY_DIRS` (colon-separated,
//! `~`/`$HOME` expanded); unset or empty means `$HOME/Bexa`.

use std::path::{Path, PathBuf};

/// Overrides the default `$HOME/Bexa` exclusion.
pub(crate) const EXCLUDE_ENV: &str = "PHANTOM_EXCLUDE_HISTORY_DIRS";

/// The configured excluded directories, with `~`/`$HOME` expanded.
pub(crate) fn excluded_history_dirs() -> Vec<PathBuf> {
    let raw = std::env::var_os(EXCLUDE_ENV);
    parse_excluded_history_dirs(
        raw.as_deref().map(|v| v.to_string_lossy()).as_deref(),
        dirs::home_dir(),
    )
}

fn parse_excluded_history_dirs(raw: Option<&str>, home: Option<PathBuf>) -> Vec<PathBuf> {
    match raw.filter(|value| !value.trim().is_empty()) {
        Some(value) => value
            .split(':')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| expand_home(value, home.as_deref()))
            .collect(),
        None => home.map(|home| vec![home.join("Bexa")]).unwrap_or_default(),
    }
}

fn expand_home(value: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(value);
    };
    if value == "~" || value == "$HOME" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
        .or_else(|| value.strip_prefix("$HOME/"))
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

/// True when `path` is a symlink resolving inside one of `excluded`.
///
/// `symlink_metadata` is used first, so a real file or directory is never
/// excluded even if it happens to live under an excluded root in another
/// spelling. A dangling link resolves to nothing and is not excluded — it
/// cannot be read either.
pub(crate) fn is_excluded_symlink(path: &Path, excluded: &[PathBuf]) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = std::fs::canonicalize(path) else {
        return false;
    };
    excluded.iter().any(|dir| {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        target.starts_with(&dir)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_home_bexa() {
        assert_eq!(
            parse_excluded_history_dirs(None, Some(PathBuf::from("/home/ana"))),
            [PathBuf::from("/home/ana/Bexa")]
        );
        assert_eq!(
            parse_excluded_history_dirs(Some("   "), Some(PathBuf::from("/home/ana"))),
            [PathBuf::from("/home/ana/Bexa")]
        );
        assert!(parse_excluded_history_dirs(None, None).is_empty());
    }

    #[test]
    fn a_colon_list_replaces_the_default_and_expands_home() {
        assert_eq!(
            parse_excluded_history_dirs(
                Some("/srv/private:~/Bexa:$HOME/otro::"),
                Some(PathBuf::from("/home/ana"))
            ),
            [
                PathBuf::from("/srv/private"),
                PathBuf::from("/home/ana/Bexa"),
                PathBuf::from("/home/ana/otro"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_into_an_excluded_tree_only() {
        let dir = tempfile::tempdir().unwrap();
        let excluded = dir.path().join("Bexa");
        let sibling = dir.path().join("Bexa2");
        std::fs::create_dir_all(excluded.join("claude")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(excluded.join("claude").join("a.jsonl"), b"{}\n").unwrap();
        std::fs::write(sibling.join("b.jsonl"), b"{}\n").unwrap();

        let link_into = dir.path().join("link-into");
        let link_file = dir.path().join("link-file");
        let link_sibling = dir.path().join("link-sibling");
        std::os::unix::fs::symlink(excluded.join("claude"), &link_into).unwrap();
        std::os::unix::fs::symlink(excluded.join("claude").join("a.jsonl"), &link_file).unwrap();
        std::os::unix::fs::symlink(&sibling, &link_sibling).unwrap();

        let excluded = vec![excluded];
        assert!(is_excluded_symlink(&link_into, &excluded));
        assert!(is_excluded_symlink(&link_file, &excluded));
        assert!(
            !is_excluded_symlink(&link_sibling, &excluded),
            "a sibling whose name only shares the prefix must not match"
        );
        assert!(
            !is_excluded_symlink(&sibling.join("b.jsonl"), &excluded),
            "a real file is never excluded"
        );
        assert!(
            !is_excluded_symlink(&dir.path().join("missing"), &excluded),
            "a missing path is not a link into the excluded tree"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_configuration_excludes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!is_excluded_symlink(&link, &[]));
    }
}
