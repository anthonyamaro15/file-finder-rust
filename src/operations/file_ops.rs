//! File operations: create, delete, and rename files and directories.

use std::fs::{self, File};
use std::io;
use std::path::{is_separator, Path, PathBuf};
use std::sync::{atomic::AtomicBool, mpsc};
use std::thread;

use log::warn;
use walkdir::WalkDir;

use crate::app::App;
use crate::errors::{validation, FileOperationError, FileOperationResult};
use crate::operations::copy::copy_dir_file_helper_cancellable;
use crate::utils::paths::join_name;

/// Progress message for delete operations.
#[derive(Debug, Clone)]
pub enum DeleteMessage {
    /// Counting files before deletion
    Counting { files_counted: usize },
    /// Progress during deletion
    Progress {
        files_deleted: usize,
        total_files: usize,
        current_file: String,
    },
    /// Deletion completed
    Completed { success: bool, message: String },
    /// Error occurred
    Error(String),
}

/// Remove anything but a real directory. Windows removes a directory link (a
/// directory symlink or junction) only with `remove_dir`, which leaves the target alone.
pub(crate) fn remove_link_or_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        if fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_symlink() && metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
        }) {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}

/// Remove an empty real directory. Windows refuses a folder with the read-only
/// attribute, which doesn't protect folders (Explorer sets it on customized ones),
/// so clear it and try once more, putting it back if that fails too.
fn remove_empty_dir(path: &Path) -> io::Result<()> {
    let error = match fs::remove_dir(path) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    #[cfg(windows)]
    if error.kind() == io::ErrorKind::PermissionDenied {
        if let Ok(metadata) = fs::symlink_metadata(path) {
            let original = metadata.permissions();
            if metadata.is_dir() && !metadata.is_symlink() && original.readonly() {
                let mut writable = original.clone();
                // The lint warns about Unix modes; this only clears the attribute.
                #[allow(clippy::permissions_set_readonly_false)]
                writable.set_readonly(false);
                if fs::set_permissions(path, writable).is_ok() {
                    return fs::remove_dir(path).inspect_err(|_| {
                        let _ = fs::set_permissions(path, original);
                    });
                }
            }
        }
    }
    Err(error)
}

/// Delete a file at the specified path.
pub fn delete_file(file_path: &str) -> FileOperationResult<()> {
    let path = Path::new(file_path);

    // A link can be deleted even if its target is missing or read-only.
    if !path.is_symlink() {
        validation::validate_path_exists(path)?;
        validation::validate_permissions(path, "delete")?;
    }

    // Attempt to delete the file
    remove_link_or_file(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => {
            FileOperationError::permission_denied(path, "Cannot delete file - check permissions")
        }
        io::ErrorKind::NotFound => FileOperationError::file_not_found(path),
        _ => FileOperationError::from(e),
    })?;

    Ok(())
}

/// Delete a directory and all its contents at the specified path.
pub fn delete_dir(dir_path: &str) -> FileOperationResult<()> {
    let path = Path::new(dir_path);

    if path.is_symlink() {
        return delete_file(dir_path);
    }

    // Validate directory exists
    validation::validate_path_exists(path)?;

    // Validate permissions
    validation::validate_permissions(path, "delete")?;

    // Attempt to delete the directory
    fs::remove_dir_all(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => FileOperationError::permission_denied(
            path,
            "Cannot delete directory - check permissions",
        ),
        io::ErrorKind::NotFound => FileOperationError::file_not_found(path),
        _ => FileOperationError::from(e),
    })?;

    Ok(())
}

/// Delete a file or directory based on its type.
pub fn handle_delete_based_on_type(file_path: &str) -> FileOperationResult<()> {
    let path = Path::new(file_path);

    let metadata = fs::symlink_metadata(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => {
            FileOperationError::permission_denied(path, "Cannot read file information")
        }
        io::ErrorKind::NotFound => FileOperationError::file_not_found(path),
        _ => FileOperationError::from(e),
    })?;

    if metadata.is_dir() {
        delete_dir(file_path)
    } else {
        delete_file(file_path)
    }
}

