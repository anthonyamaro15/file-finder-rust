//! File utilities for path processing, sorting, and metadata.

use std::cmp::Reverse;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use super::format::{local_stamp, LocalStamp};

/// Sort order direction.
#[derive(Clone, Debug, PartialEq)]
pub enum SortType {
    ASC,
    DESC,
}

/// Sort criteria for file listings.
#[derive(Clone, Debug, PartialEq)]
pub enum SortBy {
    Name,
    Size,
    DateAdded,
    Default,
}

/// What a listed item is, following a symlink to what it points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    Other,
}

/// A listed item's details, read from disk once with its listing so that drawing never
/// has to read the disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EntryInfo {
    /// None when it couldn't be read: it's gone, or a link to nothing.
    pub kind: Option<EntryKind>,
    /// The item itself is a symlink; the other fields describe what it points at.
    pub is_symlink: bool,
    /// Length in bytes; a folder's is that of its own entry, not its contents.
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// `modified` in local time, so drawing never converts it.
    pub modified_local: Option<LocalStamp>,
    pub created: Option<SystemTime>,
    /// Permission bits.
    pub mode: u32,
    /// Windows: the item itself, not what a link points at, has the Hidden attribute.
    /// Always false elsewhere.
    pub hidden_attribute: bool,
    /// Windows: the item itself has the Hidden and System attributes, what Explorer
    /// calls a protected operating system file. Always false elsewhere.
    pub system_hidden: bool,
}

/// The item's own Hidden attribute, and whether it has System as well.
#[cfg(windows)]
fn hidden_attributes(metadata: &fs::Metadata) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
    let attributes = metadata.file_attributes();
    let hidden = attributes & FILE_ATTRIBUTE_HIDDEN != 0;
    (hidden, hidden && attributes & FILE_ATTRIBUTE_SYSTEM != 0)
}

/// Only Windows has a Hidden attribute.
#[cfg(not(windows))]
fn hidden_attributes(_metadata: &fs::Metadata) -> (bool, bool) {
    (false, false)
}

impl EntryInfo {
    /// Read `path` with one `symlink_metadata`, plus a `metadata` to follow a link.
    pub fn read(path: &Path) -> Self {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        let is_symlink = metadata.file_type().is_symlink();
        let (hidden_attribute, system_hidden) = hidden_attributes(&metadata);
        let metadata = if is_symlink {
            fs::metadata(path)
        } else {
            Ok(metadata)
        };
        let Ok(metadata) = metadata else {
            return Self {
                is_symlink,
                hidden_attribute,
                system_hidden,
                ..Self::default()
            };
        };
        let kind = if metadata.is_file() {
            EntryKind::File
        } else if metadata.is_dir() {
            EntryKind::Folder
        } else {
            EntryKind::Other
        };
        #[cfg(unix)]
        let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions());
        #[cfg(not(unix))]
        let mode = if metadata.permissions().readonly() {
            0o444
        } else {
            0o666
        };
        let modified = metadata.modified().ok();
        Self {
            kind: Some(kind),
            is_symlink,
            size: metadata.len(),
            modified,
            modified_local: modified.and_then(local_stamp),
            created: metadata.created().ok(),
            mode,
            hidden_attribute,
            system_hidden,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == Some(EntryKind::Folder)
    }

    pub fn is_file(&self) -> bool {
        self.kind == Some(EntryKind::File)
    }

    /// Whether `.` hides the item at `path`: a dotfile, or a file with Windows' Hidden
    /// attribute. Folders show, unless Windows marks them Hidden and System: dead ends
    /// such as `My Documents`.
    pub fn is_hidden(&self, path: &Path) -> bool {
        if self.is_dir() {
            return self.system_hidden;
        }
        self.hidden_attribute
            || path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'))
    }

    /// Whether the item called `name` is drawn dim: a dot name, or anything with
    /// Windows' Hidden attribute, folders too.
    pub fn is_dim(&self, name: &str) -> bool {
        self.hidden_attribute || name.starts_with('.')
    }

    /// A file's size; 0 for anything else.
    pub fn file_size(&self) -> u64 {
        if self.is_file() {
            self.size
        } else {
            0
        }
    }

