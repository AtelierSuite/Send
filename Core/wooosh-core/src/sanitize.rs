//! Receiver-side filename / rel_path sanitization (PROTOCOL.md §5). `rel_path`
//! is only ever honored beneath a single transfer root.

use std::path::{Component, Path, PathBuf};

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, PartialEq, Eq)]
pub enum SanitizeError {
    Empty,
    DotDot,
    ControlChars,
    ReservedName,
    AbsolutePath,
    BadComponent,
}

impl std::fmt::Display for SanitizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            SanitizeError::Empty => "empty name",
            SanitizeError::DotDot => "'..' rejected",
            SanitizeError::ControlChars => "control characters rejected",
            SanitizeError::ReservedName => "reserved name rejected",
            SanitizeError::AbsolutePath => "absolute path rejected",
            SanitizeError::BadComponent => "bad path component",
        };
        f.write_str(s)
    }
}

fn is_reserved_windows(name: &str) -> bool {
    // Windows ignores spaces before the dot too.
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    WINDOWS_RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r))
}

/// Windows reads `:` as a drive or stream, refuses the other characters, and
/// drops trailing dots and spaces.
fn windows_safe(component: &str) -> String {
    component
        .replace(['<', '>', ':', '"', '|', '?', '*'], "_")
        .trim_end_matches(['.', ' '])
        .to_string()
}

pub fn sanitize_name(name: &str) -> Result<String, SanitizeError> {
    sanitize_name_for(name, cfg!(windows))
}

fn sanitize_name_for(name: &str, windows: bool) -> Result<String, SanitizeError> {
    // PROTOCOL.md §5 says strip separators, not reject the whole name.
    let stripped: String = name.chars().filter(|c| *c != '/' && *c != '\\').collect();
    let stripped = stripped.trim().to_string();
    if stripped.is_empty() {
        return Err(SanitizeError::Empty);
    }
    if stripped.chars().any(|c| c.is_control()) {
        return Err(SanitizeError::ControlChars);
    }
    if is_reserved_windows(&stripped) {
        return Err(SanitizeError::ReservedName);
    }
    if stripped.chars().all(|c| c == '.') {
        return Err(SanitizeError::DotDot);
    }
    if windows {
        let safe = windows_safe(&stripped);
        if safe.is_empty() {
            return Err(SanitizeError::Empty);
        }
        Ok(safe)
    } else {
        Ok(stripped)
    }
}

/// Paths are forward-slash separated on the wire; the result never escapes.
pub fn sanitize_rel_path(rel: &str) -> Result<PathBuf, SanitizeError> {
    sanitize_rel_path_for(rel, cfg!(windows))
}

fn sanitize_rel_path_for(rel: &str, windows: bool) -> Result<PathBuf, SanitizeError> {
    if rel.is_empty() {
        return Err(SanitizeError::Empty);
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err(SanitizeError::AbsolutePath);
    }
    // Windows drive letter or UNC.
    if rel.len() >= 2 && rel.as_bytes()[1] == b':' {
        return Err(SanitizeError::AbsolutePath);
    }
    let normalized = rel.replace('\\', "/");
    let mut out = PathBuf::new();
    for comp in normalized.split('/') {
        if comp.is_empty() {
            continue;
        }
        if comp == ".." {
            return Err(SanitizeError::DotDot);
        }
        if comp == "." {
            continue;
        }
        if comp.chars().any(|c| c.is_control()) {
            return Err(SanitizeError::ControlChars);
        }
        if is_reserved_windows(comp) {
            return Err(SanitizeError::ReservedName);
        }
        if windows {
            let safe = windows_safe(comp);
            if safe.is_empty() {
                return Err(SanitizeError::BadComponent);
            }
            out.push(safe);
        } else {
            out.push(comp);
        }
    }
    if out.as_os_str().is_empty() {
        return Err(SanitizeError::Empty);
    }
    Ok(out)
}

