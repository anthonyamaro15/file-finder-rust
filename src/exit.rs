//! Leaving ff: quit confirmation, opening the selection with the system opener or
//! the editor, and the shell integration's result file.

#[cfg(not(windows))]
use std::process::Stdio;
use std::{
    io::{self, Write},
    path::Path,
    process::Command,
    sync::mpsc,
};

use copypasta::{ClipboardContext, ClipboardProvider};
use log::{debug, warn};
use ratatui::{
    backend::Backend,
    widgets::{Block, Borders, Paragraph},
    Terminal,
};

use crate::{app::App, operations::CopyMessage, status_bar::StatusBar};

/// Confirm once, then cancel and wait for cleanup before any exit route proceeds.
pub(crate) fn may_exit<B: Backend>(
    app: &mut App,
    status_bar: &mut StatusBar,
    key: &str,
    receiver: &mut Option<mpsc::Receiver<CopyMessage>>,
    terminal: &mut Terminal<B>,
    quit_error: &mut Option<String>,
) -> bool {
    use std::sync::atomic::Ordering;

    if let Err(warning) = app.confirm_quit(key, std::time::Instant::now()) {
        status_bar.show_warning(warning, None);
        return false;
    }
    let Some(operation) = app.busy_operation().filter(|kind| *kind != "delete") else {
        return true;
    };

    app.copy_cancel.store(true, Ordering::Relaxed);
    if let Some(job) = &app.job {
        job.cancel.store(true, Ordering::Relaxed);
    }
    let message = match operation {
        "trash" => "Waiting for the move to Trash to finish…".to_string(),
        // A selection's deletion stops after the item it's deleting.
        "deletion" => "Waiting for the item being deleted…".to_string(),
        _ => format!("Stopping the {operation} and removing partial files…"),
    };
    status_bar.show_info(message.clone(), None);
    // A draw failure must not bypass the wait and leave a worker writing.
    if let Err(error) = terminal.draw(|frame| {
        frame.render_widget(
            Paragraph::new(message)
                .block(Block::default().borders(Borders::ALL).title("Quitting"))
                .wrap(ratatui::widgets::Wrap { trim: true }),
            frame.size(),
        );
    }) {
        warn!("Could not redraw while stopping {operation}: {error}");
    }

    let result = if let Some(rx) = receiver.take() {
        let result = loop {
            match rx.recv() {
                Ok(CopyMessage::Completed { success: true, .. }) => break Ok(String::new()),
                Ok(CopyMessage::Completed { message, .. } | CopyMessage::Error(message)) => {
                    break Err(message)
                }
                Ok(_) => {} // Progress is not an acknowledgement of cancellation.
                Err(_) => break Err("Copy stopped unexpectedly before reporting a result".into()),
            }
        };
        app.copy_in_progress = false;
        app.copy_progress_message.clear();
        app.copy_files_processed = 0;
        app.copy_total_files = 0;
        app.copy_transfer = None;
        app.copy_destination = None;
        result
    } else if let Some(job) = app.job.take() {
        // A move already deleting its source deliberately ignores cancellation.
        job.wait()
    } else {
        Ok(String::new())
    };
    if let Err(error) = result {
        if error.contains("failed to remove partial") || !error.contains("cancelled") {
            *quit_error = Some(error);
        }
    }
    true
}

/// Puts text on the clipboard for the copy actions; tests swap in a fake so they never
/// touch the real clipboard.
pub type Clipboard = Box<dyn FnMut(&str) -> Result<(), String>>;

/// The system clipboard, opened on first use and kept open: on X11 the copied text is
/// only there while ff holds it. Opening fails without a display.
pub fn system_clipboard() -> Clipboard {
    let mut opened: Option<ClipboardContext> = None;
    Box::new(move |text| {
        let context = match &mut opened {
            Some(context) => context,
            None => opened.insert(ClipboardContext::new().map_err(|e| e.to_string())?),
        };
        context
            .set_contents(text.to_owned())
            .map_err(|e| e.to_string())
    })
}

/// Program that opens a file with the system default application.
#[cfg(not(windows))]
pub(crate) fn system_opener() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

/// Open `path` with its default application without waiting for it.
pub(crate) fn open_with_default_app(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        shell_open(path).map_err(|e| format!("Failed to open: {e}"))
    }
    #[cfg(not(windows))]
    {
        // Null stdio keeps opener output off the TUI.
        Command::new(system_opener())
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|e| format!("Failed to open with {}: {}", system_opener(), e))
    }
}