    /// What size order sorts the item by: a folder's total from `folder_total`, which
    /// has none until the folder is sized. A link to a folder counts as empty, since
    /// links are never followed.
    pub fn sort_size(&self, folder_total: impl FnOnce() -> Option<u64>) -> Option<u64> {
        match (self.is_dir(), self.is_symlink) {
            (true, true) => Some(0),
            (true, false) => folder_total(),
            (false, _) => Some(self.size),
        }
    }
}

/// A folder's items in display order, each beside its details.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    pub files: Vec<String>,
    pub info: Vec<EntryInfo>,
}

impl Listing {
    /// Sort by size, each folder by its total from `folder_total`. A folder without
    /// one goes after every sized item, in either direction.
    pub fn sort_by_size(
        &mut self,
        sort_type: &SortType,
        folder_total: impl Fn(&str) -> Option<u64>,
    ) {
        let mut entries: Vec<(String, EntryInfo)> = std::mem::take(&mut self.files)
            .into_iter()
            .zip(std::mem::take(&mut self.info))
            .collect();
        entries.sort_by_cached_key(|(file, info)| {
            size_key(info.sort_size(|| folder_total(file)), sort_type)
        });
        (self.files, self.info) = entries.into_iter().unzip();
    }
}

impl From<Vec<String>> for Listing {
    /// Read the details of paths that didn't come from `read_listing`.
    fn from(files: Vec<String>) -> Self {
        let info = files
            .iter()
            .map(|file| EntryInfo::read(Path::new(file)))
            .collect();
        Self { files, info }
    }
}

/// Sort entries by the specified criteria and direction, using their details.
pub fn sort_entries_by_type(
    sort_by: SortBy,
    sort_type: SortType,
    mut entries: Vec<(PathBuf, EntryInfo)>,
) -> Vec<(PathBuf, EntryInfo)> {
    match sort_type {
        SortType::ASC => match sort_by {
            SortBy::Name => entries.sort_by(|(a, _), (b, _)| {
                a.file_name()
                    .unwrap()
                    .to_ascii_lowercase()
                    .cmp(&b.file_name().unwrap().to_ascii_lowercase())
            }),
            SortBy::Size => {
                entries.sort_by_key(|(_, info)| size_key(info.sort_size(|| None), &SortType::ASC))
            }
            SortBy::DateAdded => entries.sort_by_key(|(_, info)| date_added_key(info)),
            SortBy::Default => {}
        },
        SortType::DESC => match sort_by {
            SortBy::Name => entries.sort_by(|(a, _), (b, _)| {
                b.file_name()
                    .unwrap()
                    .to_ascii_lowercase()
                    .cmp(&a.file_name().unwrap().to_ascii_lowercase())
            }),
            SortBy::Size => {
                entries.sort_by_key(|(_, info)| size_key(info.sort_size(|| None), &SortType::DESC))
            }
            SortBy::DateAdded => entries.sort_by_key(|(_, info)| Reverse(date_added_key(info))),
            SortBy::Default => {}
        },
    }

    entries
}

/// Size sort key: known sizes in `sort_type`'s direction, then unknown ones.
fn size_key(size: Option<u64>, sort_type: &SortType) -> (bool, u64) {
    match (size, sort_type) {
        (Some(size), SortType::ASC) => (false, size),
        (Some(size), SortType::DESC) => (false, u64::MAX - size),
        (None, _) => (true, 0),
    }
}

/// Date sort key: creation time, then modification time, then a fixed epoch for an
/// unreadable entry.
fn date_added_key(info: &EntryInfo) -> SystemTime {
    info.created.or(info.modified).unwrap_or(UNIX_EPOCH)
}

/// Read each entry's details, then filter and sort them: one read per entry, in parallel,
/// that sorting, filtering and drawing all use.
pub fn convert_file_path_to_string(
    entries: Vec<PathBuf>,
    show_hidden: bool,
    sort_by: SortBy,
    sort_type: SortType,
) -> Listing {
    // Folders and files show unless hidden (a folder only on Windows), anything else
    // never.
    let entries: Vec<(PathBuf, EntryInfo)> = entries
        .into_par_iter()
        .map(|path| {
            let info = EntryInfo::read(&path);
            (path, info)
        })
        .filter(|(path, info)| match info.kind {
            Some(EntryKind::Folder | EntryKind::File) => show_hidden || !info.is_hidden(path),
            _ => false,
        })
        .collect();

    let (files, info) = sort_entries_by_type(sort_by, sort_type, entries)
        .into_iter()
        .filter_map(|(path, info)| Some((path.into_os_string().into_string().ok()?, info)))
        .unzip();
    Listing { files, info }
}

