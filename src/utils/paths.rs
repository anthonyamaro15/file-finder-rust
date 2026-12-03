//! Path helpers shared by code that resolves or takes paths apart.

use std::io;
use std::path::{is_separator, Path, PathBuf, MAIN_SEPARATOR};

/// `path` absolute with links resolved, as `fs::canonicalize` gives it, but on Windows
/// without the `\\?\` prefix whenever the plain spelling means the same: those paths
/// are stored, compared and shown, and the prefix confuses all three.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// `name` inside the folder `dir`, joined with the native separator unless `dir` already
/// ends in one (a root such as `/` or `C:\`). Unlike `Path::join`, a `name` that looks
/// absolute never replaces `dir`, so it's safe on a name not yet validated.
pub fn join_name(dir: &str, name: &str) -> String {
    let mut path = dir.to_string();
    if !path.ends_with(is_separator) {
        path.push(MAIN_SEPARATOR);
    }
    path.push_str(name);
    path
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

    #[test]
    fn join_name_adds_one_native_separator_and_never_replaces_the_folder() {
        assert_eq!(join_name(&native("/w"), "a.txt"), native("/w/a.txt"));
        assert_eq!(join_name(&native("/"), "a.txt"), native("/a.txt"));
        // Left for validation to refuse, not turned into another path.
        assert_eq!(join_name("/w", "/etc"), format!("/w{MAIN_SEPARATOR}/etc"));
    }

    #[cfg(windows)]
    #[test]
    fn join_name_spells_a_windows_folder_natively() {
        assert_eq!(join_name(r"C:\Users\me", "a.txt"), r"C:\Users\me\a.txt");
        assert_eq!(join_name(r"C:\", "a.txt"), r"C:\a.txt");
        assert_eq!(
            join_name(r"\\server\share\", "a.txt"),
            r"\\server\share\a.txt"
        );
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