/// Delete a file or directory asynchronously with progress updates.
/// Returns a receiver for progress messages.
pub fn delete_with_progress(file_path: &str) -> mpsc::Receiver<DeleteMessage> {
    let (tx, rx) = mpsc::channel();
    let path = file_path.to_string();

    thread::spawn(move || {
        let src = Path::new(&path);

        let metadata = match fs::symlink_metadata(src) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let _ = tx.send(DeleteMessage::Completed {
                    success: true,
                    message: "File already deleted".to_string(),
                });
                return;
            }
            Err(e) => {
                let _ = tx.send(DeleteMessage::Error(format!(
                    "Failed to read '{}': {}",
                    src.display(),
                    e
                )));
                return;
            }
        };

        if metadata.file_type().is_symlink() || metadata.is_file() {
            // Single file or symlink delete - quick operation
            let file_name = src
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();

            let _ = tx.send(DeleteMessage::Progress {
                files_deleted: 0,
                total_files: 1,
                current_file: file_name.clone(),
            });

            match remove_link_or_file(src) {
                Ok(()) => {
                    let _ = tx.send(DeleteMessage::Completed {
                        success: true,
                        message: format!("Deleted: {}", file_name),
                    });
                }
                Err(e) => {
                    let _ = tx.send(DeleteMessage::Error(format!(
                        "Failed to delete '{}': {}",
                        file_name, e
                    )));
                }
            }
        } else if metadata.is_dir() {
            // Directory delete - collect files first, then delete in reverse order
            // (files first, then directories from deepest to shallowest)

            // Count files first
            let _ = tx.send(DeleteMessage::Counting { files_counted: 0 });

            let mut failed = 0;
            let mut first_error = None;
            let mut entries: Vec<_> = WalkDir::new(src)
                .follow_links(false)
                .follow_root_links(false)
                .into_iter()
                .filter_map(|entry| match entry {
                    Ok(entry) => Some(entry),
                    Err(e) => {
                        failed += 1;
                        first_error.get_or_insert_with(|| e.to_string());
                        None
                    }
                })
                .collect();

            let file_count = entries.len() + failed;
            let _ = tx.send(DeleteMessage::Counting {
                files_counted: file_count,
            });

            // Sort by depth (deepest first) so we delete children before parents
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.depth()));

            let mut deleted = 0;
            const UPDATE_INTERVAL: usize = 100;

            for (index, entry) in entries.iter().enumerate() {
                let entry_path = entry.path();
                let file_name = entry_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();

                let result = if entry.file_type().is_dir() {
                    remove_empty_dir(entry_path)
                } else {
                    remove_link_or_file(entry_path)
                };

                match result {
                    Ok(()) => deleted += 1,
                    Err(e) => {
                        warn!("Failed to delete '{}': {}", entry_path.display(), e);
                        failed += 1;
                        first_error
                            .get_or_insert_with(|| format!("{}: {}", entry_path.display(), e));
                    }
                }

                if (index + 1) % UPDATE_INTERVAL == 0 || index + 1 == entries.len() {
                    let _ = tx.send(DeleteMessage::Progress {
                        files_deleted: deleted,
                        total_files: file_count,
                        current_file: file_name,
                    });
                }
            }

            let _ = tx.send(DeleteMessage::Completed {
                success: failed == 0,
                message: match first_error {
                    Some(error) => format!(
                        "Deleted {} of {} items; {} failed (first error: {})",
                        deleted, file_count, failed, error
                    ),
                    None => format!("Deleted {} items", deleted),
                },
            });
        }
    });

    rx
}

/// Create a new directory.
pub fn create_new_dir(current_file_path: String, new_item: String) -> FileOperationResult<()> {
    // Validate the directory name
    validation::validate_filename(&new_item)?;

    let append_path = join_name(&current_file_path, &new_item);
    let path = Path::new(&append_path);

    // Validate that the directory doesn't already exist
    validation::validate_path_not_exists(path)?;

    // Validate parent directory permissions
    validation::validate_permissions(path, "create")?;

    // Create the directory
    fs::create_dir(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => FileOperationError::permission_denied(
            path,
            "Cannot create directory - check permissions",
        ),
        io::ErrorKind::AlreadyExists => FileOperationError::already_exists(path),
        io::ErrorKind::NotFound => {
            FileOperationError::file_not_found(Path::new(&current_file_path))
        }
        _ => FileOperationError::from(e),
    })?;

    Ok(())
}

