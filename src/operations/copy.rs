//! Copy operations with progress tracking.

use log::{debug, warn};
use rayon::prelude::*;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use walkdir::{DirEntry, WalkDir};

use crate::operations::file_ops::remove_link_or_file;

/// Progress message for copy operations.
#[derive(Debug, Clone)]
pub enum CopyMessage {
    Status(String),
    Progress {
        files_processed: usize,
        total_files: usize,
        bytes_copied: u64,
        total_bytes: u64,
        current_file: String,
    },
    Completed {
        success: bool,
        message: String,
        skipped_special_files: usize,
    },
    Error(String),
}

/// Recreate a link without following its target.
fn copy_symlink(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let target = std::fs::read_link(src)
        .map_err(|e| anyhow::anyhow!("Failed to readlink '{}': {}", src.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&target, dest).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create symlink '{}' -> '{}' : {}",
                dest.display(),
                target.display(),
                e
            )
        })?;
    }
    #[cfg(windows)]
    copy_windows_link(src, &target, dest)?;
    #[cfg(not(any(unix, windows)))]
    let _ = (target, dest);
    Ok(())
}

/// Recreate a Windows link as the same kind: a junction from the source's own
/// reparse data, a symlink with the same target text. A dangling link's kind comes
/// from its own directory attribute, since there is no target to look at.
#[cfg(windows)]
fn copy_windows_link(src: &Path, target: &Path, dest: &Path) -> anyhow::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file, MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

    let data = read_reparse_data(src)
        .map_err(|e| anyhow::anyhow!("Failed to read link '{}': {}", src.display(), e))?;
    if data
        .get(..4)
        .map(|tag| u32::from_le_bytes(tag.try_into().unwrap()))
        == Some(IO_REPARSE_TAG_MOUNT_POINT)
    {
        return create_junction(dest, &data).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create junction '{}' -> '{}' : {}",
                dest.display(),
                target.display(),
                e
            )
        });
    }
    let attributes = fs::symlink_metadata(src)
        .map_err(|e| anyhow::anyhow!("Failed to read link '{}': {}", src.display(), e))?
        .file_attributes();
    let created = if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        symlink_dir(target, dest)
    } else {
        symlink_file(target, dest)
    };
    created.map_err(|e| symlink_creation_error(src, dest, target, e))
}

/// Windows refuses symlinks to accounts without the privilege, which Developer Mode
/// grants; say so instead of a bare "privilege not held".
#[cfg(windows)]
fn symlink_creation_error(
    src: &Path,
    dest: &Path,
    target: &Path,
    error: io::Error,
) -> anyhow::Error {
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) {
        anyhow::anyhow!(
            "Could not copy the link '{}': Windows only lets this account create symbolic links when Developer Mode is on",
            src.file_name().unwrap_or(src.as_os_str()).to_string_lossy()
        )
    } else {
        anyhow::anyhow!(
            "Failed to create symlink '{}' -> '{}' : {}",
            dest.display(),
            target.display(),
            error
        )
    }
}

/// A link's raw reparse data, without following it: the tag comes first, and a
/// junction's data can be written to a new folder as it is.
#[cfg(windows)]
fn read_reparse_data(path: &Path) -> io::Result<Vec<u8>> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
    };
    use windows_sys::Win32::System::{Ioctl::FSCTL_GET_REPARSE_POINT, IO::DeviceIoControl};

    let link = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut data = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut returned = 0;
    // SAFETY: the handle stays open for the call, and the output buffer is
    // `data.len()` writable bytes.
    let ok = unsafe {
        DeviceIoControl(
            link.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            data.as_mut_ptr().cast(),
            data.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    data.truncate(returned as usize);
    Ok(data)
}

/// Create a junction at `dest` from another junction's reparse data. Junctions need
/// no privilege, but std has no API for them. The folder is removed on failure.
#[cfg(windows)]
fn create_junction(dest: &Path, data: &[u8]) -> io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::{Ioctl::FSCTL_SET_REPARSE_POINT, IO::DeviceIoControl};

    fs::create_dir(dest)?;
    let result = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(dest)
        .and_then(|folder| {
            let mut returned = 0;
            // SAFETY: the handle stays open for the call, and the input buffer is
            // `data.len()` readable bytes.
            let ok = unsafe {
                DeviceIoControl(
                    folder.as_raw_handle(),
                    FSCTL_SET_REPARSE_POINT,
                    data.as_ptr().cast(),
                    data.len() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    if result.is_err() {
        let _ = fs::remove_dir(dest);
    }
    result
}

/// Split walked entries into copyable ones and special files (sockets, FIFOs,
/// devices), which are skipped like `cp -R` does.
fn split_special_files(entries: Vec<DirEntry>) -> (Vec<DirEntry>, Vec<DirEntry>) {
    entries.into_iter().partition(|entry| {
        let ft = entry.file_type();
        ft.is_dir() || ft.is_file() || ft.is_symlink()
    })
}

/// Apply directory modes only after contents are copied, with parents last.
fn preserve_directory_permissions(
    src: &Path,
    dest: &Path,
    entries: &[DirEntry],
) -> anyhow::Result<()> {
    let mut directories: Vec<_> = entries.iter().filter(|e| e.file_type().is_dir()).collect();
    directories.sort_by_key(|entry| std::cmp::Reverse(entry.depth()));
    for entry in directories {
        let destination = dest.join(entry.path().strip_prefix(src)?);
        let permissions = entry.metadata()?.permissions();
        fs::set_permissions(&destination, permissions).map_err(|error| {
            anyhow::anyhow!(
                "Failed to set permissions on directory '{}': {}",
                destination.display(),
                error
            )
        })?;
    }
    Ok(())
}

/// Best-effort access restoration for cleanup, without following any symlinks.
fn make_directories_writable(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let mut permissions = metadata.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(permissions.mode() | 0o700);
        }
        // The lint warns about Unix modes; this branch only runs where it clears
        // the read-only attribute.
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(&path, permissions);
        // Read children after restoring access, including directories with mode 000.
        if let Ok(children) = fs::read_dir(&path) {
            pending.extend(children.flatten().map(|entry| entry.path()));
        }
    }
}

/// Remove a destination that did not exist before this failed copy.
/// `remove_dir_all` doesn't follow symlinks, so links we created inside are
/// removed without touching their targets.
pub(crate) fn remove_partial_copy(dest: &Path, error: anyhow::Error) -> anyhow::Error {
    let removed = match fs::symlink_metadata(dest) {
        Ok(metadata) if metadata.is_dir() => {
            make_directories_writable(dest);
            fs::remove_dir_all(dest)
        }
        Ok(_) => remove_link_or_file(dest),
        Err(e) if e.kind() == ErrorKind::NotFound => return error,
        Err(e) => Err(e),
    };
    match removed {
        Ok(()) => anyhow::anyhow!("{} (partial copy removed)", error),
        Err(e) => anyhow::anyhow!(
            "{} (failed to remove partial copy '{}': {})",
            error,
            dest.display(),
            e
        ),
    }
}

/// Cancellation is checked between filesystem operations, never during cleanup.
pub(crate) fn check_copy_cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::Error::new(ErrorKind::Interrupted, "Copy cancelled"))
    } else {
        Ok(())
    }
}