/// Read a folder's items, filtered and sorted, each beside its details.
pub fn read_listing(
    start_path: String,
    show_hidden: bool,
    sort_by: SortBy,
    sort_type: &SortType,
) -> anyhow::Result<Listing> {
    let entries = fs::read_dir(start_path)?
        .map(|res| res.map(|e| e.path()))
        .collect::<Result<Vec<_>, io::Error>>()?;

    Ok(convert_file_path_to_string(
        entries,
        show_hidden,
        sort_by,
        sort_type.clone(),
    ))
}

/// Get sorted file paths from a starting directory.
pub fn get_file_path_data(
    start_path: String,
    show_hidden: bool,
    sort_by: SortBy,
    sort_type: &SortType,
) -> anyhow::Result<Vec<String>> {
    Ok(read_listing(start_path, show_hidden, sort_by, sort_type)?.files)
}

/// Check if a path is a file (not a directory).
pub fn is_file(path: String) -> bool {
    match fs::metadata(path) {
        Ok(file) => file.file_type().is_file(),
        Err(_) => false,
    }
}

/// Generate a unique copy path in `new_path` by prefixing the file name with
/// "copy_" (then "copy_2_", "copy_3_", ...) until no entry with that name exists.
pub fn generate_copy_file_dir_name(
    curr_path: impl AsRef<Path>,
    new_path: impl AsRef<Path>,
) -> PathBuf {
    let file_name = curr_path.as_ref().file_name().unwrap_or_default();
    let candidate = |prefix: String| {
        let mut name = OsString::from(prefix);
        name.push(file_name);
        new_path.as_ref().join(name)
    };
    // symlink_metadata also treats dangling symlinks as taken.
    let is_free = |path: &Path| fs::symlink_metadata(path).is_err();

    // First try without a number suffix
    let first = candidate("copy_".to_string());
    if is_free(&first) {
        return first;
    }

    // Generate a unique name using numbered format: copy_2_file.txt, copy_3_file.txt, etc.
    let mut n = 2usize;
    loop {
        let numbered = candidate(format!("copy_{}_", n));
        if is_free(&numbered) {
            return numbered;
        }
        n += 1;
    }
}

/// Check if a path exists.
pub fn check_if_exists(new_path: String) -> bool {
    Path::new(&new_path).try_exists().unwrap_or_default()
}