/// Create a new file.
pub fn create_new_file(current_file_path: String, file_name: String) -> FileOperationResult<()> {
    // Validate the filename
    validation::validate_filename(&file_name)?;

    let append_path = join_name(&current_file_path, &file_name);
    let path = Path::new(&append_path);

    // Validate that the file doesn't already exist
    validation::validate_path_not_exists(path)?;

    // Validate parent directory permissions
    validation::validate_permissions(path, "create")?;

    // Create the file
    File::create_new(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => {
            FileOperationError::permission_denied(path, "Cannot create file - check permissions")
        }
        io::ErrorKind::AlreadyExists => FileOperationError::already_exists(path),
        io::ErrorKind::NotFound => {
            FileOperationError::file_not_found(Path::new(&current_file_path))
        }
        _ => FileOperationError::from(e),
    })?;

    Ok(())
}

/// Create a file, or a folder when the name ends with `/`. Folders on the way
/// (`docs/todo.md`, `a/b/c/`) are created too, or reused if they exist; if a later
/// step fails, the ones created here are removed again. Returns the top-most new
/// entry, so its folders can be indexed. On Windows `\` works wherever `/` does.
pub fn create_item_based_on_type(
    current_file_path: String,
    new_item: String,
) -> FileOperationResult<PathBuf> {
    if let Some(first) = new_item.chars().next().filter(|&c| is_separator(c)) {
        return Err(FileOperationError::invalid_name(
            &new_item,
            &format!("Cannot start with {first} (names are relative to this folder)"),
        ));
    }
    if let Some((a, b)) = new_item
        .chars()
        .zip(new_item.chars().skip(1))
        .find(|&(a, b)| is_separator(a) && is_separator(b))
    {
        return Err(FileOperationError::invalid_name(
            &new_item,
            &format!("Cannot contain {a}{b}"),
        ));
    }
    let is_dir = new_item.ends_with(is_separator);
    let names: Vec<&str> = new_item
        .strip_suffix(is_separator)
        .unwrap_or(&new_item)
        .split(is_separator)
        .collect();
    for name in &names {
        validation::validate_filename(name)?;
    }
    let (last, parents) = names.split_last().expect("split yields a name");

    let mut dir = PathBuf::from(&current_file_path);
    let mut created = Vec::new();
    let result = (|| -> FileOperationResult<()> {
        for name in parents {
            let parent = dir.to_string_lossy().into_owned();
            dir.push(name);
            // symlink_metadata so a link is never followed out of this folder.
            match fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.is_dir() => continue,
                Ok(metadata) => {
                    let kind = if metadata.is_symlink() {
                        "a link"
                    } else {
                        "a file"
                    };
                    return Err(FileOperationError::Io {
                        message: format!("'{name}' is {kind}, not a folder"),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            create_new_dir(parent, name.to_string())?;
            created.push(dir.clone());
        }
        let dir = dir.to_string_lossy().into_owned();
        if is_dir {
            create_new_dir(dir, last.to_string())
        } else {
            create_new_file(dir, last.to_string())
        }
    })();

    if result.is_err() {
        // Deepest first; remove_dir only removes them while they're still empty.
        for dir in created.iter().rev() {
            if let Err(e) = fs::remove_dir(dir) {
                warn!("Could not remove '{}': {}", dir.display(), e);
            }
        }
    }
    result.map(|()| created.into_iter().next().unwrap_or_else(|| dir.join(last)))
}

/// Move a file or directory to a new location.
/// Falls back to copy+delete for cross-filesystem moves.
pub fn move_file_or_dir(src_path: &str, dest_dir: &str) -> FileOperationResult<()> {
    move_file_or_dir_cancellable(src_path, dest_dir, &AtomicBool::new(false))
}

/// Cancel cross-device moves only while copying; source deletion must finish.
pub fn move_file_or_dir_cancellable(
    src_path: &str,
    dest_dir: &str,
    cancel: &AtomicBool,
) -> FileOperationResult<()> {
    let src = Path::new(src_path);
    let src_name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FileOperationError::file_not_found(src))?;

    let dest = Path::new(dest_dir).join(src_name);

    // Validate the links themselves, including dangling sources and destinations.
    fs::symlink_metadata(src).map_err(FileOperationError::from)?;
    match fs::symlink_metadata(&dest) {
        Ok(_) => return Err(FileOperationError::already_exists(&dest)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(FileOperationError::from(e)),
    }

    // Try fs::rename first (fast path for same filesystem)
    match fs::rename(src, &dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            // If the destination is on another drive, fall back to copy+delete
            if crosses_devices(&e) {
                copy_then_delete(src, &dest, cancel)
            } else {
                Err(match e.kind() {
                    io::ErrorKind::PermissionDenied => FileOperationError::permission_denied(
                        src,
                        "Cannot move - check permissions",
                    ),
                    io::ErrorKind::NotFound => FileOperationError::file_not_found(src),
                    io::ErrorKind::AlreadyExists => FileOperationError::already_exists(&dest),
                    _ => FileOperationError::from(e),
                })
            }
        }
    }
}

/// Whether a rename failed only because the destination is on another drive:
/// `EXDEV` on Unix, `ERROR_NOT_SAME_DEVICE` on Windows.
fn crosses_devices(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE;
        error.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE as i32)
    }
    #[cfg(not(windows))]
    {
        error.raw_os_error() == Some(18)
    }
}