/// Containment is checked lexically, without touching the filesystem.
pub fn join_under_root(root: &Path, rel: &Path) -> Result<PathBuf, SanitizeError> {
    let joined = root.join(rel);
    for c in joined.components() {
        if matches!(c, Component::ParentDir) {
            return Err(SanitizeError::DotDot);
        }
    }
    if !joined.starts_with(root) {
        return Err(SanitizeError::BadComponent);
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_strips_separators() {
        assert_eq!(sanitize_name("a/b\\c.txt").unwrap(), "abc.txt");
    }

    #[test]
    fn name_rejects_dotdot_and_controls() {
        assert_eq!(sanitize_name(".."), Err(SanitizeError::DotDot));
        assert_eq!(sanitize_name("..."), Err(SanitizeError::DotDot));
        assert_eq!(sanitize_name("a\x00b"), Err(SanitizeError::ControlChars));
        assert_eq!(sanitize_name("a\nb"), Err(SanitizeError::ControlChars));
        assert_eq!(sanitize_name(""), Err(SanitizeError::Empty));
        assert_eq!(sanitize_name("///"), Err(SanitizeError::Empty));
    }

    #[test]
    fn name_rejects_windows_reserved() {
        assert_eq!(sanitize_name("CON"), Err(SanitizeError::ReservedName));
        assert_eq!(sanitize_name("con.txt"), Err(SanitizeError::ReservedName));
        assert_eq!(sanitize_name("CON ."), Err(SanitizeError::ReservedName));
        assert_eq!(sanitize_name("Com1.tar.gz"), Err(SanitizeError::ReservedName));
        assert!(sanitize_name("console.txt").is_ok());
    }

    #[test]
    fn relpath_rules() {
        assert_eq!(sanitize_rel_path("a/b/c.txt").unwrap(), PathBuf::from("a/b/c.txt"));
        assert_eq!(sanitize_rel_path("a\\b\\c.txt").unwrap(), PathBuf::from("a/b/c.txt"));
        assert_eq!(sanitize_rel_path("../x"), Err(SanitizeError::DotDot));
        assert_eq!(sanitize_rel_path("a/../x"), Err(SanitizeError::DotDot));
        assert_eq!(sanitize_rel_path("/etc/passwd"), Err(SanitizeError::AbsolutePath));
        assert_eq!(sanitize_rel_path("C:\\x"), Err(SanitizeError::AbsolutePath));
        assert_eq!(sanitize_rel_path("a/NUL/b"), Err(SanitizeError::ReservedName));
        assert_eq!(sanitize_rel_path("./a/./b").unwrap(), PathBuf::from("a/b"));
    }

    #[test]
    fn windows_names_stay_plain_and_writable() {
        let name = |n| sanitize_name_for(n, true).unwrap();
        assert_eq!(name("What is this?.pdf"), "What is this_.pdf");
        assert_eq!(name("Foo | Bar.png"), "Foo _ Bar.png");
        assert_eq!(name("C:notes.txt"), "C_notes.txt");
        assert_eq!(name("report. . "), "report");
        assert_eq!(sanitize_name_for(". .", true), Err(SanitizeError::Empty));
        assert_eq!(sanitize_name_for(".. .", true), Err(SanitizeError::Empty));
        assert_eq!(sanitize_name_for(". .", false).unwrap(), ". .");
        assert_eq!(sanitize_name_for("a:b?.txt", false).unwrap(), "a:b?.txt");

        let rel = |r| sanitize_rel_path_for(r, true);
        assert_eq!(rel("a/C:b/c?.txt").unwrap(), PathBuf::from("a/C_b/c_.txt"));
        assert_eq!(rel("a/.. /b"), Err(SanitizeError::BadComponent));
    }

    #[test]
    fn join_containment() {
        let root = Path::new("/tmp/stage/t1");
        let rel = sanitize_rel_path("sub/f.bin").unwrap();
        let j = join_under_root(root, &rel).unwrap();
        assert!(j.starts_with(root));
    }
}
