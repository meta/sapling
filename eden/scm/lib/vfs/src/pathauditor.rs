/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::fs::symlink_metadata;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::Result;
use bitflags::bitflags;
use dashmap::DashMap;
use types::RepoPath;
use types::RepoPathBuf;

use crate::wordset::Normalization;
use crate::wordset::WordSet;

/// Audit repositories path to make sure that it is safe to write/remove through them.
///
/// This uses caching internally to avoid the heavy cost of querying the OS for each directory in
/// the path of a file.
///
/// The cache is concurrent and is shared between cloned instances of PathAuditor
pub struct PathAuditor {
    root: PathBuf,
    fs_features: FsFeatures,
    audited: DashMap<RepoPathBuf, ()>,
}

static WINDOWS_SHORTNAME_ALIASES: LazyLock<WordSet> = LazyLock::new(|| {
    let words = identity::sniff_idents()
        .map(|i| i.sniff_dot_dir.trim_start_matches('.'))
        .collect();
    WordSet::new(words)
});

static INVALID_COMPONENTS: LazyLock<WordSet> = LazyLock::new(|| {
    let components: [&'static str; 2] = [".", ".."];
    let words = components
        .into_iter()
        .chain(identity::sniff_idents().map(|i| i.sniff_dot_dir))
        .collect();
    WordSet::new(words)
});

bitflags! {
    #[derive(Copy, Clone, Debug)]
    pub struct FsFeatures: u8 {
        const CASE_INSENSITIVE = 1;
        /// `\` can be a path separator.
        const BACKSLASH_SEP = 2;
        /// Windows short names. e.g. "SL~1" might mean ".sl". Implies CASE_INSENSITIVE.
        const WINDOWS_NAMES = 5;
        /// Certain characters are ignored by HFS+.
        const HFS_STRIP = 8;
        /// Apple NFD normalization rules [1].
        /// Changes `CASE_INSENSITIVE` to also do Unicode CaseFolding [2].
        /// NFD case folding: `ſ` -> `s`, `ß` -> `ss`, `ﬂ` -> `fl`, `Ｓ` -> `ｓ`
        /// NFD alone: `é` -> `e◌́`
        /// NOT NFKD (Apple does not do these): `Ｓ` -> `S`, `．`/`․` -> `.`, `‥` -> `..`
        /// Note: ASCII `.` does not have NFD alternatives.
        /// [1]: https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html
        /// [2]: https://www.unicode.org/Public/9.0.0/ucd/CaseFolding.txt
        const APPLE_NFD = 16;
    }
}

impl FsFeatures {
    pub fn current_platform() -> Self {
        if cfg!(windows) {
            Self::BACKSLASH_SEP | Self::WINDOWS_NAMES
        } else if cfg!(target_os = "macos") {
            Self::HFS_STRIP | Self::APPLE_NFD
        } else {
            Self::empty()
        }
    }
}

// From encoding.py: These unicode characters are ignored by HFS+ (Apple Technote 1150,
// "Unicode Subtleties"), so we need to ignore them in some places for sanity.
const IGNORED_HFS_CHARS: [char; 16] = [
    '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
    '\u{202e}', '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}', '\u{206e}', '\u{206f}', '\u{feff}',
];

#[derive(thiserror::Error, Debug)]
pub enum AuditError {
    #[error("path '{0}' traverses symbolic link '{1}'")]
    ThroughSymlink(RepoPathBuf, RepoPathBuf),
    #[error("path contains illegal component '{0}': {1}")]
    InvalidComponent(String, String),
}

impl PathAuditor {
    pub fn new(root: impl AsRef<Path>, case_sensitive: bool) -> Self {
        let mut fs_features = FsFeatures::current_platform();
        if !case_sensitive {
            fs_features |= FsFeatures::CASE_INSENSITIVE;
        }
        let audited = Default::default();
        let root = root.as_ref().to_owned();
        Self {
            root,
            fs_features,
            audited,
        }
    }

    /// Slow path, query the filesystem for unsupported path. Namely, writing through a symlink
    /// outside of the repo is not supported.
    /// XXX: more checks
    fn audit_fs(&self, path: &RepoPath, orig_path: &RepoPath) -> Result<(), AuditError> {
        // Do not audit the vfs root.
        if path.is_empty() {
            return Ok(());
        }

        let full_path = self.root.join(path.as_str());

        // This filesystem check is advisory and may be stale by the time the
        // caller performs the write/remove. The no-follow VFS operations are
        // still the security boundary for preventing symlink traversal.
        // XXX: Maybe filter by specific errors?
        if let Ok(metadata) = symlink_metadata(full_path) {
            if metadata.file_type().is_symlink() {
                return Err(AuditError::ThroughSymlink(
                    orig_path.to_owned(),
                    path.to_owned(),
                ));
            }
        }

        Ok(())
    }

    /// Make sure that it is safe to write/remove `path` from the repo.
    pub fn audit(&self, path: &RepoPath) -> Result<PathBuf> {
        self.audit_components(path)?;

        let mut needs_recording_index = usize::MAX;
        for (i, parent) in path.reverse_parents().enumerate() {
            // First fast check w/ read lock
            if !self.audited.contains_key(parent) {
                // If fast check failed, do the stat syscall.
                self.audit_fs(parent, path)?;

                // If it passes the audit, we can't record them as audited just yet, since a parent
                // may still fail the audit. Later we'll loop through and record successful audits.
                needs_recording_index = i;
            } else {
                // path.parents() yields the results in deepest-first order, so if we hit a path
                // that has been audited, we know all the future ones have been audited and we can
                // bail early.
                break;
            }
        }

        if needs_recording_index != usize::MAX {
            for (i, parent) in path.reverse_parents().enumerate() {
                self.audited.entry(parent.to_owned()).or_default();
                if needs_recording_index == i {
                    break;
                }
            }
        }

        let mut filepath = self.root.to_owned();
        filepath.push(path.as_str());
        Ok(filepath)
    }

    /// Validate repository path components without reading the filesystem.
    /// This does not check if any path component is a symlink.
    pub fn audit_components(&self, path: &RepoPath) -> Result<()> {
        audit_invalid_components(path.as_str(), self.fs_features)?;
        Ok(())
    }
}

/// Rejects reserved short names, colons, and trailing dots or spaces on Windows.
fn valid_windows_component(component: &str, fs_features: FsFeatures) -> bool {
    if !fs_features.contains(FsFeatures::WINDOWS_NAMES) {
        return true;
    }
    if let Some((l, r)) = component.split_once('~') {
        if r.chars().any(|c| c.is_numeric())
            && WINDOWS_SHORTNAME_ALIASES.contains(l, Normalization::CASE)
        {
            return false;
        }
    }
    !component.contains(':') && !component.ends_with(['.', ' '])
}

/// Makes sure that the path does not contain any of the following components:
/// - ``, empty, implies that paths can't start with, end or contain consecutive `SEPARATOR`s
/// - `.`, dot/period, unix current directory
/// - `..`, double dot, unix parent directory
/// - `.sl` or `.hg`,
///
/// It also checks on Windows that components do not contain `:` (drive letters or NTFS alternate
/// data streams), do not end in a dot or space, and are not reserved shortnames.
pub fn audit_invalid_components(path: &str, fs_features: FsFeatures) -> Result<(), AuditError> {
    let separators: &[char] = if fs_features.contains(FsFeatures::BACKSLASH_SEP) {
        &['/', '\\'][..]
    } else {
        &['/'][..]
    };

    for s in path.split(separators) {
        if is_path_component_invalid(s, fs_features) {
            return Err(AuditError::InvalidComponent(s.to_owned(), path.to_owned()));
        }
    }
    Ok(())
}

/// Check if a path component is invalid. Returns `true` if invalid.
pub fn is_path_component_invalid(component: &str, fs_features: FsFeatures) -> bool {
    let s = component;
    let s = if fs_features.contains(FsFeatures::HFS_STRIP) && s.contains(IGNORED_HFS_CHARS) {
        Cow::Owned(s.replace(IGNORED_HFS_CHARS, ""))
    } else {
        Cow::Borrowed(s)
    };
    let norm = {
        // Use direct bits cast to avoid `if` branching in a hot loop (could add ~30% overhead).
        debug_assert_eq!(
            Normalization::CASE.bits(),
            FsFeatures::CASE_INSENSITIVE.bits()
        );
        debug_assert_eq!(Normalization::NFD.bits(), FsFeatures::APPLE_NFD.bits());
        Normalization::from_bits_truncate(fs_features.bits())
    };
    s.is_empty()
        || INVALID_COMPONENTS.contains(&s, norm)
        || !valid_windows_component(&s, fs_features)
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_audit_valid() -> Result<()> {
        let root = TempDir::new()?;

        let auditor = PathAuditor::new(&root, true);

        let repo_path = RepoPath::from_str("a/b")?;
        assert_eq!(
            auditor.audit(repo_path)?,
            root.as_ref().join(repo_path.as_str())
        );

        Ok(())
    }

    #[test]
    fn test_audit_invalid_components() -> Result<()> {
        let f = FsFeatures::empty();
        assert!(audit_invalid_components("a/../b", f).is_err());
        assert!(audit_invalid_components("a/./b", f).is_err());
        assert!(audit_invalid_components("a/.sl/b", f).is_err());
        assert!(audit_invalid_components("a/.hg/b", f).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn test_audit_windows() -> Result<()> {
        let root = TempDir::new()?;

        let auditor = PathAuditor::new(&root, true);

        let repo_path = RepoPath::from_str("..\\foobar")?;
        assert!(auditor.audit(repo_path).is_err());
        let repo_path = RepoPath::from_str("x/y/SL~123/z")?;
        assert!(auditor.audit(repo_path).is_err());
        let repo_path = RepoPath::from_str("sl~12345/baz")?;
        assert!(auditor.audit(repo_path).is_err());
        let repo_path = RepoPath::from_str("a/.sL")?;
        assert!(auditor.audit(repo_path).is_err());
        let repo_path = RepoPath::from_str("Sure...")?;
        assert!(auditor.audit(repo_path).is_err());

        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn test_audit_invalid_symlink() -> Result<()> {
        let root = TempDir::new()?;
        let other = TempDir::new()?;

        let auditor = PathAuditor::new(&root, true);

        let link = root.as_ref().join("a");
        std::os::unix::fs::symlink(&other, &link)?;
        let canonical_other = other.as_ref().canonicalize()?;
        assert_eq!(fs::read_link(&link)?.canonicalize()?, canonical_other);

        let repo_path = RepoPath::from_str("a/b")?;
        assert!(auditor.audit(repo_path).is_err());

        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn test_audit_caching() -> Result<()> {
        let root = TempDir::new()?;
        let other = TempDir::new()?;

        let path = root.as_ref().join("a");
        fs::create_dir_all(&path)?;

        let auditor = PathAuditor::new(&root, true);

        // Populate the auditor cache.
        let repo_path = RepoPath::from_str("a/b")?;
        auditor.audit(repo_path)?;

        fs::remove_dir_all(&path)?;

        let link = root.as_ref().join("a");
        std::os::unix::fs::symlink(&other, &link)?;
        let canonical_other = other.as_ref().canonicalize()?;
        assert_eq!(fs::read_link(&link)?.canonicalize()?, canonical_other);

        // Even though "a" is now a symlink to outside the repo, the audit will succeed due to the
        // one performed just above.
        let repo_path = RepoPath::from_str("a/b")?;
        auditor.audit(repo_path)?;

        Ok(())
    }

    #[test]
    fn test_valid_paths() {
        let all = FsFeatures::all();
        let none = FsFeatures::empty();
        assert!(audit_invalid_components("a/b/c", none).is_ok());
        assert!(audit_invalid_components("a/b/c", all).is_ok());
        assert!(audit_invalid_components("foo.bar/baz", none).is_ok());
        assert!(audit_invalid_components("foo.bar/baz", all).is_ok());
        assert!(audit_invalid_components("deeply/nested/path/to/file.txt", none).is_ok());
    }

    #[test]
    fn test_empty_components() {
        let f = FsFeatures::empty();
        assert!(audit_invalid_components("", f).is_err(), "empty path");
        assert!(audit_invalid_components("/a", f).is_err(), "leading /");
        assert!(audit_invalid_components("a/", f).is_err(), "trailing /");
        assert!(
            audit_invalid_components("a//b", f).is_err(),
            "consecutive /"
        );
    }

    #[test]
    fn test_hfs_invisible_chars() {
        let hfs = FsFeatures::HFS_STRIP;

        // HFS chars hiding dot-dirs
        assert!(audit_invalid_components("a/.\u{200c}sl/b", hfs).is_err());
        assert!(audit_invalid_components("a/.\u{200d}hg/b", hfs).is_err());
        assert!(audit_invalid_components("a/.\u{200c}\u{200d}sl/b", hfs).is_err());

        // HFS chars hiding "." and ".."
        assert!(audit_invalid_components("a/.\u{feff}/b", hfs).is_err());
        assert!(audit_invalid_components("a/.\u{feff}./b", hfs).is_err());

        // Component that reduces to empty after stripping
        assert!(audit_invalid_components("a/\u{200c}/b", hfs).is_err());

        // HFS chars in a normal component are fine
        assert!(audit_invalid_components("a/foo\u{200c}bar/b", hfs).is_ok());
    }

    #[test]
    fn test_apple_nfd_case_folding() {
        let flags = FsFeatures::APPLE_NFD | FsFeatures::CASE_INSENSITIVE;
        assert!(audit_invalid_components("a/.ſl/b", flags).is_err());
        assert!(audit_invalid_components("a/.ſl/b", FsFeatures::CASE_INSENSITIVE).is_ok());
        assert!(audit_invalid_components("a/.ſl/b", FsFeatures::APPLE_NFD).is_ok());
        assert!(audit_invalid_components("a/.é/b", flags).is_ok());
        assert!(audit_invalid_components("a/.foo/b", flags).is_ok());
        assert!(audit_invalid_components("a/é.foo/b", flags).is_ok());
        assert!(audit_invalid_components("a/．sl/b", flags).is_ok());

        let flags = flags | FsFeatures::HFS_STRIP;
        assert!(audit_invalid_components("a/\u{200c}.ſl/b", flags).is_err());
    }

    #[test]
    fn test_windows_backslash_separator() {
        let bs = FsFeatures::BACKSLASH_SEP;

        // Backslash splits components
        assert!(audit_invalid_components("a\\.sl\\b", bs).is_err());
        assert!(audit_invalid_components("a\\..\\b", bs).is_err());
        assert!(audit_invalid_components("a\\.\\b", bs).is_err());

        // Mixed separators
        assert!(audit_invalid_components("a/.hg\\b", bs).is_err());

        // Without BACKSLASH_SEP, backslash is literal (part of component name)
        assert!(audit_invalid_components("a\\b", FsFeatures::empty()).is_ok());
    }

    #[test]
    fn test_windows_case_insensitive() {
        let ci = FsFeatures::CASE_INSENSITIVE;

        // Case-insensitive dot-dir matching
        assert!(audit_invalid_components("a/.SL/b", ci).is_err());
        assert!(audit_invalid_components("a/.Hg/b", ci).is_err());
        assert!(audit_invalid_components("a/.HG/b", ci).is_err());
        assert!(audit_invalid_components("a/.Sl/b", ci).is_err());

        // Without CASE_INSENSITIVE, uppercase variants are fine
        assert!(audit_invalid_components("a/.SL/b", FsFeatures::empty()).is_ok());
        assert!(audit_invalid_components("a/.HG/b", FsFeatures::empty()).is_ok());
    }

    #[test]
    fn test_windows_shortnames() {
        let wn = FsFeatures::WINDOWS_NAMES;

        assert!(audit_invalid_components("sl~1", wn).is_err());
        assert!(audit_invalid_components("hg~123", wn).is_err());

        assert!(audit_invalid_components("SL~1", wn).is_err());

        // No digits after ~ is fine
        assert!(audit_invalid_components("sl~abc", wn).is_ok());
        // Unknown prefix is fine
        assert!(audit_invalid_components("foo~1", wn).is_ok());
    }

    #[test]
    fn test_windows_trailing_dots() {
        let wn = FsFeatures::WINDOWS_NAMES;

        assert!(audit_invalid_components("file...", wn).is_err());
        assert!(audit_invalid_components("dir./foo", wn).is_err());

        // Without WINDOWS_NAMES, trailing dots are fine
        assert!(audit_invalid_components("file...", FsFeatures::empty()).is_ok());
        assert!(audit_invalid_components("dir./foo", FsFeatures::empty()).is_ok());
    }

    #[test]
    fn test_windows_trailing_spaces() {
        for path in [".sl ", "dir /foo"] {
            assert!(
                audit_invalid_components(path, FsFeatures::WINDOWS_NAMES).is_err(),
                "{path:?}"
            );
            assert!(
                audit_invalid_components(path, FsFeatures::empty()).is_ok(),
                "{path:?}"
            );
        }
    }

    #[test]
    fn test_windows_colons() {
        let wn = FsFeatures::WINDOWS_NAMES;

        // An NTFS alternate data stream names the directory itself.
        assert!(audit_invalid_components(".sl::$INDEX_ALLOCATION", wn).is_err());
        // A drive prefix starts a path of its own.
        assert!(audit_invalid_components("C:/evil", wn).is_err());

        // Without WINDOWS_NAMES, a colon is an ordinary character
        assert!(audit_invalid_components("foo:bar", FsFeatures::empty()).is_ok());
    }

    #[test]
    fn test_hfs_plus_case_insensitive_combined() {
        let f = FsFeatures::HFS_STRIP | FsFeatures::CASE_INSENSITIVE;

        // HFS invisible char + case insensitivity
        assert!(audit_invalid_components("a/.\u{200c}SL/b", f).is_err());
        assert!(audit_invalid_components("a/.\u{feff}Hg/b", f).is_err());
    }

    #[test]
    fn test_all_identity_dotdir() {
        let f = FsFeatures::empty();
        assert!(audit_invalid_components("a/.git/b", f).is_err());

        let f = FsFeatures::WINDOWS_NAMES;
        assert!(audit_invalid_components("a/GiT~1/b", f).is_err());
    }
}