/// Cross-device fallback: remove the source only after a successful copy.
fn copy_then_delete(src: &Path, dest: &Path, cancel: &AtomicBool) -> FileOperationResult<()> {
    // Copying skips special files, so reject them before creating a destination
    // that would otherwise lead to deleting the uncopied source entries.
    for entry in WalkDir::new(src)
        .follow_links(false)
        .follow_root_links(false)
        .min_depth(1)
    {
        let entry = entry.map_err(|e| FileOperationError::Io {
            message: e.to_string(),
        })?;
        let file_type = entry.file_type();
        if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
            return Err(FileOperationError::UnsupportedOperation {
                operation: "Moving a folder containing special files (sockets, pipes, devices) to another drive"
                    .to_string(),
                path: entry.path().display().to_string(),
            });
        }
    }

    copy_dir_file_helper_cancellable(src, dest, cancel).map_err(|e| FileOperationError::Io {
        message: e.to_string(),
    })?;
    // The copy is committed. Ignore cancellation once source deletion starts.
    handle_delete_based_on_type(
        src.to_str()
            .ok_or_else(|| FileOperationError::InvalidPath {
                path: src.display().to_string(),
            })?,
    )
}

/// Rename a file or directory using app state for paths.
pub fn handle_rename(app: &App) -> FileOperationResult<()> {
    // Validate the new filename
    validation::validate_filename(&app.create_edit_file_name)?;

    let curr_path = join_name(&app.current_path_to_edit, &app.current_name_to_edit);
    let new_path = join_name(&app.current_path_to_edit, &app.create_edit_file_name);

    let old_path = Path::new(&curr_path);
    let new_path_obj = Path::new(&new_path);

    // Validate the old file exists
    validation::validate_path_exists(old_path)?;

    // Validate the new path doesn't already exist
    validation::validate_path_not_exists(new_path_obj)?;

    // Validate permissions for rename operation
    validation::validate_permissions(new_path_obj, "rename")?;

    // Attempt the rename
    fs::rename(old_path, new_path_obj).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => {
            FileOperationError::permission_denied(old_path, "Cannot rename - check permissions")
        }
        io::ErrorKind::NotFound => FileOperationError::file_not_found(old_path),
        io::ErrorKind::AlreadyExists => FileOperationError::already_exists(new_path_obj),
        _ => FileOperationError::from(e),
    })?;

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn wait_for_delete(path: &Path) {
        let receiver = delete_with_progress(path.to_str().unwrap());
        loop {
            match receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            {
                DeleteMessage::Completed { success, message } => {
                    assert!(success, "{}", message);
                    break;
                }
                DeleteMessage::Error(message) => panic!("{}", message),
                _ => {}
            }
        }
    }

    #[test]
    fn delete_with_progress_removes_only_symlinks() {
        let target = tempdir().unwrap();
        let links = tempdir().unwrap();
        let file = target.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();

        for (name, destination) in [
            ("directory", target.path().to_path_buf()),
            ("file", file.clone()),
            ("dangling", target.path().join("missing")),
        ] {
            let link = links.path().join(name);
            symlink(destination, &link).unwrap();
            wait_for_delete(&link);
            assert!(fs::symlink_metadata(&link).is_err());
            assert!(target.path().is_dir());
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    #[test]
    fn delete_directory_preserves_nested_symlink_targets() {
        let outside = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let file = outside.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();

        for name in ["async", "sync"] {
            let directory = parent.path().join(name);
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join("delete.txt"), "delete").unwrap();
            symlink(outside.path(), directory.join("link")).unwrap();
            symlink(outside.path().join("missing"), directory.join("dangling")).unwrap();
            if name == "async" {
                wait_for_delete(&directory);
            } else {
                handle_delete_based_on_type(directory.to_str().unwrap()).unwrap();
            }
            assert!(!directory.exists());
            assert!(outside.path().is_dir());
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    #[test]
    fn synchronous_delete_helpers_remove_only_symlinks() {
        let target = tempdir().unwrap();
        let links = tempdir().unwrap();
        let file = target.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();

        for delete in [handle_delete_based_on_type, delete_file, delete_dir] {
            for (name, destination) in [
                ("directory", target.path().to_path_buf()),
                ("file", file.clone()),
                ("dangling", target.path().join("missing")),
            ] {
                let link = links.path().join(name);
                symlink(destination, &link).unwrap();
                delete(link.to_str().unwrap()).unwrap();
                assert!(fs::symlink_metadata(&link).is_err());
                assert!(target.path().is_dir());
                assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
            }
        }
    }

    #[test]
    fn delete_with_progress_reports_failed_removals() {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses directory write permissions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let locked = src.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("keep"), "keep").unwrap();
        fs::write(src.join("removable"), "remove").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let receiver = delete_with_progress(src.to_str().unwrap());
        let completion = loop {
            match receiver.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(DeleteMessage::Completed { success, message }) => break Ok((success, message)),
                Ok(DeleteMessage::Error(message)) => break Err(message),
                Ok(_) => {}
                Err(error) => break Err(error.to_string()),
            }
        };
        // Restore permissions before assertions, including on failure.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let (success, message) = completion.unwrap();
        assert!(!success, "{message}");
        assert!(
            message.contains("Deleted 1 of 4 items; 3 failed"),
            "{message}"
        );
        assert!(
            message.contains(locked.join("keep").to_str().unwrap()),
            "{message}"
        );
        assert_eq!(fs::read_to_string(locked.join("keep")).unwrap(), "keep");
        assert!(!src.join("removable").exists());
    }

    #[test]
    fn copy_then_delete_rejects_special_files_before_copying() {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        fs::create_dir_all(src.join("nested")).unwrap();
        let file = src.join("keep.txt");
        fs::write(&file, "keep").unwrap();
        let socket = src.join("nested/socket");
        let _listener = UnixListener::bind(&socket).unwrap();

        let error = copy_then_delete(&src, &dest, &AtomicBool::new(false)).unwrap_err();

        match error {
            FileOperationError::UnsupportedOperation { path, .. } => {
                assert_eq!(Path::new(&path), socket);
            }
            other => panic!("Expected an unsupported operation error, got {other}"),
        }
        assert!(src.is_dir());
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        assert!(fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket());
        assert!(fs::symlink_metadata(&dest).is_err());
    }

    #[test]
    fn copy_then_delete_cancelled_copy_keeps_source() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("nested/data"), b"original\0bytes").unwrap();
        let cancel = AtomicBool::new(true);

        let error = copy_then_delete(&src, &dest, &cancel).unwrap_err();

        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(!dest.exists());
        assert_eq!(
            fs::read(src.join("nested/data")).unwrap(),
            b"original\0bytes"
        );
    }

    #[test]
    fn copy_then_delete_moves_regular_directory_contents() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("file.txt"), "top level").unwrap();
        fs::write(src.join("nested/child.txt"), "nested content").unwrap();

        copy_then_delete(&src, &dest, &AtomicBool::new(false)).unwrap();

        assert!(!src.exists());
        assert_eq!(
            fs::read_to_string(dest.join("file.txt")).unwrap(),
            "top level"
        );
        assert_eq!(
            fs::read_to_string(dest.join("nested/child.txt")).unwrap(),
            "nested content"
        );
    }

    #[test]
    fn copy_then_delete_preserves_root_symlink() {
        let tmp = tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        symlink("outside", &src).unwrap();
        copy_then_delete(&src, &dest, &AtomicBool::new(false)).unwrap();
        assert!(fs::symlink_metadata(&dest)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&dest).unwrap(), Path::new("outside"));
        assert!(fs::symlink_metadata(&src).is_err());
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
    }

    #[test]
    fn copy_then_delete_preserves_directory_links_and_loop() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        let outside = tmp.path().join("outside");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        fs::write(src.join("real.txt"), "data").unwrap();
        symlink("../outside", src.join("link")).unwrap();
        symlink(".", src.join("loop")).unwrap();
        copy_then_delete(&src, &dest, &AtomicBool::new(false)).unwrap();
        for (name, target) in [("link", "../outside"), ("loop", ".")] {
            assert!(fs::symlink_metadata(dest.join(name))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read_link(dest.join(name)).unwrap(), Path::new(target));
        }
        assert!(!src.exists());
        assert_eq!(fs::read_to_string(dest.join("real.txt")).unwrap(), "data");
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn copy_then_delete_keeps_source_on_copy_failure() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root can read the locked file
        }
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("destination");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("keep"), "keep").unwrap();
        fs::write(src.join("locked"), "locked").unwrap();
        fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        assert!(copy_then_delete(&src, &dest, &AtomicBool::new(false)).is_err());
        assert_eq!(fs::read_to_string(src.join("keep")).unwrap(), "keep");
        assert!(src.join("locked").exists());
        assert!(fs::symlink_metadata(&dest).is_err());
    }

    #[test]
    fn move_preserves_dangling_root_and_rejects_existing_link() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest_dir = tmp.path().join("destination");
        fs::create_dir(&dest_dir).unwrap();
        symlink("missing", &src).unwrap();
        move_file_or_dir(src.to_str().unwrap(), dest_dir.to_str().unwrap()).unwrap();
        let dest = dest_dir.join("source");
        assert_eq!(fs::read_link(&dest).unwrap(), Path::new("missing"));
        assert!(fs::symlink_metadata(&src).is_err());
        fs::write(&src, "keep").unwrap();
        assert!(move_file_or_dir(src.to_str().unwrap(), dest_dir.to_str().unwrap()).is_err());
        assert_eq!(fs::read_link(&dest).unwrap(), Path::new("missing"));
        assert_eq!(fs::read_to_string(&src).unwrap(), "keep");
    }

    #[test]
    fn crosses_devices_recognises_only_exdev() {
        assert!(crosses_devices(&io::Error::from_raw_os_error(18)));
        // EACCES
        assert!(!crosses_devices(&io::Error::from_raw_os_error(13)));
    }
}

