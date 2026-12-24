//! Tesseract language-data (tessdata) discovery.
//!
//! The tesseract C library resolves its data directory from `TESSDATA_PREFIX`
//! or from a path compiled into the library itself. A library built for one
//! distro carries that distro's path — Debian/Ubuntu builds hardcode
//! `/usr/share/tesseract-ocr/5/tessdata`, while Arch/Fedora keep the same files
//! in `/usr/share/tessdata`. A bundled AppImage ships the build host's
//! `libtesseract.so`, so `TessBaseAPIInit3(NULL, "eng")` looks in a directory
//! that does not exist on the user's distro and OCR fails with "Failed loading
//! language" even though the system tessdata is right there.
//!
//! Callers therefore resolve an explicit data directory at runtime and pass it
//! to `Tesseract::new(Some(dir), …)`. Discovery is deliberately filesystem-only
//! (no liblept/libtesseract call) so it stays testable on every platform.

use std::path::{Path, PathBuf};

/// Distro/prefix layouts seen in the wild, most common first. Every entry is
/// the tessdata directory itself, matching `TessBaseAPIInit3`'s datapath.
pub const CANDIDATE_DIRS: &[&str] = &[
    // Arch, Fedora, openSUSE, most rolling distributions.
    "/usr/share/tessdata",
    // Debian/Ubuntu — also the prefix compiled into the bundled library, so
    // listing it keeps Debian/Ubuntu hosts working unchanged.
    "/usr/share/tesseract-ocr/5/tessdata",
    "/usr/share/tesseract-ocr/4.00/tessdata",
    "/usr/share/tesseract-ocr/tessdata",
    // Local/source installs and package managers that do not use /usr.
    "/usr/local/share/tessdata",
    "/opt/homebrew/share/tessdata",
    "/run/current-system/sw/share/tessdata",
];

/// Parent of per-version tessdata trees (`/usr/share/tesseract-ocr/*/tessdata`).
/// Scanned at runtime so a distribution that bumps its version directory keeps
/// working without a release.
const VERSIONED_PARENT: &str = "/usr/share/tesseract-ocr";

/// Tesseract's orientation data is not a usable OCR language.
const NON_LANGUAGE: &str = "osd";

/// A language code reaches a file path, so refuse anything that is not a plain
/// file name component.
fn is_plain_language(lang: &str) -> bool {
    !lang.is_empty()
        && !lang.starts_with('.')
        && lang
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Does `dir` hold the traineddata for `lang`?
pub fn has_language(dir: &Path, lang: &str) -> bool {
    is_plain_language(lang) && dir.join(format!("{lang}.traineddata")).is_file()
}

/// Parse `TESSDATA_PREFIX` the way tesseract does, accepting both the tessdata
/// directory itself and a parent that contains a `tessdata` child. Empty values
/// are ignored rather than turned into relative CWD lookups.
fn prefix_candidates(prefix: &Path) -> Vec<PathBuf> {
    if prefix.as_os_str().is_empty() {
        return Vec::new();
    }
    let mut dirs = vec![prefix.to_path_buf()];
    let nested = prefix.join("tessdata");
    if nested != prefix {
        dirs.push(nested);
    }
    dirs
}

/// Every directory worth searching, in priority order: the environment
/// override (if any), then the static candidates, then version directories
/// discovered under `VERSIONED_PARENT`.
pub fn search_dirs(env_prefix: Option<&Path>) -> Vec<PathBuf> {
    let candidates: Vec<_> = CANDIDATE_DIRS.iter().map(PathBuf::from).collect();
    search_dirs_in(env_prefix, &candidates, Path::new(VERSIONED_PARENT))
}

/// Order discovered `<parent>/<version>/tessdata` directories deterministically
/// so higher numeric versions (e.g., `10.2` > `9.1` > `5` > `4.00`) sort first,
/// followed by non-numeric directory names in reverse lexical order.
fn version_sort_key(dir: &Path) -> (bool, Vec<u64>, String) {
    let label = dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let numeric: Option<Vec<u64>> = (!label.is_empty())
        .then(|| {
            label
                .split('.')
                .map(|part| part.parse::<u64>().ok())
                .collect()
        })
        .flatten();
    match numeric {
        Some(parts) => (true, parts, label),
        None => (false, Vec::new(), label),
    }
}

/// The production search algorithm with explicit host paths. Tests supply a
/// private filesystem tree, not the build machine's /usr layout or environment.
pub fn search_dirs_in(
    env_prefix: Option<&Path>,
    candidates: &[PathBuf],
    versioned_parent: &Path,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(prefix) = env_prefix {
        dirs.extend(prefix_candidates(prefix));
    }
    dirs.extend_from_slice(candidates);
    if let Ok(entries) = std::fs::read_dir(versioned_parent) {
        let mut versioned: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path().join("tessdata"))
            .filter(|dir| dir.is_dir())
            .collect();
        versioned.sort_by_key(|a| std::cmp::Reverse(version_sort_key(a)));
        dirs.extend(versioned);
    }
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// First directory that actually contains `lang`, if any.
pub fn resolve_in(dirs: &[PathBuf], lang: &str) -> Option<PathBuf> {
    dirs.iter().find(|d| has_language(d, lang)).cloned()
}

/// Runtime data directory for `lang`.
pub fn resolve(env_prefix: Option<&Path>, lang: &str) -> Option<PathBuf> {
    resolve_in(&search_dirs(env_prefix), lang)
}

/// Languages installed across all valid candidate directories (deduplicated
/// and sorted), so users with both system and user-local tessdata trees see
/// every loadable language in Settings.
pub fn languages_in(dirs: &[PathBuf]) -> Vec<String> {
    let mut langs: Vec<String> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        langs.extend(entries.flatten().filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let base = name.strip_suffix(".traineddata")?.to_owned();
            (base != NON_LANGUAGE && has_language(dir, &base)).then_some(base)
        }));
    }
    if !langs.is_empty() {
        langs.sort();
        langs.dedup();
        return langs;
    }
    Vec::new()
}