/// `text` as a NUL-terminated UTF-16 string for the Windows API.
#[cfg(windows)]
fn wide(text: &str) -> io::Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    Ok(text.encode_utf16().chain([0]).collect())
}

/// Open `path` as a double-click in Explorer does: no verb is named, so the file type's
/// default one runs. The path goes to the shell as a string of its own, so no
/// command-line quoting is involved.
#[cfg(windows)]
fn shell_open(path: &str) -> io::Result<()> {
    use windows_sys::Win32::{
        System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE},
        UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW},
    };
    const SW_SHOWNORMAL: i32 = 1;

    let file = wide(path)?;
    // Shell handlers can be COM objects. If the thread already has COM in another mode
    // this fails and the existing mode is kept.
    unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // ff exits right after, so wait for the launch to be handed off; report errors
        // (such as a file that is gone) to the status bar instead of a dialog. A file
        // type with no app still gets Windows' own "open with" picker.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpFile: file.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Write the selected path to the shell integration's result file.
/// The file must already exist (the shell function creates it with mktemp).
pub(crate) fn write_result_file(result_file: &Path, selected: &str) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(result_file)?
        .write_all(selected.as_bytes())
}

/// Open `file` with `editor` and wait for it to exit.
fn launch_editor(editor: &str, file: &str) -> Result<(), String> {
    if !Path::new(file).exists() {
        return Err(format!("'{}' no longer exists", file));
    }
    #[cfg(windows)]
    let program = find_on_path(
        editor,
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
    )
    .unwrap_or_else(|| editor.into());
    #[cfg(not(windows))]
    let program = editor;
    let status = Command::new(program)
        .arg(file)
        .status()
        .map_err(|e| format!("failed to launch '{}': {}", editor, e))?;

    if !status.success() {
        return Err(format!("'{}' failed with {}", editor, status));
    }
    debug!("Opened {} with {}", file, editor);
    Ok(())
}

/// Where a shell would find the program `name` on `path`. Windows' process launch only
/// looks for `name.exe`, but editors such as VS Code put a `code.cmd` on PATH; std runs
/// a `.cmd` or `.bat` through cmd.exe and escapes its arguments. Only the extensions it
/// can run are tried, in PATHEXT's order; `None` for a name with a directory or an
/// extension, or when nothing matches.
#[cfg(windows)]
fn find_on_path(
    name: &str,
    path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    const RUNNABLE: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];
    if name.contains(['/', '\\', ':']) || Path::new(name).extension().is_some() {
        return None;
    }
    let pathext = pathext
        .and_then(|exts| exts.to_str())
        .filter(|exts| !exts.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    let extensions: Vec<String> = pathext
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| RUNNABLE.contains(&ext.as_str()))
        .collect();
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            extensions
                .iter()
                .map(|ext| dir.join(format!("{name}{ext}")))
                .find(|candidate| candidate.is_file())
        })
}

/// Open the selection in the configured editor, or copy its path to the clipboard and
/// say so on stderr, with how to get Enter to cd for a folder. Call after the terminal
/// is restored; prints the path if no clipboard tool takes it.
pub fn handle_file_selection(file: &str, ide: Option<String>) -> Result<(), String> {
    if let Some(ide) = ide {
        return launch_editor(&ide, file);
    }

    let setup = Path::new(file)
        .is_dir()
        .then(crate::shell_setup::ShellConfig::current)
        .flatten()
        .map(|shell| (shell.source_command(), shell.has_integration()));
    if copy_to_system_clipboard(file) {
        let shown = crate::utils::format::replace_home_with_tilde(file);
        let copied = format!("ff: copied {shown} to the clipboard");
        eprintln!("{}", with_setup_hint(copied, setup));
    } else {
        warn!("No clipboard tool took the path");
        let unavailable = "ff: clipboard unavailable; path printed below".to_string();
        eprintln!("{}", with_setup_hint(unavailable, setup));
        println!("{}", file);
    }
    Ok(())
}

/// Clipboard tools in the shell integration's order; each is a separate process, so the
/// copy outlives ff (an X11 clipboard owned by ff itself would be gone).
#[cfg(not(windows))]
const CLIPBOARD_TOOLS: [&[&str]; 3] = [
    &["pbcopy"],
    &["wl-copy"],
    &["xclip", "-selection", "clipboard"],
];