/// Synchronous copy helper for files and directories.
pub fn copy_dir_file_helper(src: &Path, new_src: &Path) -> anyhow::Result<()> {
    copy_dir_file_helper_cancellable(src, new_src, &AtomicBool::new(false))
}

/// Copy with cancellation, removing partial output before returning an error.
pub fn copy_dir_file_helper_cancellable(
    src: &Path,
    new_src: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    copy_dir_file_helper_with_options(src, new_src, folder_cloning_allowed(), cancel)
}

fn copy_dir_file_helper_with_options(
    src: &Path,
    new_src: &Path,
    allow_clone: bool,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    let metadata = fs::symlink_metadata(src)
        .map_err(|e| anyhow::anyhow!("Failed to read source '{}': {}", src.display(), e))?;
    match fs::symlink_metadata(new_src) {
        Ok(_) => {
            return Err(anyhow::anyhow!(
                "Destination already exists: {}",
                new_src.display()
            ))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    copy_to_new_destination(src, new_src, &metadata, allow_clone, cancel)
        .map_err(|e| remove_partial_copy(new_src, e))
}

fn copy_to_new_destination(
    src: &Path,
    new_src: &Path,
    metadata: &fs::Metadata,
    allow_clone: bool,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    if metadata.file_type().is_symlink() {
        check_copy_cancelled(cancel)?;
        if let Some(parent) = new_src.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_symlink(src, new_src)?;
    } else if metadata.is_file() {
        check_copy_cancelled(cancel)?;
        // Ensure parent directory exists
        if let Some(parent) = new_src.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| anyhow::anyhow!("Failed to create parent directory: {}", e))?;
        }

        fs::copy(src, new_src).map_err(|e| {
            anyhow::anyhow!(
                "Failed to copy file '{}' to '{}': {}",
                src.display(),
                new_src.display(),
                e
            )
        })?;
    } else if metadata.is_dir() {
        copy_directory(src, new_src, allow_clone, None, cancel)?;
    } else {
        return Err(anyhow::anyhow!(
            "Source is neither a file nor a directory: {}",
            src.display()
        ));
    }

    check_copy_cancelled(cancel)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum CopyMethod {
    #[cfg(target_os = "macos")]
    Clone,
    PerFile,
}

fn folder_cloning_allowed() -> bool {
    cfg!(target_os = "macos") && std::env::var("FF_DISABLE_CLONEFILE").as_deref() != Ok("1")
}

/// Shared directory dispatch. The caller has checked that `dest` does not exist
/// and is responsible for removing any partial copy if the per-file engine fails.
fn copy_directory(
    src: &Path,
    dest: &Path,
    allow_clone: bool,
    tx: Option<&mpsc::Sender<CopyMessage>>,
    cancel: &AtomicBool,
) -> anyhow::Result<(CopyMethod, Vec<DirEntry>)> {
    #[cfg(target_os = "macos")]
    if allow_clone && try_clone_directory(src, dest, tx, cancel)? {
        debug!(
            "Copied directory '{}' using {:?}",
            src.display(),
            CopyMethod::Clone
        );
        return Ok((CopyMethod::Clone, Vec::new()));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = allow_clone;

    let skipped = match tx {
        Some(tx) => copy_dir_with_progress(src, dest, tx, cancel)?,
        None => copy_dir_per_file(src, dest, cancel)?,
    };
    debug!(
        "Copied directory '{}' using {:?}",
        src.display(),
        CopyMethod::PerFile
    );
    Ok((CopyMethod::PerFile, skipped))
}

/// Return the first directory on a different device, without following links.
/// Stat only directories: readdir supplies the file type for all other entries.
#[cfg(target_os = "macos")]
fn first_foreign_volume_directory(
    src: &Path,
    device: u64,
) -> io::Result<Option<std::path::PathBuf>> {
    use std::os::unix::fs::MetadataExt;

    let mut pending = vec![src.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir() {
            return Err(io::Error::other(format!(
                "Directory changed during clone pre-check: {}",
                directory.display()
            )));
        }
        if metadata.dev() != device {
            return Ok(Some(directory));
        }
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(None)
}

/// Try one whole-tree clone, falling back on any pre-check or clone error.
/// A failed cleanup is fatal: never merge the fallback into an uncertain tree.
#[cfg(target_os = "macos")]
fn try_clone_directory(
    src: &Path,
    dest: &Path,
    tx: Option<&mpsc::Sender<CopyMessage>>,
    cancel: &AtomicBool,
) -> anyhow::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, os::unix::fs::MetadataExt};

    let eligible = (|| -> io::Result<bool> {
        let source = fs::symlink_metadata(src)?;
        let parent = dest
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if !source.is_dir() || source.dev() != fs::metadata(parent)?.dev() {
            return Ok(false);
        }
        if let Some(tx) = tx {
            let _ = tx.send(CopyMessage::Status(format!(
                "Cloning '{}'…",
                src.file_name().unwrap_or(src.as_os_str()).to_string_lossy()
            )));
        }
        // clonefile can succeed but silently omit mounted volumes. Refuse it
        // unless every directory is on the source device. Like the per-file
        // engine, this assumes the source tree is not concurrently modified.
        if let Some(foreign) = first_foreign_volume_directory(src, source.dev())? {
            debug!(
                "Skipping folder clone: '{}' is on another volume",
                foreign.display()
            );
            return Ok(false);
        }
        Ok(true)
    })();
    check_copy_cancelled(cancel)?;
    match eligible {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(error) => {
            debug!(
                "Folder clone pre-check failed for '{}': {}",
                src.display(),
                error
            );
            return Ok(false);
        }
    }

    let cloned = (|| -> io::Result<()> {
        let source = CString::new(src.as_os_str().as_bytes())?;
        let destination = CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: both paths are live, NUL-terminated C strings for this call.
        if unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })();
    check_copy_cancelled(cancel)?;
    match cloned {
        Ok(()) => Ok(true),
        Err(error) => {
            debug!(
                "Folder clone '{}' -> '{}' failed (errno {:?}): {}; falling back",
                src.display(),
                dest.display(),
                error.raw_os_error(),
                error
            );
            // clonefile is expected to be atomic, but remove any partial output
            // defensively before starting the existing engine from scratch.
            let error = remove_partial_copy(dest, error.into());
            match fs::symlink_metadata(dest) {
                Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(false),
                _ => Err(error),
            }
        }
    }
}

/// The existing synchronous per-file engine, used when a tree cannot be cloned.
fn copy_dir_per_file(
    src: &Path,
    new_src: &Path,
    cancel: &AtomicBool,
) -> anyhow::Result<Vec<DirEntry>> {
    // Create the destination directory
    fs::create_dir_all(new_src)
        .map_err(|e| anyhow::anyhow!("Failed to create destination directory: {}", e))?;

    let entries = WalkDir::new(src)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    check_copy_cancelled(cancel)?;
    let (entries, special) = split_special_files(entries);
    for entry in &special {
        warn!("Skipping special file: {}", entry.path().display());
    }

    entries.par_iter().try_for_each(|entry| {
        check_copy_cancelled(cancel)?;
        let entry_path = entry.path();
        let relative_path = entry_path
            .strip_prefix(src)
            .map_err(|e| io::Error::other(format!("Failed to strip prefix: {}", e)))?;
        let dst_path = new_src.join(relative_path);

        if entry.file_type().is_dir() {
            fs::create_dir_all(&dst_path).map_err(|e| {
                io::Error::other(format!(
                    "Failed to create directory '{}': {}",
                    dst_path.display(),
                    e
                ))
            })?;
        } else {
            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    io::Error::other(format!("Failed to create parent directory: {}", e))
                })?;
            }
            if entry.file_type().is_symlink() {
                copy_symlink(entry_path, &dst_path).map_err(|e| io::Error::other(e.to_string()))?;
                return Ok(());
            }
            fs::copy(entry_path, &dst_path).map_err(|e| {
                io::Error::other(format!(
                    "Failed to copy file '{}' to '{}': {}",
                    entry_path.display(),
                    dst_path.display(),
                    e
                ))
            })?;
        }

        Ok::<(), io::Error>(())
    })?;
    check_copy_cancelled(cancel)?;
    preserve_directory_permissions(src, new_src, &entries)?;
    check_copy_cancelled(cancel)?;
    Ok(special)
}