/// Languages available to the engine at runtime.
pub fn languages(env_prefix: Option<&Path>) -> Vec<String> {
    languages_in(&search_dirs(env_prefix))
}

/// Candidate directories that contain at least one usable `.traineddata` model,
/// in search-priority order.
pub fn resolved_tessdata_dirs_in(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .filter(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.strip_suffix(".traineddata")
                        .is_some_and(|base| base != NON_LANGUAGE && has_language(dir, base))
                })
            })
        })
        .cloned()
        .collect()
}

/// Runtime `tessdata` directories containing usable language packs, exposed for
/// Settings/CLI diagnostics.
pub fn resolved_tessdata_dirs() -> Vec<PathBuf> {
    let env_prefix = std::env::var_os("TESSDATA_PREFIX")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolved_tessdata_dirs_in(&search_dirs(env_prefix.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(dir: &Path, names: &[&str]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        for name in names {
            std::fs::write(dir.join(format!("{name}.traineddata")), b"synthetic").unwrap();
        }
        dir.to_path_buf()
    }

    #[test]
    fn resolves_the_directory_that_holds_the_language_not_merely_the_first() {
        let t = tempfile::tempdir().unwrap();
        let empty = dir_with(&t.path().join("empty"), &[]);
        let other = dir_with(&t.path().join("other"), &["deu"]);
        let want = dir_with(&t.path().join("want"), &["eng", "osd"]);
        let dirs = vec![empty, other, want.clone()];
        assert_eq!(resolve_in(&dirs, "eng").as_deref(), Some(want.as_path()));
        // A language nobody has resolves to nothing, never to a wrong path.
        assert_eq!(resolve_in(&dirs, "fra"), None);
    }

    #[test]
    fn environment_prefix_may_be_the_tessdata_dir_or_its_parent() {
        let t = tempfile::tempdir().unwrap();
        let fallback = dir_with(&t.path().join("static"), &["eng"]);
        let inner = dir_with(&t.path().join("prefix").join("tessdata"), &["eng"]);
        let scan_root = t.path().join("versions");

        // Parent form: <prefix>/tessdata.
        assert_eq!(
            resolve_in(
                &search_dirs_in(
                    Some(&t.path().join("prefix")),
                    std::slice::from_ref(&fallback),
                    &scan_root
                ),
                "eng"
            )
            .as_deref(),
            Some(inner.as_path())
        );
        // Directory form: <prefix> is already the tessdata dir.
        assert_eq!(
            resolve_in(
                &search_dirs_in(Some(&inner), std::slice::from_ref(&fallback), &scan_root),
                "eng"
            )
            .as_deref(),
            Some(inner.as_path())
        );
        // If both forms hold data, the directory itself beats its nested child.
        dir_with(&inner.join("tessdata"), &["eng"]);
        assert_eq!(
            resolve_in(
                &search_dirs_in(Some(&inner), &[fallback], &scan_root),
                "eng"
            ),
            Some(inner)
        );
    }

    #[test]
    fn unresolvable_language_leaves_the_library_default_in_place() {
        let t = tempfile::tempdir().unwrap();
        let other = dir_with(&t.path().join("static"), &["deu"]);
        let versions = t.path().join("versions");
        dir_with(&versions.join("future").join("tessdata"), &["fra"]);
        // Search the same environment/static/runtime stages as production. An
        // existing tree for another language must not suppress library fallback.
        let dirs = search_dirs_in(Some(&t.path().join("nothing")), &[other], &versions);
        assert_eq!(resolve_in(&dirs, "eng"), None);
    }

    #[test]
    fn language_names_cannot_escape_the_tessdata_directory() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("tessdata");
        std::fs::create_dir_all(dir.join("eng")).unwrap();
        for bad in ["", "..", "../eng", "eng/../../etc", ".hidden", "e.g"] {
            // Without name validation these paths really WOULD resolve to a
            // file. The former nonexistent /usr fixture passed even if all
            // validation was deleted.
            let file = dir.join(format!("{bad}.traineddata"));
            std::fs::write(&file, b"synthetic").unwrap();
            assert!(file.is_file());
            assert!(!has_language(&dir, bad), "{bad}");
        }
    }

    #[test]
    fn runtime_versioned_scan_finds_languages_after_static_candidates() {
        let t = tempfile::tempdir().unwrap();
        let versions = t.path().join("versions");
        let future = dir_with(&versions.join("99.7").join("tessdata"), &["eng"]);
        let fallback = dir_with(&t.path().join("static"), &["fra"]);
        // A regular file named like a version is not a tessdata tree.
        std::fs::write(versions.join("not-a-directory"), b"synthetic").unwrap();
        let dirs = search_dirs_in(None, std::slice::from_ref(&fallback), &versions);
        assert_eq!(resolve_in(&dirs, "eng"), Some(future));
        dir_with(&fallback, &["eng"]);
        let dirs = search_dirs_in(None, std::slice::from_ref(&fallback), &versions);
        assert_eq!(resolve_in(&dirs, "eng"), Some(fallback));
    }

    #[test]
    fn unusable_prefix_and_scan_paths_do_not_hide_a_valid_static_language() {
        let t = tempfile::tempdir().unwrap();
        let fallback = dir_with(&t.path().join("static"), &["eng"]);
        let file = t.path().join("file");
        std::fs::write(&file, b"synthetic").unwrap();
        let empty = dir_with(&t.path().join("empty"), &[]);
        for prefix in [&file, &empty] {
            let dirs = search_dirs_in(Some(prefix), std::slice::from_ref(&fallback), &file);
            assert_eq!(resolve_in(&dirs, "eng"), Some(fallback.clone()));
        }
    }

    #[test]
    fn languages_ignore_traineddata_directories_and_continue_to_a_usable_tree() {
        let t = tempfile::tempdir().unwrap();
        let first = dir_with(&t.path().join("first"), &["osd"]);
        std::fs::create_dir(first.join("eng.traineddata")).unwrap();
        let second = dir_with(&t.path().join("second"), &["fra"]);
        assert_eq!(languages_in(&[first, second]), vec!["fra"]);
    }

    #[test]
    fn languages_skip_orientation_data_and_report_the_first_populated_tree() {
        let t = tempfile::tempdir().unwrap();
        let first = dir_with(&t.path().join("first"), &["eng", "osd"]);
        let second = dir_with(&t.path().join("second"), &["fra", "deu", "eng"]);
        let langs = languages_in(&[first, second]);
        assert_eq!(
            langs,
            vec!["deu".to_owned(), "eng".to_owned(), "fra".to_owned()]
        );
        assert_eq!(languages_in(&[]), Vec::<String>::new());
    }

    #[test]
    fn resolved_tessdata_dirs_in_filters_empty_and_osd_only_trees() {
        let t = tempfile::tempdir().unwrap();
        let empty = dir_with(&t.path().join("empty"), &[]);
        let osd_only = dir_with(&t.path().join("osd_only"), &["osd"]);
        let missing = t.path().join("does-not-exist");
        let first = dir_with(&t.path().join("first"), &["eng"]);
        let second = dir_with(&t.path().join("second"), &["fra", "osd"]);
        assert_eq!(
            resolved_tessdata_dirs_in(&[empty, osd_only, missing, first.clone(), second.clone(),]),
            vec![first, second]
        );
    }

    #[test]
    fn empty_environment_prefix_is_ignored_without_cwd_lookup() {
        let t = tempfile::tempdir().unwrap();
        let fallback = dir_with(&t.path().join("static"), &["eng"]);
        let scan_root = t.path().join("versions");
        let dirs = search_dirs_in(
            Some(Path::new("")),
            std::slice::from_ref(&fallback),
            &scan_root,
        );
        assert_eq!(dirs, vec![fallback.clone()]);
        assert!(!dirs.iter().any(|d| d.as_os_str().is_empty()));
        assert!(!dirs.iter().any(|d| d == Path::new("tessdata")));
        assert_eq!(resolve_in(&dirs, "eng"), Some(fallback));
    }

    #[test]
    fn versioned_scan_sorts_newest_version_first() {
        let t = tempfile::tempdir().unwrap();
        let versions = t.path().join("versions");
        let v4 = dir_with(&versions.join("4.00").join("tessdata"), &["eng"]);
        let v5 = dir_with(&versions.join("5").join("tessdata"), &["eng"]);
        let v9 = dir_with(&versions.join("9.1").join("tessdata"), &["eng"]);
        let v10 = dir_with(&versions.join("10.2").join("tessdata"), &["eng"]);
        let custom = dir_with(&versions.join("custom").join("tessdata"), &["eng"]);
        let dirs = search_dirs_in(None, &[], &versions);
        assert_eq!(dirs, vec![v10.clone(), v9, v5, v4, custom]);
        assert_eq!(resolve_in(&dirs, "eng"), Some(v10));
    }
}