/// Pipe `text` to the first clipboard tool that takes it.
#[cfg(not(windows))]
fn copy_to_system_clipboard(text: &str) -> bool {
    copy_with(&CLIPBOARD_TOOLS, text)
}

/// Windows keeps clipboard text after ff exits, so ff sets it itself.
#[cfg(windows)]
fn copy_to_system_clipboard(text: &str) -> bool {
    copy_with_clipboard(system_clipboard(), text)
}

/// Put `text` on `clipboard`; false (and a log line) when it refuses.
#[cfg(windows)]
fn copy_with_clipboard(mut clipboard: Clipboard, text: &str) -> bool {
    match clipboard(text) {
        Ok(()) => {
            debug!("Copied path to clipboard: {}", text);
            true
        }
        Err(error) => {
            warn!("Could not copy the path to the clipboard: {error}");
            false
        }
    }
}

/// Pipe `text` to the first of `tools` that runs and exits successfully.
#[cfg(not(windows))]
fn copy_with(tools: &[&[&str]], text: &str) -> bool {
    tools.iter().any(|tool| {
        let mut command = Command::new(tool[0]);
        if tool[0] == "pbcopy" {
            // pbcopy decodes stdin by the locale; paths are UTF-8 even under LANG=C.
            command.env("LC_CTYPE", "UTF-8");
        }
        let Ok(mut child) = command
            .args(&tool[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        // Closing stdin (end of the closure) lets the tool finish before the wait.
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        let copied = child.wait().is_ok_and(|status| status.success()) && wrote;
        if copied {
            debug!("Copied path to clipboard with {}: {}", tool[0], text);
        }
        copied
    })
}

/// What ff prints after Enter leaves with a path: `first`, then, for a folder in a shell
/// ff can set up, how to get Enter to cd there instead. `setup` is the command that
/// loads the shell's config and whether the config runs `ff init`.
fn with_setup_hint(first: String, setup: Option<(String, bool)>) -> String {
    match setup {
        Some((source, true)) => format!(
            "{first}\nff: to cd there on Enter instead, open a new terminal or run:  {source}"
        ),
        Some((_, false)) => {
            format!("{first}\nff: to cd there on Enter instead, run:  ff setup")
        }
        None => first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::background::tests::{assert_copy_finished, copy_progress, running_copy_app};

    #[test]
    fn confirmed_quit_cancels_copy_and_waits_for_the_final_message() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        for key in ["q", "o", "Enter"] {
            let mut app = running_copy_app();
            let cancel = app.copy_cancel.clone();
            let mut status = StatusBar::new();
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
            let mut quit_error = None;
            let (tx, rx) = mpsc::channel();
            let mut receiver = Some(rx);
            assert!(!may_exit(
                &mut app,
                &mut status,
                key,
                &mut receiver,
                &mut terminal,
                &mut quit_error
            ));
            assert!(!cancel.load(Ordering::Relaxed));

            let (returned_tx, returned_rx) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let allowed = may_exit(
                    &mut app,
                    &mut status,
                    key,
                    &mut receiver,
                    &mut terminal,
                    &mut quit_error,
                );
                assert_copy_finished(&app, &receiver);
                returned_tx
                    .send((
                        allowed,
                        app.copy_in_progress,
                        receiver.is_none(),
                        quit_error,
                    ))
                    .unwrap();
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(cancel.load(Ordering::Relaxed));
            tx.send(copy_progress()).unwrap();
            assert!(matches!(
                returned_rx.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let error =
                "Copy cancelled (failed to remove partial copy 'leftover': permission denied)";
            tx.send(CopyMessage::Error(error.into())).unwrap();
            let result = returned_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(result, (true, false, true, Some(error.into())));
            waiter.join().unwrap();
        }
    }

    #[test]
    fn confirmed_quit_reports_a_partial_archive_left_behind() {
        use std::{sync::atomic::Ordering, time::Duration};
        for (error, reported) in [
            ("Compression cancelled (partial archive removed)", false),
            (
                "Compression cancelled (failed to remove partial archive 'a.zip': denied)",
                true,
            ),
        ] {
            let mut app = App::new(Vec::new());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let work = move |cancel: std::sync::Arc<std::sync::atomic::AtomicBool>| {
                while !cancel.load(Ordering::Relaxed) {
                    assert!(std::time::Instant::now() < deadline, "never cancelled");
                    std::thread::yield_now();
                }
                Err(error.to_string())
            };
            app.start_job("compression", "Compressing 'a'…".into(), Vec::new(), work)
                .unwrap();
            let mut status = StatusBar::new();
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
            let (mut receiver, mut quit_error) = (None, None);
            for allowed in [false, true] {
                assert_eq!(
                    may_exit(
                        &mut app,
                        &mut status,
                        "q",
                        &mut receiver,
                        &mut terminal,
                        &mut quit_error
                    ),
                    allowed
                );
            }
            assert_eq!(quit_error, reported.then(|| error.to_string()));
        }
    }

    #[test]
    fn confirmed_quit_waits_for_uncancellable_trash() {
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        let mut app = App::new(Vec::new());
        let (release_tx, release_rx) = mpsc::channel();
        crate::event::popups::start_trash(&mut app, None, "notes.txt".into(), move |_| {
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
        let cancel = app.job.as_ref().unwrap().cancel.clone();
        let mut status = StatusBar::new();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
        let mut receiver = None;
        let mut quit_error = None;
        assert!(!may_exit(
            &mut app,
            &mut status,
            "q",
            &mut receiver,
            &mut terminal,
            &mut quit_error
        ));
        assert!(!cancel.load(Ordering::Relaxed));
        let (returned_tx, returned_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let allowed = may_exit(
                &mut app,
                &mut status,
                "q",
                &mut receiver,
                &mut terminal,
                &mut quit_error,
            );
            returned_tx
                .send((allowed, app.job.is_none(), status.error_message, quit_error))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cancel.load(Ordering::Relaxed) {
            assert!(
                Instant::now() < deadline,
                "quit never requested cancellation"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            returned_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release_tx.send(()).unwrap();
        let result = returned_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        assert_eq!(
            result,
            (
                true,
                true,
                Some("Waiting for the move to Trash to finish…".into()),
                None
            )
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn system_opener_matches_platform() {
        #[cfg(target_os = "macos")]
        assert_eq!(system_opener(), "open");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(system_opener(), "xdg-open");
    }

    #[test]
    fn write_result_file_truncates_existing_file() {
        let result_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(result_file.path(), "/a/much/longer/previous/path").unwrap();

        write_result_file(result_file.path(), "/tmp/selected").unwrap();

        assert_eq!(
            std::fs::read_to_string(result_file.path()).unwrap(),
            "/tmp/selected"
        );
    }

    #[test]
    fn write_result_file_does_not_create_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("ff_result");

        assert!(write_result_file(&missing, "/tmp/selected").is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn launch_editor_reports_missing_editor() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let file = file.path().to_str().unwrap();

        let err = launch_editor("ff-definitely-not-installed-xyz", file).unwrap_err();

        assert!(err.starts_with("failed to launch 'ff-definitely-not-installed-xyz': "));
    }

    #[test]
    fn launch_editor_reports_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.txt");
        let missing = missing.to_str().unwrap();

        let err = launch_editor("ff-definitely-not-installed-xyz", missing).unwrap_err();

        assert_eq!(err, format!("'{}' no longer exists", missing));
    }

    #[cfg(unix)]
    #[test]
    fn launch_editor_reports_non_zero_exit() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let file = file.path().to_str().unwrap();

        // `false` ignores its arguments and exits 1; `true` exits 0. Neither opens the file.
        let err = launch_editor("false", file).unwrap_err();

        assert_eq!(err, "'false' failed with exit status: 1");
        assert_eq!(launch_editor("true", file), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn copy_with_uses_the_first_tool_that_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("clip.txt");
        let out = out.to_str().unwrap();
        let writer: &[&str] = &["sh", "-c", "cat > \"$0\"", out];

        assert!(copy_with(
            &[&["ff-no-such-tool-xyz"], &["false"], writer],
            "~/Año/app"
        ));
        assert_eq!(std::fs::read_to_string(out).unwrap(), "~/Año/app");
        assert!(!copy_with(&[&["ff-no-such-tool-xyz"], &["false"]], "x"));
    }

    #[cfg(windows)]
    #[test]
    fn wide_keeps_every_character_of_the_path() {
        let path = r"C:\Users\Zoë\a & b ^ 100% (x) !, 日本 😀.txt";
        let encoded = wide(path).unwrap();
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(encoded.iter().filter(|&&unit| unit == 0).count(), 1);
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
            path
        );
        let error = wide("a\0b").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(windows)]
    #[test]
    fn shell_open_reports_a_missing_file() {
        // Nothing to open, so this only checks the call and its error path.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.txt");

        let error = open_with_default_app(missing.to_str().unwrap()).unwrap_err();

        assert!(error.starts_with("Failed to open: "), "{error}");
        assert!(error.contains("os error 2"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn copy_with_clipboard_reports_whether_the_clipboard_took_it() {
        let taken = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let sink = taken.clone();
        let fake: Clipboard = Box::new(move |text| {
            *sink.borrow_mut() = text.to_owned();
            Ok(())
        });
        assert!(copy_with_clipboard(fake, r"C:\Users\Zoë\Año"));
        assert_eq!(*taken.borrow(), r"C:\Users\Zoë\Año");

        let busy: Clipboard = Box::new(|_| Err("clipboard is busy".into()));
        assert!(!copy_with_clipboard(busy, "x"));
    }

    #[cfg(windows)]
    #[test]
    fn find_on_path_finds_cmd_launchers_in_path_and_pathext_order() {
        use std::ffi::OsString;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        // VS Code's bin folder: a shell script for Git Bash and the `.cmd` launcher.
        std::fs::write(first.path().join("code"), "").unwrap();
        std::fs::write(first.path().join("code.cmd"), "").unwrap();
        std::fs::write(second.path().join("code.exe"), "").unwrap();
        std::fs::write(second.path().join("zed.exe"), "").unwrap();
        std::fs::write(second.path().join("nvim.ps1"), "").unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        let find = |name, pathext: Option<&str>| {
            find_on_path(name, Some(&path), pathext.map(OsString::from).as_deref())
        };

        // The first folder on PATH wins, whatever the extension.
        assert_eq!(find("code", None), Some(first.path().join("code.cmd")));
        assert_eq!(find("zed", Some("")), Some(second.path().join("zed.exe")));
        // Within a folder PATHEXT's order decides.
        std::fs::write(first.path().join("code.exe"), "").unwrap();
        assert_eq!(
            find("code", Some(".CMD;.EXE")),
            Some(first.path().join("code.cmd"))
        );
        assert_eq!(
            find("code", Some(".exe;.cmd")),
            Some(first.path().join("code.exe"))
        );
        // Extensions std can't start are skipped, as are names with a folder or extension.
        assert_eq!(find("nvim", Some(".PS1;.EXE")), None);
        assert_eq!(find("code.cmd", None), None);
        assert_eq!(find(r".\code", None), None);
        assert_eq!(find_on_path("code", None, None), None);
    }

    #[cfg(windows)]
    #[test]
    fn launch_editor_passes_awkward_paths_to_a_cmd_launcher_intact() {
        let dir = tempfile::tempdir().unwrap();
        // Creates "<its first argument>.seen", so a mangled argument makes the wrong file.
        let launcher = dir.path().join("fake editor.cmd");
        std::fs::write(&launcher, "@echo off\r\ntype nul > \"%~1.seen\"\r\n").unwrap();
        let file = dir.path().join("a & b ^ 100% (x) !, Año.txt");
        std::fs::write(&file, "").unwrap();

        launch_editor(launcher.to_str().unwrap(), file.to_str().unwrap()).unwrap();

        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "a & b ^ 100% (x) !, Año.txt",
                "a & b ^ 100% (x) !, Año.txt.seen",
                "fake editor.cmd"
            ]
        );
    }

    #[test]
    fn the_exit_message_says_how_to_get_enter_to_cd() {
        let copied = "ff: copied ~/work/app to the clipboard";
        assert_eq!(with_setup_hint(copied.into(), None), copied);
        assert_eq!(
            with_setup_hint(copied.into(), Some(("source ~/.zshrc".into(), false))),
            format!("{copied}\nff: to cd there on Enter instead, run:  ff setup")
        );
        assert_eq!(
            with_setup_hint(copied.into(), Some(("source ~/.bashrc".into(), true))),
            format!(
                "{copied}\nff: to cd there on Enter instead, open a new terminal or run:  source ~/.bashrc"
            )
        );
    }
}