/// Fast file copy optimized for macOS/APFS using clonefile/copyfile.
#[cfg(target_os = "macos")]
pub fn fast_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    // Allow disabling clonefile/copyfile via env for baseline comparisons
    let disable_clone = std::env::var("FF_DISABLE_CLONEFILE")
        .ok()
        .filter(|v| v == "1")
        .is_some();
    if !disable_clone {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        unsafe {
            let src_c = CString::new(src.as_os_str().as_bytes())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let dst_c = CString::new(dst.as_os_str().as_bytes())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

            // 1) Try APFS clone-on-write for same-volume instant copy
            if libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) == 0 {
                return Ok(());
            }

            // 2) Fallback to kernel-optimized copy with metadata preservation
            // Compose flags equivalent to COPYFILE_ALL (ACL | STAT | XATTR | DATA | SECURITY)
            let flags = libc::COPYFILE_ACL
                | libc::COPYFILE_STAT
                | libc::COPYFILE_XATTR
                | libc::COPYFILE_DATA
                | libc::COPYFILE_SECURITY;
            if libc::copyfile(src_c.as_ptr(), dst_c.as_ptr(), std::ptr::null_mut(), flags) == 0 {
                return Ok(());
            }
        }
    }

    // 3) Last resort (or when disabled)
    std::fs::copy(src, dst).map(|_| ())
}

/// Fast file copy for non-macOS platforms.
#[cfg(not(target_os = "macos"))]
pub fn fast_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::copy(src, dst).map(|_| ())
}

/// Async copy function with progress tracking.
/// Returns a channel receiver for progress updates.
pub fn copy_dir_file_with_progress(src: &Path, new_src: &Path) -> mpsc::Receiver<CopyMessage> {
    copy_dir_file_with_progress_cancellable(src, new_src, Arc::new(AtomicBool::new(false)))
}

/// Async copy whose final message is sent only after cancellation cleanup finishes.
pub fn copy_dir_file_with_progress_cancellable(
    src: &Path,
    new_src: &Path,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<CopyMessage> {
    copy_dir_file_with_progress_options(src, new_src, folder_cloning_allowed(), cancel)
}

fn copy_dir_file_with_progress_options(
    src: &Path,
    new_src: &Path,
    allow_clone: bool,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<CopyMessage> {
    let (tx, rx) = mpsc::channel();
    let src = src.to_path_buf();
    let new_src = new_src.to_path_buf();

    thread::spawn(move || {
        let metadata = match fs::symlink_metadata(&src) {
            Ok(metadata) => metadata,
            Err(e) => {
                let _ = tx.send(CopyMessage::Error(format!(
                    "Failed to read source '{}': {}",
                    src.display(),
                    e
                )));
                return;
            }
        };
        match fs::symlink_metadata(&new_src) {
            Ok(_) => {
                let _ = tx.send(CopyMessage::Error(format!(
                    "Destination already exists: {}",
                    new_src.display()
                )));
                return;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                let _ = tx.send(CopyMessage::Error(e.to_string()));
                return;
            }
        }

        let result = if metadata.file_type().is_symlink() {
            copy_to_new_destination(&src, &new_src, &metadata, allow_clone, &cancel)
                .map(|()| Vec::new())
        } else if metadata.is_file() {
            // Single file copy
            if let Some(parent) = new_src.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    let _ = tx.send(CopyMessage::Error(format!(
                        "Failed to create parent directory: {}",
                        e
                    )));
                    return;
                }
            }

            let file_size = metadata.len();

            let _ = tx.send(CopyMessage::Progress {
                files_processed: 0,
                total_files: 1,
                bytes_copied: 0,
                total_bytes: file_size,
                current_file: src
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            });

            match check_copy_cancelled(&cancel).and_then(|()| fast_copy_file(&src, &new_src)) {
                Ok(()) => {
                    let _ = tx.send(CopyMessage::Progress {
                        files_processed: 1,
                        total_files: 1,
                        bytes_copied: file_size,
                        total_bytes: file_size,
                        current_file: src
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                    });
                    Ok(Vec::new())
                }
                Err(e) => Err(anyhow::anyhow!(
                    "Failed to copy file '{}' to '{}': {}",
                    src.display(),
                    new_src.display(),
                    e
                )),
            }
        } else if metadata.is_dir() {
            copy_directory(&src, &new_src, allow_clone, Some(&tx), &cancel)
                .map(|(_, skipped)| skipped)
        } else {
            Err(anyhow::anyhow!(
                "Source is neither a file nor a directory: {}",
                src.display()
            ))
        };

        let result = result.and_then(|skipped| {
            check_copy_cancelled(&cancel)?;
            Ok(skipped)
        });

        // Send completion message
        match result {
            Ok(skipped) => {
                let skipped_special_files = skipped.len();
                let mut message = format!(
                    "Copied '{}' to '{}'",
                    src.file_name().unwrap_or(src.as_os_str()).to_string_lossy(),
                    new_src
                        .file_name()
                        .unwrap_or(new_src.as_os_str())
                        .to_string_lossy(),
                );
                if skipped_special_files > 0 {
                    message += &format!(
                        " (skipped {} special file{}: sockets/pipes/devices)",
                        skipped_special_files,
                        if skipped_special_files == 1 { "" } else { "s" },
                    );
                    for entry in skipped {
                        warn!("Skipping special file: {}", entry.path().display());
                    }
                }
                let _ = tx.send(CopyMessage::Completed {
                    success: true,
                    message,
                    skipped_special_files,
                });
            }
            Err(e) => {
                // new_src didn't exist before this copy, so anything there now is ours.
                let error = remove_partial_copy(&new_src, e);
                let _ = tx.send(CopyMessage::Error(error.to_string()));
            }
        }
    });

    rx
}