#[cfg(all(test, windows))]
pub(crate) mod windows_tests {
    use super::*;
    use tempfile::tempdir;

    /// Junctions need no privilege; `mklink /J` makes them the way users do.
    pub(crate) fn make_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed for {}", link.display());
        assert!(fs::symlink_metadata(link).unwrap().is_symlink());
    }

    fn wait_for_delete(path: &Path) {
        let receiver = delete_with_progress(path.to_str().unwrap());
        loop {
            match receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            {
                DeleteMessage::Completed { success, message } => {
                    assert!(success, "{}", message);
                    break;
                }
                DeleteMessage::Error(message) => panic!("{}", message),
                _ => {}
            }
        }
    }

    #[test]
    fn deleting_a_junction_keeps_its_target_on_windows() {
        let target = tempdir().unwrap();
        let links = tempdir().unwrap();
        let file = target.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();
        let link = links.path().join("junction");

        for delete in [handle_delete_based_on_type, delete_file, delete_dir] {
            make_junction(&link, target.path());
            delete(link.to_str().unwrap()).unwrap();
            assert!(fs::symlink_metadata(&link).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }

        make_junction(&link, target.path());
        wait_for_delete(&link);
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
    }

    #[test]
    fn deleting_a_folder_with_a_junction_keeps_its_target_on_windows() {
        let outside = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let file = outside.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();

        for name in ["async", "sync"] {
            let directory = parent.path().join(name);
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join("delete.txt"), "delete").unwrap();
            make_junction(&directory.join("junction"), outside.path());
            if name == "async" {
                wait_for_delete(&directory);
            } else {
                handle_delete_based_on_type(directory.to_str().unwrap()).unwrap();
            }
            assert!(fs::symlink_metadata(&directory).is_err());
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    #[test]
    fn deleting_a_directory_symlink_keeps_its_target_on_windows() {
        let target = tempdir().unwrap();
        let links = tempdir().unwrap();
        let file = target.path().join("keep.txt");
        fs::write(&file, "keep").unwrap();
        let link = links.path().join("link");

        for asynchronous in [false, true] {
            if let Err(e) = std::os::windows::fs::symlink_dir(target.path(), &link) {
                if e.raw_os_error() == Some(1314) {
                    eprintln!("Skipping: this account cannot create symbolic links");
                    return;
                }
                panic!("{e}");
            }
            if asynchronous {
                wait_for_delete(&link);
            } else {
                handle_delete_based_on_type(link.to_str().unwrap()).unwrap();
            }
            assert!(fs::symlink_metadata(&link).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    fn set_readonly(path: &Path, readonly: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(readonly);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// A read-only folder holding a file, at `parent/name`.
    fn make_readonly_folder(parent: &Path, name: &str) -> PathBuf {
        let folder = parent.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("inside.txt"), "delete").unwrap();
        set_readonly(&folder, true);
        assert!(fs::metadata(&folder).unwrap().permissions().readonly());
        folder
    }

    #[test]
    fn delete_with_progress_removes_a_read_only_folder_on_windows() {
        let tmp = tempdir().unwrap();
        let folder = make_readonly_folder(tmp.path(), "rofolder");
        wait_for_delete(&folder);
        assert!(fs::symlink_metadata(&folder).is_err());
    }

    #[test]
    fn delete_with_progress_removes_a_nested_read_only_folder_on_windows() {
        let tmp = tempdir().unwrap();
        let outer = tmp.path().join("outer");
        make_readonly_folder(&outer, "rofolder");
        wait_for_delete(&outer);
        assert!(fs::symlink_metadata(&outer).is_err());
    }

    #[test]
    fn delete_removes_read_only_folders_on_windows() {
        let tmp = tempdir().unwrap();
        let top = make_readonly_folder(tmp.path(), "rofolder");
        let outer = tmp.path().join("outer");
        let nested = make_readonly_folder(&outer, "rofolder");
        make_readonly_folder(&nested, "deeper");

        for folder in [&top, &outer] {
            handle_delete_based_on_type(folder.to_str().unwrap()).unwrap();
            assert!(fs::symlink_metadata(folder).is_err());
        }
    }

    #[test]
    fn delete_still_refuses_a_read_only_file_on_windows() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("locked.txt");
        fs::write(&file, "keep").unwrap();
        set_readonly(&file, true);

        let result = handle_delete_based_on_type(file.to_str().unwrap());
        let exists = file.exists();
        set_readonly(&file, false);

        let error = result.unwrap_err();
        assert!(error.to_string().contains("File is read-only"), "{error}");
        assert!(exists);
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
    }

    #[test]
    fn remove_empty_dir_restores_the_attribute_when_it_fails_on_windows() {
        let tmp = tempdir().unwrap();
        let folder = make_readonly_folder(tmp.path(), "rofolder");
        // The attribute is what stops a plain removal, so the retry path runs.
        assert_eq!(
            fs::remove_dir(&folder).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let error = remove_empty_dir(&folder).unwrap_err();
        let readonly = fs::metadata(&folder).unwrap().permissions().readonly();
        set_readonly(&folder, false);

        assert_ne!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(readonly);
        assert_eq!(
            fs::read_to_string(folder.join("inside.txt")).unwrap(),
            "delete"
        );
    }

    #[test]
    fn crosses_devices_recognises_only_not_same_device_on_windows() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_NOT_SAME_DEVICE};
        assert!(crosses_devices(&io::Error::from_raw_os_error(
            ERROR_NOT_SAME_DEVICE as i32
        )));
        assert!(!crosses_devices(&io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED as i32
        )));
        // 18 is EXDEV on Unix but ERROR_NO_MORE_FILES on Windows.
        assert!(!crosses_devices(&io::Error::from_raw_os_error(18)));
    }
}