/// Get the parent directory path from a file path.
pub fn get_curr_path(path: String) -> String {
    Path::new(&path)
        .parent()
        .map(|parent| parent.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn with_info(paths: Vec<PathBuf>) -> Vec<(PathBuf, EntryInfo)> {
        paths
            .into_iter()
            .map(|path| {
                let info = EntryInfo::read(&path);
                (path, info)
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn file_path_data_lists_root() {
        for show_hidden in [false, true] {
            for sort_by in [
                SortBy::Default,
                SortBy::Name,
                SortBy::Size,
                SortBy::DateAdded,
            ] {
                let files =
                    get_file_path_data("/".into(), show_hidden, sort_by, &SortType::ASC).unwrap();
                assert!(!files.is_empty());
                for file in files {
                    let path = Path::new(&file);
                    assert_eq!(path.parent(), Some(Path::new("/")));
                    assert!(
                        show_hidden
                            || path.is_dir()
                            || !path
                                .file_name()
                                .unwrap()
                                .as_encoded_bytes()
                                .starts_with(b".")
                    );
                }
            }
        }
    }

    /// Fail unless each record describes the path beside it.
    pub(crate) fn assert_records_match(files: &[String], info: &[EntryInfo]) {
        assert_eq!(files.len(), info.len());
        for (file, info) in files.iter().zip(info) {
            assert_eq!(*info, EntryInfo::read(Path::new(file)), "{file}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn listing_records_stay_beside_their_paths_whatever_the_sort() {
        let dir = tempfile::tempdir().unwrap();
        for (name, len) in [
            ("b.txt", 300),
            ("a.txt", 10),
            (".hidden", 20),
            ("c.txt", 2000),
        ] {
            fs::write(dir.path().join(name), "x".repeat(len)).unwrap();
        }
        fs::create_dir(dir.path().join("folder")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("folder"), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("dangling")).unwrap();
        let start = dir.path().to_string_lossy().into_owned();

        for show_hidden in [false, true] {
            for sort_by in [
                SortBy::Default,
                SortBy::Name,
                SortBy::Size,
                SortBy::DateAdded,
            ] {
                for sort_type in [SortType::ASC, SortType::DESC] {
                    let listing =
                        read_listing(start.clone(), show_hidden, sort_by.clone(), &sort_type)
                            .unwrap();
                    // Never the dangling link.
                    assert_eq!(listing.files.len(), if show_hidden { 6 } else { 5 });
                    assert_records_match(&listing.files, &listing.info);
                }
            }
        }

        let link = EntryInfo::read(&dir.path().join("link"));
        assert!(link.is_symlink && link.is_dir());
        let dangling = EntryInfo::read(&dir.path().join("dangling"));
        assert!(dangling.is_symlink && dangling.kind.is_none());
    }

    /// Give `path` exactly `attributes`, e.g. `FILE_ATTRIBUTE_HIDDEN`.
    #[cfg(windows)]
    pub(crate) fn set_attributes(path: &Path, attributes: u32) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), attributes) },
            0,
            "{}",
            io::Error::last_os_error()
        );
    }

    #[cfg(windows)]
    #[test]
    fn hidden_and_system_attributes_hide_items_on_windows() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["plain.txt", "hidden.txt", ".dot.txt"] {
            fs::write(path(name), name).unwrap();
        }
        for name in ["plain", "AppData", "Cookies", ".dot"] {
            fs::create_dir(path(name)).unwrap();
        }
        set_attributes(&path("hidden.txt"), FILE_ATTRIBUTE_HIDDEN);
        set_attributes(
            &path("AppData"),
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN,
        );
        set_attributes(
            &path("Cookies"),
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
        );
        let names = |show_hidden| -> Vec<String> {
            let start = dir.path().to_string_lossy().into_owned();
            read_listing(start, show_hidden, SortBy::Name, &SortType::ASC)
                .unwrap()
                .files
                .iter()
                .map(|file| {
                    Path::new(file)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into()
                })
                .collect()
        };

        assert_eq!(names(false), [".dot", "AppData", "plain", "plain.txt"]);
        assert_eq!(
            names(true),
            [
                ".dot",
                ".dot.txt",
                "AppData",
                "Cookies",
                "hidden.txt",
                "plain",
                "plain.txt"
            ]
        );

        // Hidden items are dim, folders too; Hidden and System also counts as Hidden.
        let dim = |name: &str| EntryInfo::read(&path(name)).is_dim(name);
        for name in ["hidden.txt", "AppData", "Cookies", ".dot", ".dot.txt"] {
            assert!(dim(name), "{name}");
        }
        for name in ["plain", "plain.txt"] {
            assert!(!dim(name), "{name}");
        }
    }

    #[test]
    fn file_path_data_reports_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").to_string_lossy().into_owned();

        let error = get_file_path_data(missing.clone(), false, SortBy::Default, &SortType::ASC)
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_path_data_reports_unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let permissions = fs::metadata(dir.path()).unwrap().permissions();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o000)).unwrap();

        let path = dir.path().to_string_lossy().into_owned();
        let result = get_file_path_data(path.clone(), false, SortBy::Default, &SortType::ASC);
        fs::set_permissions(dir.path(), permissions).unwrap();

        let error = result.unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn test_is_file_with_directory() {
        // Current directory should not be a file
        assert!(!is_file(".".to_string()));
    }

    #[test]
    fn test_check_if_exists() {
        // Current directory should exist
        assert!(check_if_exists(".".to_string()));
        // Random path should not exist
        assert!(!check_if_exists("/nonexistent/path/12345".to_string()));
    }

    #[test]
    fn test_get_curr_path() {
        assert_eq!(get_curr_path("/foo/bar/baz.txt".to_string()), "/foo/bar");
        assert_eq!(get_curr_path("/foo/bar".to_string()), "/foo");
        assert_eq!(get_curr_path("/foo".to_string()), "/");
    }

    #[test]
    fn date_sort_is_deterministic_with_missing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = vec![dir.path().join("missing")];
        for name in ["b.txt", "a.txt", "c.txt"] {
            fs::write(dir.path().join(name), name).unwrap();
            entries.push(dir.path().join(name));
        }
        let entries = with_info(entries);

        for (sort_type, missing_index) in [(SortType::ASC, 0), (SortType::DESC, 3)] {
            let first = sort_entries_by_type(SortBy::DateAdded, sort_type.clone(), entries.clone());
            let second = sort_entries_by_type(SortBy::DateAdded, sort_type, first.clone());
            assert_eq!(first, second);
            // The missing entry falls back to UNIX_EPOCH, the oldest possible date.
            assert_eq!(first[missing_index].0, dir.path().join("missing"));
        }
    }

    #[test]
    fn size_sort_orders_by_length() {
        let dir = tempfile::tempdir().unwrap();
        let entries = with_info(
            [("big", 3), ("small", 1), ("mid", 2)]
                .into_iter()
                .map(|(name, len)| {
                    let path = dir.path().join(name);
                    fs::write(&path, "x".repeat(len)).unwrap();
                    path
                })
                .collect(),
        );
        let names = |sorted: Vec<(PathBuf, EntryInfo)>| -> Vec<String> {
            sorted
                .iter()
                .map(|(path, _)| path.file_name().unwrap().to_string_lossy().to_string())
                .collect()
        };

        let asc = sort_entries_by_type(SortBy::Size, SortType::ASC, entries.clone());
        assert_eq!(names(asc), ["small", "mid", "big"]);
        let desc = sort_entries_by_type(SortBy::Size, SortType::DESC, entries);
        assert_eq!(names(desc), ["big", "mid", "small"]);
    }

    #[cfg(unix)]
    #[test]
    fn size_sort_orders_folders_by_total_and_unsized_ones_last_either_way() {
        let dir = tempfile::tempdir().unwrap();
        for (name, len) in [("one", 1), ("three", 3)] {
            fs::write(dir.path().join(name), "x".repeat(len)).unwrap();
        }
        for name in ["two", "four", "unsized"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::os::unix::fs::symlink(dir.path().join("four"), dir.path().join("link")).unwrap();
        let start = dir.path().to_string_lossy().into_owned();
        let listing = read_listing(start, false, SortBy::Name, &SortType::ASC).unwrap();
        let name = |file: &str| {
            Path::new(file)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        let total = |file: &str| match name(file).as_str() {
            "two" => Some(2),
            "four" => Some(4),
            _ => None,
        };

        for (sort_type, expected) in [
            (
                SortType::ASC,
                ["link", "one", "two", "three", "four", "unsized"],
            ),
            (
                SortType::DESC,
                ["four", "three", "two", "one", "link", "unsized"],
            ),
        ] {
            let mut sorted = listing.clone();
            sorted.sort_by_size(&sort_type, total);
            let names: Vec<String> = sorted.files.iter().map(|file| name(file)).collect();
            assert_eq!(names, expected, "{sort_type:?}");
            assert_records_match(&sorted.files, &sorted.info);
        }
    }

    #[test]
    fn copy_name_adds_numbered_suffix_when_taken() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("file.txt");
        for name in ["file.txt", "copy_file.txt", "copy_2_file.txt"] {
            fs::write(dir.path().join(name), "").unwrap();
        }

        assert_eq!(
            generate_copy_file_dir_name(&src, dir.path()),
            dir.path().join("copy_3_file.txt")
        );
    }

    #[test]
    fn copy_name_without_file_name_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            generate_copy_file_dir_name(Path::new("/"), dir.path()),
            dir.path().join("copy_")
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_name_keeps_non_utf8_file_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(OsStr::from_bytes(b"bad\xff.txt"));

        let first = generate_copy_file_dir_name(&src, dir.path());
        assert_eq!(
            first,
            dir.path().join(OsStr::from_bytes(b"copy_bad\xff.txt"))
        );

        // Some filesystems (e.g. APFS) reject non-UTF-8 names; check collisions where allowed.
        if fs::write(&first, "").is_ok() {
            let second = generate_copy_file_dir_name(&src, dir.path());
            assert_eq!(
                second,
                dir.path().join(OsStr::from_bytes(b"copy_2_bad\xff.txt"))
            );
        }
    }
}
