//! Path helpers shared by code that resolves or takes paths apart.

use std::io;
use std::path::{Path, PathBuf};

/// `path` absolute with links resolved, as `fs::canonicalize` gives it, but on Windows
/// without the `\\?\` prefix whenever the plain spelling means the same: those paths
/// are stored, compared and shown, and the prefix confuses all three.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// A test path written with `/`, spelled as a real run spells it here: unchanged off
/// Windows; on Windows with `\`, on drive C: when absolute (`/h/a` is `C:\h\a`).
#[cfg(test)]
pub fn native(path: &str) -> String {
    if cfg!(windows) {
        let path = path.replace('/', "\\");
        if path.starts_with('\\') {
            format!("C:{path}")
        } else {
            path
        }
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn canonicalize_resolves_an_existing_folder_and_fails_for_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let through_dot = dir.path().join("sub").join("..").join("sub");
        let resolved = canonicalize(&through_dot).unwrap();
        assert!(resolved.is_absolute() && resolved.is_dir(), "{resolved:?}");
        assert_eq!(resolved.file_name().unwrap(), "sub");
        assert!(!resolved.components().any(|c| c.as_os_str() == ".."));
        assert!(canonicalize(dir.path().join("missing")).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn canonicalize_is_the_standard_one_off_windows() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            canonicalize(dir.path()).unwrap(),
            fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn canonicalize_drops_the_verbatim_prefix_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let verbatim = fs::canonicalize(dir.path()).unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
        let plain = canonicalize(dir.path()).unwrap();
        assert!(!plain.to_string_lossy().starts_with(r"\\?\"), "{plain:?}");
        // The same folder: only the prefix went.
        assert_eq!(
            plain.to_string_lossy(),
            verbatim.to_string_lossy()[r"\\?\".len()..]
        );
    }
}