/// Directory branch of `copy_dir_file_with_progress`: parallelized with batched
/// progress updates. Returns the special files that were skipped.
fn copy_dir_with_progress(
    src: &Path,
    new_src: &Path,
    tx: &mpsc::Sender<CopyMessage>,
    cancel: &AtomicBool,
) -> anyhow::Result<Vec<DirEntry>> {
    fs::create_dir_all(new_src)
        .map_err(|e| anyhow::anyhow!("Failed to create destination directory: {}", e))?;

    // Single-pass partition: split entries into directories and files
    let entries = WalkDir::new(src)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    check_copy_cancelled(cancel)?;
    let (entries, special) = split_special_files(entries);
    let (dirs, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| e.file_type().is_dir());

    // Create all directories first (sorted to ensure parents before children)
    let mut dir_paths: Vec<_> = dirs.iter().map(|e| e.path().to_path_buf()).collect();
    dir_paths.sort();
    for dir_path in &dir_paths {
        check_copy_cancelled(cancel)?;
        let rel = dir_path
            .strip_prefix(src)
            .map_err(|e| anyhow::anyhow!("Failed to strip prefix: {}", e))?;
        fs::create_dir_all(new_src.join(rel)).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create directory '{}': {}",
                new_src.join(rel).display(),
                e
            )
        })?;
    }

    // Calculate total bytes for progress tracking
    let total_bytes: u64 = files
        .iter()
        .filter_map(|entry| fs::symlink_metadata(entry.path()).ok())
        .map(|m| m.len())
        .sum();

    check_copy_cancelled(cancel)?;
    let total_files = files.len();
    let processed = AtomicUsize::new(0);
    let bytes_copied = std::sync::atomic::AtomicU64::new(0);
    const UPDATE_INTERVAL: usize = 10; // Update progress every 10 files

    // Limit concurrency: FF_COPY_THREADS overrides default (4)
    let threads = std::env::var("FF_COPY_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| (1..=64).contains(&n))
        .unwrap_or(4);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap();
    pool.install(|| {
        files
            .par_iter()
            .try_for_each(|entry| -> anyhow::Result<()> {
                check_copy_cancelled(cancel)?;
                let entry_path = entry.path();
                let rel = entry_path
                    .strip_prefix(src)
                    .map_err(|e| anyhow::anyhow!("Failed to strip prefix: {}", e))?;
                let dst_path = new_src.join(rel);

                // Note: Parent directories are guaranteed to exist since we created
                // all directories in the first pass (sorted to ensure proper order)

                // Preserve symlinks instead of skipping them
                if entry.file_type().is_symlink() {
                    copy_symlink(entry_path, &dst_path)?;
                } else {
                    fast_copy_file(entry_path, &dst_path).map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to copy '{}' -> '{}': {}",
                            entry_path.display(),
                            dst_path.display(),
                            e
                        )
                    })?;
                }

                // Track bytes copied (get file size)
                let file_size = fs::symlink_metadata(entry_path)
                    .map(|m| m.len())
                    .unwrap_or(0);
                let current_bytes =
                    bytes_copied.fetch_add(file_size, Ordering::Relaxed) + file_size;

                let count = processed.fetch_add(1, Ordering::Relaxed) + 1;
                if count.is_multiple_of(UPDATE_INTERVAL) || count == total_files {
                    let _ = tx.send(CopyMessage::Progress {
                        files_processed: count,
                        total_files,
                        bytes_copied: current_bytes,
                        total_bytes,
                        current_file: entry_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                    });
                }

                Ok(())
            })
    })?;

    check_copy_cancelled(cancel)?;
    preserve_directory_permissions(src, new_src, &dirs)?;
    check_copy_cancelled(cancel)?;
    Ok(special)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cancelled_copy_removes_destination_and_preserves_source() {
        for allow_clone in [false, cfg!(target_os = "macos")] {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("source");
            fs::create_dir_all(src.join("nested")).unwrap();
            fs::write(src.join("nested/data"), b"original\0bytes").unwrap();
            for asynchronous in [false, true] {
                let dest = tmp.path().join("copy");
                let cancel = Arc::new(AtomicBool::new(true));
                let error = if asynchronous {
                    drain_until_complete(copy_dir_file_with_progress_options(
                        &src,
                        &dest,
                        allow_clone,
                        cancel,
                    ))
                    .unwrap_err()
                } else {
                    copy_dir_file_helper_with_options(&src, &dest, allow_clone, &cancel)
                        .unwrap_err()
                        .to_string()
                };
                assert!(error.contains("cancelled"), "{error}");
                assert!(!dest.exists());
                assert_eq!(
                    fs::read(src.join("nested/data")).unwrap(),
                    b"original\0bytes"
                );
            }
        }
    }

    #[test]
    fn cancelled_file_copy_preserves_existing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dest = tmp.path().join("copy");
        fs::write(&src, b"source").unwrap();
        fs::write(&dest, b"unrelated").unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        assert!(drain_until_complete(copy_dir_file_with_progress_options(
            &src,
            &dest,
            false,
            cancel.clone(),
        ))
        .is_err());
        assert!(copy_dir_file_helper_with_options(&src, &dest, false, &cancel).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"unrelated");
        fs::remove_file(&dest).unwrap();
        let error = drain_until_complete(copy_dir_file_with_progress_options(
            &src, &dest, false, cancel,
        ))
        .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(!dest.exists());
        assert_eq!(fs::read(&src).unwrap(), b"source");
    }

    #[cfg(target_os = "macos")]
    mod folder_clones {
        use super::*;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, FileTypeExt, PermissionsExt};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;

        struct Tree {
            temp: tempfile::TempDir,
            _socket: UnixListener,
        }

        impl Tree {
            fn new() -> Self {
                // macOS Unix socket paths must fit in sockaddr_un.sun_path.
                let temp = tempfile::Builder::new()
                    .prefix("ff")
                    .tempdir_in("/tmp")
                    .unwrap();
                let src = temp.path().join("source");
                fs::create_dir_all(src.join("private/nested")).unwrap();
                fs::create_dir(src.join("read_only")).unwrap();
                for (relative, contents, mode) in [
                    ("regular", "regular contents", 0o640),
                    ("executable", "#!/bin/sh\nexit 0\n", 0o755),
                    ("private/nested/data", "nested contents", 0o600),
                    ("read_only/data", "read-only contents", 0o644),
                ] {
                    let path = src.join(relative);
                    fs::write(&path, contents).unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
                }
                symlink("../regular", src.join("private/relative")).unwrap();
                symlink("missing", src.join("dangling")).unwrap();
                let fifo = CString::new(src.join("fifo").as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
                let socket = UnixListener::bind(src.join("socket")).unwrap();
                let tree = Self {
                    temp,
                    _socket: socket,
                };
                fs::set_permissions(src.join("private"), fs::Permissions::from_mode(0o700))
                    .unwrap();
                fs::set_permissions(src.join("read_only"), fs::Permissions::from_mode(0o555))
                    .unwrap();
                tree
            }

            fn source(&self) -> PathBuf {
                self.temp.path().join("source")
            }

            fn assert_copied(&self, dest: &Path) {
                let src = self.source();
                for relative in [
                    "regular",
                    "executable",
                    "private/nested/data",
                    "read_only/data",
                ] {
                    assert_eq!(
                        fs::read(dest.join(relative)).unwrap(),
                        fs::read(src.join(relative)).unwrap(),
                        "{relative}"
                    );
                    assert_eq!(
                        fs::metadata(dest.join(relative))
                            .unwrap()
                            .permissions()
                            .mode(),
                        fs::metadata(src.join(relative))
                            .unwrap()
                            .permissions()
                            .mode(),
                        "{relative}"
                    );
                }
                for relative in ["", "private", "private/nested", "read_only"] {
                    assert_eq!(
                        fs::metadata(dest.join(relative))
                            .unwrap()
                            .permissions()
                            .mode(),
                        fs::metadata(src.join(relative))
                            .unwrap()
                            .permissions()
                            .mode(),
                        "{relative}"
                    );
                }
                for relative in ["private/relative", "dangling"] {
                    assert!(fs::symlink_metadata(dest.join(relative))
                        .unwrap()
                        .file_type()
                        .is_symlink());
                    assert_eq!(
                        fs::read_link(dest.join(relative)).unwrap(),
                        fs::read_link(src.join(relative)).unwrap()
                    );
                }
                assert!(fs::symlink_metadata(dest.join("fifo"))
                    .unwrap()
                    .file_type()
                    .is_fifo());
                assert!(fs::symlink_metadata(dest.join("socket"))
                    .unwrap()
                    .file_type()
                    .is_socket());
            }
        }

        impl Drop for Tree {
            fn drop(&mut self) {
                // Also restore copied read-only directories on assertion failure.
                make_directories_writable(self.temp.path());
            }
        }

        #[test]
        fn both_copy_entry_points_clone_complete_trees() {
            let tree = Tree::new();
            let sync_dest = tree.temp.path().join("sync");
            copy_dir_file_helper(&tree.source(), &sync_dest).unwrap();
            tree.assert_copied(&sync_dest);

            let async_dest = tree.temp.path().join("async");
            let (message, skipped) =
                drain_until_complete(copy_dir_file_with_progress(&tree.source(), &async_dest))
                    .unwrap();
            assert_eq!(message, "Copied 'source' to 'async'");
            assert_eq!(skipped, 0);
            tree.assert_copied(&async_dest);
        }

        #[test]
        fn shared_helper_reports_clone_for_both_engines() {
            let tree = Tree::new();
            for asynchronous in [false, true] {
                let dest = tree
                    .temp
                    .path()
                    .join(if asynchronous { "async" } else { "sync" });
                let (tx, rx) = mpsc::channel();
                let (method, skipped) = copy_directory(
                    &tree.source(),
                    &dest,
                    true,
                    asynchronous.then_some(&tx),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(method, CopyMethod::Clone);
                assert!(skipped.is_empty());
                tree.assert_copied(&dest);
                if asynchronous {
                    assert!(
                        matches!(rx.try_recv().unwrap(), CopyMessage::Status(message) if message.contains("Cloning") && message.contains("source"))
                    );
                    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
                }
            }
        }

        #[test]
        fn clone_failure_falls_back_to_file_error_and_removes_destination() {
            if unsafe { libc::geteuid() } == 0 {
                return; // root can read mode 000 files
            }
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("source");
            let dest = tmp.path().join("copy");
            fs::create_dir(&src).unwrap();
            let locked = src.join("unreadable.txt");
            fs::write(&locked, "unreadable contents").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

            let sync_result =
                copy_dir_file_helper_with_options(&src, &dest, true, &AtomicBool::new(false));
            let sync_destination = fs::symlink_metadata(&dest).map_err(|error| error.kind());
            let async_result = drain_until_complete(copy_dir_file_with_progress_options(
                &src,
                &dest,
                true,
                Arc::new(AtomicBool::new(false)),
            ));
            let async_destination = fs::symlink_metadata(&dest).map_err(|error| error.kind());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();

            for (error, destination) in [
                (sync_result.unwrap_err().to_string(), sync_destination),
                (async_result.unwrap_err(), async_destination),
            ] {
                assert!(error.contains("Failed to copy"), "{error}");
                assert!(error.contains(locked.to_str().unwrap()), "{error}");
                assert_eq!(destination.unwrap_err(), ErrorKind::NotFound);
            }
        }

        #[test]
        fn failed_clone_cleans_owned_partial_destination_before_fallback() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("source");
            fs::create_dir(&src).unwrap();
            fs::write(src.join("data"), "complete contents").unwrap();
            for asynchronous in [false, true] {
                let dest = tmp.path().join(if asynchronous { "async" } else { "sync" });
                // Exercise the defensive cleanup with EEXIST. This destination
                // belongs to the test; public entry points reject existing paths.
                fs::create_dir(&dest).unwrap();
                fs::write(dest.join("partial"), "must be removed").unwrap();
                let (tx, _rx) = mpsc::channel();
                let (method, skipped) = copy_directory(
                    &src,
                    &dest,
                    true,
                    asynchronous.then_some(&tx),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(method, CopyMethod::PerFile);
                assert!(skipped.is_empty());
                assert_eq!(
                    fs::read_to_string(dest.join("data")).unwrap(),
                    "complete contents"
                );
                assert!(!dest.join("partial").exists());
            }
        }

        #[test]
        fn volume_precheck_accepts_local_tree_without_following_links() {
            use std::os::unix::fs::MetadataExt;
            let tree = Tree::new();
            symlink("/dev", tree.source().join("device_link")).unwrap();
            let device = fs::symlink_metadata(tree.source()).unwrap().dev();
            assert_eq!(
                first_foreign_volume_directory(&tree.source(), device).unwrap(),
                None
            );
        }

        #[test]
        fn volume_precheck_includes_root_and_propagates_walk_errors() {
            use std::os::unix::fs::MetadataExt;
            let tmp = tempfile::tempdir().unwrap();
            let device = fs::symlink_metadata(tmp.path()).unwrap().dev();
            assert_eq!(
                first_foreign_volume_directory(tmp.path(), device.wrapping_add(1)).unwrap(),
                Some(tmp.path().to_path_buf())
            );
            assert!(first_foreign_volume_directory(&tmp.path().join("missing"), device).is_err());
            if unsafe { libc::geteuid() } != 0 {
                let locked = tmp.path().join("locked");
                fs::create_dir(&locked).unwrap();
                fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
                let result = first_foreign_volume_directory(tmp.path(), device);
                fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
                assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
            }
        }
    }

    #[test]
    fn disallowed_folder_clone_uses_both_per_file_engines() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("nested/data"), "contents").unwrap();
        for asynchronous in [false, true] {
            let dest = tmp.path().join(if asynchronous { "async" } else { "sync" });
            let (tx, rx) = mpsc::channel();
            let (method, skipped) = copy_directory(
                &src,
                &dest,
                false,
                asynchronous.then_some(&tx),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(method, CopyMethod::PerFile);
            assert!(skipped.is_empty());
            assert_eq!(
                fs::read_to_string(dest.join("nested/data")).unwrap(),
                "contents"
            );
            if asynchronous {
                assert!(matches!(
                    rx.try_recv().unwrap(),
                    CopyMessage::Progress {
                        files_processed: 1,
                        ..
                    }
                ));
            }
        }
    }

    fn drain_until_complete(rx: mpsc::Receiver<CopyMessage>) -> Result<(String, usize), String> {
        // Wait up to 5 seconds for completion
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(CopyMessage::Completed {
                    success,
                    message,
                    skipped_special_files,
                }) => {
                    if success {
                        return Ok((message, skipped_special_files));
                    }
                    return Err(format!("Copy failed: {}", message));
                }
                Ok(CopyMessage::Error(e)) => return Err(e),
                Ok(_) => {
                    if std::time::Instant::now() > deadline {
                        return Err("Timeout waiting for copy".into());
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if std::time::Instant::now() > deadline {
                        return Err("Timeout waiting for copy".into());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Channel disconnected".into())
                }
            }
        }
    }

    #[test]
    fn copies_single_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("a.txt");
        std::fs::write(&src_file, b"hello").unwrap();
        let dst_file = tmp.path().join("out.txt");

        let rx = copy_dir_file_with_progress(&src_file, &dst_file);
        let (message, skipped) = drain_until_complete(rx).expect("copy should complete");
        assert_eq!(skipped, 0);
        assert!(
            message.contains("a.txt") && message.contains("out.txt"),
            "{message}"
        );

        let out = std::fs::read(&dst_file).unwrap();
        assert_eq!(out, b"hello");
    }

    #[test]
    fn copies_directory_with_symlink_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        let real = src_dir.join("real.txt");
        std::fs::write(&real, b"data").unwrap();
        let sub = src_dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        // Create a symlink inside sub -> ../real.txt
        let link_path = sub.join("ln.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(Path::new("../real.txt"), &link_path).unwrap();
        #[cfg(not(unix))]
        {
            // On non-unix, simulate by creating another real file
            std::fs::write(&link_path, b"data").unwrap();
        }

        let rx = copy_dir_file_with_progress(&src_dir, &dst_dir);
        drain_until_complete(rx).expect("dir copy should complete");

        // Verify real file exists
        assert!(dst_dir.join("real.txt").is_file());

        // Verify link handling
        let copied_link = dst_dir.join("sub/ln.txt");
        #[cfg(unix)]
        {
            let meta = std::fs::symlink_metadata(&copied_link).unwrap();
            assert!(
                meta.file_type().is_symlink(),
                "expected symlink to be preserved"
            );
            let target = std::fs::read_link(&copied_link).unwrap();
            assert_eq!(target, Path::new("../real.txt"));
        }
        #[cfg(not(unix))]
        {
            // best-effort: we copied the target contents
            assert!(copied_link.is_file());
            let content = std::fs::read(&copied_link).unwrap();
            assert_eq!(content, b"data");
        }
    }

    #[cfg(unix)]
    fn check_copy_preserves_symlinks(asynchronous: bool) {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("project");
        let dst = tmp.path().join("copy");
        let outside = tmp.path().join("outside_photos");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&outside).unwrap();
        for name in ["one", "two", "three"] {
            fs::write(outside.join(name), name).unwrap();
        }
        fs::write(src.join("real.txt"), "data").unwrap();
        for (name, target) in [
            ("link_to_file", "real.txt"),
            ("link_to_dir", "../outside_photos"),
            ("dangling_link", "missing"),
        ] {
            symlink(target, src.join(name)).unwrap();
        }
        if asynchronous {
            let rx = copy_dir_file_with_progress_options(
                &src,
                &dst,
                false,
                Arc::new(AtomicBool::new(false)),
            );
            let mut final_progress = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                    CopyMessage::Progress {
                        files_processed,
                        bytes_copied,
                        total_bytes,
                        ..
                    } => {
                        if files_processed == 4 {
                            final_progress = Some((bytes_copied, total_bytes));
                        }
                    }
                    CopyMessage::Completed {
                        success, message, ..
                    } => {
                        assert!(success, "{message}");
                        break;
                    }
                    CopyMessage::Error(message) => panic!("{message}"),
                    CopyMessage::Status(_) => panic!("per-file copy must not clone"),
                }
            }
            // Four file bytes plus the lengths of the three link targets, not their contents.
            assert_eq!(final_progress, Some((36, 36)));
        } else {
            copy_dir_file_helper(&src, &dst).unwrap();
        }
        for name in ["link_to_file", "link_to_dir", "dangling_link"] {
            assert!(
                fs::symlink_metadata(dst.join(name))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{name}"
            );
            assert_eq!(
                fs::read_link(dst.join(name)).unwrap(),
                fs::read_link(src.join(name)).unwrap()
            );
        }
        assert!(fs::symlink_metadata(dst.join("real.txt"))
            .unwrap()
            .is_file());
        assert_eq!(fs::read_to_string(dst.join("real.txt")).unwrap(), "data");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 3);
        for name in ["one", "two", "three"] {
            assert_eq!(fs::read_to_string(outside.join(name)).unwrap(), name);
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_copy_preserves_all_symlinks() {
        check_copy_preserves_symlinks(false);
    }

    #[cfg(unix)]
    #[test]
    fn async_copy_preserves_all_symlinks() {
        check_copy_preserves_symlinks(true);
    }

    #[cfg(unix)]
    #[test]
    fn both_copy_paths_preserve_root_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        for asynchronous in [false, true] {
            for target in ["outside", "missing"] {
                let src = tmp.path().join("source");
                let dst = tmp.path().join("copy");
                symlink(target, &src).unwrap();
                if asynchronous {
                    drain_until_complete(copy_dir_file_with_progress(&src, &dst)).unwrap();
                } else {
                    copy_dir_file_helper(&src, &dst).unwrap();
                }
                assert!(fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
                assert_eq!(fs::read_link(&dst).unwrap(), Path::new(target));
                fs::remove_file(&src).unwrap();
                fs::remove_file(&dst).unwrap();
            }
        }
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn both_copy_paths_reject_dangling_destination() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("copy");
        fs::write(&src, "data").unwrap();
        symlink("missing", &dst).unwrap();
        assert!(copy_dir_file_helper(&src, &dst).is_err());
        assert!(drain_until_complete(copy_dir_file_with_progress(&src, &dst)).is_err());
        assert_eq!(fs::read_link(&dst).unwrap(), Path::new("missing"));
        assert!(!tmp.path().join("missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn both_copy_paths_skip_special_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("repo");
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join("main.rs"), "fn main() {}").unwrap();
        let socket = Path::new(".git/fsmonitor--daemon.ipc");
        let _listener = std::os::unix::net::UnixListener::bind(src.join(socket)).unwrap();

        let sync_dst = tmp.path().join("sync");
        copy_dir_file_helper_with_options(&src, &sync_dst, false, &AtomicBool::new(false)).unwrap();
        let async_dst = tmp.path().join("async");
        let (message, skipped) = drain_until_complete(copy_dir_file_with_progress_options(
            &src,
            &async_dst,
            false,
            Arc::new(AtomicBool::new(false)),
        ))
        .unwrap();
        assert_eq!(skipped, 1);
        assert!(message.contains("skipped 1 special file:"), "{message}");

        for dst in [&sync_dst, &async_dst] {
            assert_eq!(
                fs::read_to_string(dst.join("main.rs")).unwrap(),
                "fn main() {}"
            );
            assert!(fs::symlink_metadata(dst.join(socket)).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn both_copy_paths_remove_partial_copy_on_failure() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root can read the locked directory
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let locked = src.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(src.join("keep.txt"), "keep").unwrap();
        fs::write(locked.join("inner.txt"), "inner").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let dst = tmp.path().join("copy");
        let sync_error = copy_dir_file_helper(&src, &dst).unwrap_err().to_string();
        let sync_dst = fs::symlink_metadata(&dst).map_err(|e| e.kind());
        let async_error =
            drain_until_complete(copy_dir_file_with_progress(&src, &dst)).unwrap_err();
        let async_dst = fs::symlink_metadata(&dst).map_err(|e| e.kind());
        // Restore before asserting so the tempdir can always be removed.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        for (error, dst) in [(sync_error, sync_dst), (async_error, async_dst)] {
            assert!(error.contains("partial copy removed"), "{error}");
            assert_eq!(dst.unwrap_err(), ErrorKind::NotFound);
        }
        assert_eq!(fs::read_to_string(src.join("keep.txt")).unwrap(), "keep");
        assert_eq!(
            fs::read_to_string(locked.join("inner.txt")).unwrap(),
            "inner"
        );
    }

    #[cfg(unix)]
    fn check_copy_preserves_directory_permissions(asynchronous: bool) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("copy");
        let directories = [
            ("", 0o700),
            ("private", 0o700),
            ("read_only", 0o555),
            ("read_only/nested", 0o755),
        ];
        for (relative, _) in directories {
            fs::create_dir_all(src.join(relative)).unwrap();
        }
        fs::write(src.join("read_only/inner.txt"), "read-only contents").unwrap();
        fs::write(src.join("read_only/nested/deep.txt"), "nested contents").unwrap();
        for (relative, mode) in directories {
            fs::set_permissions(src.join(relative), fs::Permissions::from_mode(mode)).unwrap();
        }

        let result = if asynchronous {
            drain_until_complete(copy_dir_file_with_progress(&src, &dst)).map(|_| ())
        } else {
            copy_dir_file_helper(&src, &dst).map_err(|error| error.to_string())
        };
        let modes: Vec<_> = directories
            .iter()
            .map(|(relative, _)| {
                let source =
                    fs::metadata(src.join(relative)).map(|m| m.permissions().mode() & 0o7777);
                let copied =
                    fs::metadata(dst.join(relative)).map(|m| m.permissions().mode() & 0o7777);
                (source, copied)
            })
            .collect();
        let content = fs::read_to_string(dst.join("read_only/inner.txt"));
        let nested_content = fs::read_to_string(dst.join("read_only/nested/deep.txt"));

        // Restore before any assertions so both temp trees can always be removed.
        for root in [&src, &dst] {
            for (relative, _) in directories {
                let _ = fs::set_permissions(root.join(relative), fs::Permissions::from_mode(0o755));
            }
        }

        result.expect("copy must finish before read-only modes are applied");
        for ((source, copied), (relative, expected)) in modes.into_iter().zip(directories) {
            let source = source.unwrap();
            assert_eq!(source, expected, "source: {relative}");
            assert_eq!(copied.unwrap(), source, "destination: {relative}");
        }
        assert_eq!(content.unwrap(), "read-only contents");
        assert_eq!(nested_content.unwrap(), "nested contents");
    }

    #[cfg(unix)]
    #[test]
    fn sync_copy_preserves_directory_permissions() {
        check_copy_preserves_directory_permissions(false);
    }

    #[cfg(unix)]
    #[test]
    fn async_copy_preserves_directory_permissions() {
        check_copy_preserves_directory_permissions(true);
    }

    #[cfg(unix)]
    #[test]
    fn partial_copy_cleanup_unlocks_directories_without_following_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("copy");
        let nested = dst.join("read_only/nested");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("partial.txt"), "partial").unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        symlink(&outside, dst.join("outside_link")).unwrap();
        for directory in [&nested, &dst.join("read_only"), &outside] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).unwrap();
        }
        // Cleanup must restore access before trying to read the directory's children.
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o000)).unwrap();

        let error = remove_partial_copy(&dst, anyhow::anyhow!("copy failed")).to_string();
        let destination = fs::symlink_metadata(&dst).map_err(|e| e.kind());
        let outside_mode = fs::metadata(&outside).map(|m| m.permissions().mode() & 0o777);
        let outside_content = fs::read_to_string(outside.join("keep.txt"));
        for directory in [&dst, &dst.join("read_only"), &nested, &outside] {
            let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o755));
        }

        assert!(error.contains("partial copy removed"), "{error}");
        assert_eq!(destination.unwrap_err(), ErrorKind::NotFound);
        assert_eq!(outside_mode.unwrap(), 0o555);
        assert_eq!(outside_content.unwrap(), "keep");
    }

    /// `path` without short names such as `RUNNER~1`, so that a link's target reads
    /// back as it was written whichever spelling Windows stores.
    #[cfg(windows)]
    fn long_path(path: &Path) -> std::path::PathBuf {
        crate::utils::paths::canonicalize(path).unwrap()
    }

    #[cfg(windows)]
    fn reparse_tag(path: &Path) -> u32 {
        let data = read_reparse_data(path).unwrap();
        u32::from_le_bytes(data[..4].try_into().unwrap())
    }

    #[cfg(windows)]
    fn copy_both_ways(src: &Path, dst: &Path, asynchronous: bool) {
        if asynchronous {
            drain_until_complete(copy_dir_file_with_progress(src, dst)).unwrap();
        } else {
            copy_dir_file_helper(src, dst).unwrap();
        }
    }

    /// The copy is a junction to the same folder, not a copy of that folder.
    #[cfg(windows)]
    fn assert_same_junction(copy: &Path, source: &Path, target: &Path) {
        use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;
        assert!(fs::symlink_metadata(copy).unwrap().is_symlink());
        assert_eq!(reparse_tag(copy), IO_REPARSE_TAG_MOUNT_POINT);
        assert_eq!(fs::read_link(copy).unwrap(), target);
        assert_eq!(fs::read_link(copy).unwrap(), fs::read_link(source).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn copies_folder_with_junction_on_windows() {
        use crate::operations::file_ops::windows_tests::make_junction;
        let tmp = tempfile::tempdir().unwrap();
        let root = long_path(tmp.path());
        let outside = root.join("outside");
        let src = root.join("source");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&src).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        fs::write(src.join("real.txt"), "data").unwrap();
        make_junction(&src.join("junction"), &outside);
        // std strips the junction's `\??\` prefix.
        assert_eq!(fs::read_link(src.join("junction")).unwrap(), outside);

        for asynchronous in [false, true] {
            let dst = root.join(if asynchronous { "async" } else { "sync" });
            copy_both_ways(&src, &dst, asynchronous);
            assert_same_junction(&dst.join("junction"), &src.join("junction"), &outside);
            assert_eq!(fs::read_to_string(dst.join("real.txt")).unwrap(), "data");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        }
        assert_same_junction(&src.join("junction"), &src.join("junction"), &outside);
        assert_eq!(fs::read_to_string(src.join("real.txt")).unwrap(), "data");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(windows)]
    #[test]
    fn copies_junction_source_item_on_windows() {
        use crate::operations::file_ops::windows_tests::make_junction;
        let tmp = tempfile::tempdir().unwrap();
        let root = long_path(tmp.path());
        let outside = root.join("outside");
        let gone = root.join("gone");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&gone).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        let src = root.join("junction");
        let dangling = root.join("dangling");
        make_junction(&src, &outside);
        make_junction(&dangling, &gone);
        fs::remove_dir(&gone).unwrap();

        for asynchronous in [false, true] {
            for (source, target) in [(&src, &outside), (&dangling, &gone)] {
                let dst = root.join("copy");
                copy_both_ways(source, &dst, asynchronous);
                assert_same_junction(&dst, source, target);
                fs::remove_dir(&dst).unwrap();
            }
        }
        assert_same_junction(&src, &src, &outside);
        assert!(!gone.exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(windows)]
    #[test]
    fn copies_symlinks_on_windows() {
        use std::os::windows::fs::{symlink_dir, symlink_file, MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_SYMLINK;

        let tmp = tempfile::tempdir().unwrap();
        let root = long_path(tmp.path());
        let outside = root.join("outside");
        let src = root.join("source");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&src).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        fs::write(src.join("real.txt"), "data").unwrap();
        let links = [
            ("file", Path::new("real.txt").to_path_buf(), false),
            ("relative_dir", Path::new(r"..\outside").to_path_buf(), true),
            ("absolute_dir", outside.clone(), true),
            (
                "dangling_file",
                Path::new("missing.txt").to_path_buf(),
                false,
            ),
            ("dangling_dir", Path::new("missing").to_path_buf(), true),
        ];
        for (name, target, is_dir) in &links {
            let link = src.join(name);
            let created = if *is_dir {
                symlink_dir(target, &link)
            } else {
                symlink_file(target, &link)
            };
            if let Err(e) = created {
                if e.raw_os_error() == Some(1314) {
                    eprintln!("Skipping: this account cannot create symbolic links");
                    return;
                }
                panic!("{e}");
            }
        }

        for asynchronous in [false, true] {
            let dst = root.join(if asynchronous { "async" } else { "sync" });
            copy_both_ways(&src, &dst, asynchronous);
            for (name, target, is_dir) in &links {
                let copy = dst.join(name);
                let metadata = fs::symlink_metadata(&copy).unwrap();
                assert!(metadata.is_symlink(), "{name}");
                assert_eq!(reparse_tag(&copy), IO_REPARSE_TAG_SYMLINK, "{name}");
                assert_eq!(
                    metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0,
                    *is_dir,
                    "{name}"
                );
                assert_eq!(&fs::read_link(&copy).unwrap(), target, "{name}");
            }
            assert_eq!(fs::read_to_string(dst.join("real.txt")).unwrap(), "data");
        }
        for (name, target, _) in &links {
            assert_eq!(&fs::read_link(src.join(name)).unwrap(), target);
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn symlink_privilege_error_names_developer_mode_on_windows() {
        let (src, dest, target) = (
            Path::new(r"C:\from\link"),
            Path::new(r"C:\to\link"),
            Path::new("real.txt"),
        );
        let refused = symlink_creation_error(src, dest, target, io::Error::from_raw_os_error(1314));
        assert_eq!(
            refused.to_string(),
            "Could not copy the link 'link': Windows only lets this account create symbolic links when Developer Mode is on"
        );
        let other = symlink_creation_error(src, dest, target, io::Error::from_raw_os_error(5));
        assert!(
            other
                .to_string()
                .starts_with(r"Failed to create symlink 'C:\to\link' -> 'real.txt' : "),
            "{other}"
        );
    }
}
