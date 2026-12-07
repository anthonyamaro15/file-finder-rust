use crate::config::settings::LayoutStyle;
use crate::config::Settings;
use clap::{Parser, Subcommand, ValueEnum};
use log::{debug, warn};
use std::{
    env, io,
    path::{Path, PathBuf},
};

/// File Finder - Terminal-based file navigation and search tool
#[derive(Parser)]
#[command(name = "ff")]
#[command(version)]
#[command(about = "A fast, interactive file finder with editor integration")]
#[command(
    long_about = "File Finder (ff) is a terminal-based file navigation and search tool built in Rust.
It provides an interactive file browser with editor integration, search capabilities, and file preview functionality."
)]
pub struct CliArgs {
    /// Starting directory path
    #[arg(long, short = 's', value_name = "PATH")]
    pub start: Option<PathBuf>,

    /// Theme name or path to theme file
    #[arg(long, short = 't', value_name = "THEME")]
    pub theme: Option<String>,

    /// Editor to use for opening files
    #[arg(long, short = 'e', value_enum)]
    pub editor: Option<Editor>,

    /// Reset configuration to defaults
    #[arg(long)]
    pub reset_config: bool,

    /// Rebuild the folder index of root_dir, in the background
    #[arg(long)]
    pub rebuild_cache: bool,

    /// UI layout style (classic, modern, miller)
    #[arg(long, short = 'l', value_enum)]
    pub layout: Option<LayoutArg>,

    /// Hand the chosen path to the shell integration from `ff init` (through
    /// $FF_RESULT_FILE, or stdout without it) instead of copying it
    #[arg(long)]
    pub print_path: bool,

    /// Optional positional path argument (if --start also provided, --start takes precedence)
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Subcommand (e.g., init)
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Available subcommands
#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Generate shell integration script
    Init {
        /// Shell type to generate script for
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Add the shell integration to your shell's config file (zsh or bash)
    #[cfg_attr(
        windows,
        command(
            about = "Add the shell integration to your shell's config file (PowerShell or Git Bash)"
        )
    )]
    Setup,
}

/// Supported shells for init command
#[derive(Debug, Clone, ValueEnum)]
pub enum Shell {
    /// Zsh shell
    Zsh,
    /// Bash shell
    Bash,
    /// PowerShell (Windows PowerShell 5.1 or PowerShell 7)
    #[cfg(windows)]
    Powershell,
}

impl Shell {
    /// Generate the shell integration script
    pub fn generate_script(&self) -> &'static str {
        match self {
            Shell::Zsh | Shell::Bash => POSIX_SCRIPT,
            // ASCII only: Windows PowerShell 5.1 reads a program's output in the console's
            // code page, so anything else would be garbled when the profile line runs it.
            #[cfg(windows)]
            Shell::Powershell => {
                r#"# ff shell integration for PowerShell. Load it from your profile ($PROFILE) with:
#   Invoke-Expression (& ff init powershell | Out-String)
function ff {
    # The ff program, not this function.
    $ffExe = Get-Command ff -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -eq $ffExe) {
        Write-Error 'ff: the ff program was not found on PATH'
        return
    }

    # Commands that don't open ff run as they are. -cin is case-sensitive, so -v
    # isn't taken for -V.
    $direct = $args.Count -gt 0 -and $args[0] -cin 'init', 'help', 'setup'
    foreach ($arg in $args) {
        if ($arg -cin '-h', '--help', '-V', '--version', '--reset-config') { $direct = $true }
    }
    if ($direct) {
        & $ffExe @args
        return
    }

    # Run ff with print-path mode (writes the chosen path to $env:FF_RESULT_FILE)
    $tmp = [System.IO.Path]::GetTempFileName()
    $previous = $env:FF_RESULT_FILE
    try {
        $env:FF_RESULT_FILE = $tmp
        & $ffExe --print-path @args
        $result = [System.IO.File]::ReadAllText($tmp)
    } finally {
        # Runs on Ctrl+C too. Assigning $null removes a variable that wasn't set before.
        $env:FF_RESULT_FILE = $previous
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }

    # Nothing chosen (quit, or ff failed): $LASTEXITCODE stays as ff left it.
    if ($result -eq '') { return }

    # -LiteralPath: [ ] in a name are wildcards to -Path.
    if (Test-Path -LiteralPath $result -PathType Container) {
        Set-Location -LiteralPath $result
        return
    }
    # A file: copy it, or print it when there is no clipboard to copy to.
    try {
        Set-Clipboard -Value $result -ErrorAction Stop
        Write-Output "Path copied: $result"
    } catch {
        Write-Output $result
    }
}"#
            }
        }
    }
}

/// The zsh and bash function around `$copy`: the lines that copy a chosen file's path
/// (`$result`) and succeed only when it was copied. Only those differ in Git Bash.
macro_rules! posix_script {
    ($copy:literal) => {
        concat!(
            r#"# ff shell integration
ff() {
    # Commands that don't open ff run as they are.
    case "${1-}" in
        init|help|setup) command ff "$@"; return ;;
    esac
    local arg
    for arg in "$@"; do
        case "$arg" in
            -h|--help|-V|--version|--reset-config) command ff "$@"; return ;;
        esac
    done

    local tmp result
    tmp=$(mktemp "${TMPDIR:-/tmp}/ff_result.XXXXXX") || return

    # Run ff with print-path mode (writes selected path to $FF_RESULT_FILE)
    FF_RESULT_FILE="$tmp" command ff --print-path "$@"
    local rc=$?
    result=$(cat "$tmp")
    rm -f "$tmp"

    # Nothing chosen (quit, or ff failed): fail, so `ff && nvim .` stops here.
    [[ -n "$result" ]] || return $(( rc ? rc : 1 ))

    if [[ -d "$result" ]]; then
        cd "$result"
        return
    fi
"#,
            $copy,
            r#"; then
        echo "Path copied: $result"
    else
        echo "$result"
    fi
}"#
        )
    };
}

#[cfg(not(windows))]
const POSIX_SCRIPT: &str = posix_script!(
    r#"    # A file: copy it with the first clipboard tool that works, or print it.
    # The tools stay running to serve the copy, so they must not hold the caller's output.
    if { command -v pbcopy >/dev/null 2>&1 &&
        printf '%s' "$result" | LC_CTYPE=UTF-8 pbcopy >/dev/null 2>&1; } ||
        { command -v wl-copy >/dev/null 2>&1 &&
            printf '%s' "$result" | wl-copy >/dev/null 2>&1; } ||
        { command -v xclip >/dev/null 2>&1 &&
            printf '%s' "$result" | xclip -selection clipboard >/dev/null 2>&1; }"#
);

/// Git Bash on Windows: its /dev/clipboard device puts text on the Windows clipboard
/// (clip.exe would garble non-ASCII). The braces let `2>/dev/null` hide bash's own
/// message when the device can't be opened.
#[cfg(windows)]
const POSIX_SCRIPT: &str = posix_script!(
    r#"    # A file: copy it to the Windows clipboard, or print it.
    if { printf '%s' "$result" >/dev/clipboard; } 2>/dev/null"#
);

/// Supported editors
#[derive(Debug, Clone, ValueEnum)]
pub enum Editor {
    Nvim,
    Vscode,
    Zed,
}

impl std::fmt::Display for Editor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Editor::Nvim => write!(f, "nvim"),
            Editor::Vscode => write!(f, "vscode"),
            Editor::Zed => write!(f, "zed"),
        }
    }
}

/// Layout style for CLI
#[derive(Debug, Clone, ValueEnum)]
pub enum LayoutArg {
    /// Classic UI with heavy borders and emoji icons
    Classic,
    /// Modern UI with minimal borders and nerd font icons (default)
    Modern,
    /// Miller columns three-pane layout
    Miller,
}

impl From<LayoutArg> for LayoutStyle {
    fn from(arg: LayoutArg) -> Self {
        match arg {
            LayoutArg::Classic => LayoutStyle::Classic,
            LayoutArg::Modern => LayoutStyle::Modern,
            LayoutArg::Miller => LayoutStyle::Miller,
        }
    }
}

/// Effective configuration after applying precedence rules
/// Precedence: CLI > ENV (future) > settings.toml > built-in defaults
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub start_path: PathBuf,
    pub theme: Option<String>,
    pub editor: Option<Editor>,
    pub layout_style: LayoutStyle,
    /// Print selected path to stdout instead of copying to clipboard
    pub print_path: bool,
    /// Shown once in the UI when the settings start path was unusable
    pub start_notice: Option<String>,
    /// The folder the folder index covers: `root_dir`, whatever folder ff opens in
    pub index_root: PathBuf,
    /// Shown once in the UI when `root_dir` was unusable
    pub index_notice: Option<String>,
}

impl CliArgs {
    /// Get the effective start path with proper precedence
    /// If both positional [path] and --start are provided, prefer --start with warning
    pub fn get_effective_start_path(&self) -> Option<PathBuf> {
        match (&self.start, &self.path) {
            (Some(start_path), Some(pos_path)) => {
                warn!(
                    "Both --start '{}' and positional path '{}' provided. Using --start.",
                    start_path.display(),
                    pos_path.display()
                );
                Some(start_path.clone())
            }
            (Some(start_path), None) => Some(start_path.clone()),
            (None, Some(pos_path)) => Some(pos_path.clone()),
            (None, None) => None,
        }
    }

    /// Parse command line arguments
    pub fn parse_args() -> Self {
        Self::parse()
    }
}

/// Path normalization utilities
pub(crate) mod path_utils {
    use super::*;
    use std::io;

    /// Normalize a path by:
    /// 1. Expanding ~ to home directory
    /// 2. Converting "." to current directory
    /// 3. Canonicalizing the path if it exists
    pub fn normalize_path(path: &Path) -> io::Result<PathBuf> {
        let expanded = expand_home(path)?;
        let absolute = if expanded == Path::new(".") {
            env::current_dir()?
        } else if expanded.is_relative() {
            env::current_dir()?.join(expanded)
        } else {
            expanded
        };

        // Try to canonicalize, but fall back to the absolute path if it fails
        // (e.g., if the path doesn't exist yet)
        crate::utils::paths::canonicalize(&absolute).or(Ok(absolute))
    }

    /// Expand ~ to the home directory: `~` alone, or `~/…` (also `~\…` on Windows)
    pub(crate) fn expand_home(path: &Path) -> io::Result<PathBuf> {
        if let Some(path_str) = path.to_str() {
            if let Some(remainder) = path_str
                .strip_prefix('~')
                .and_then(|rest| rest.strip_prefix(std::path::is_separator))
            {
                if let Some(home) = dirs::home_dir() {
                    return Ok(home.join(remainder));
                }
            } else if path_str == "~" {
                if let Some(home) = dirs::home_dir() {
                    return Ok(home);
                }
            }
        }
        Ok(path.to_path_buf())
    }
}

/// Pick the start directory. A CLI path that isn't a directory is an error;
/// a settings path that isn't one falls back to `fallback`, with a notice for the UI.
fn resolve_start_path(
    cli_path: Option<PathBuf>,
    settings_path: PathBuf,
    fallback: Option<PathBuf>,
) -> io::Result<(PathBuf, Option<String>)> {
    if let Some(path) = cli_path {
        return match path.metadata() {
            Ok(metadata) if metadata.is_dir() => Ok((path, None)),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("start path '{}' is not a directory", path.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
                e.kind(),
                format!("start path '{}' does not exist", path.display()),
            )),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("start path '{}': {}", path.display(), e),
            )),
        };
    }

    if settings_path.is_dir() {
        return Ok((settings_path, None));
    }
    let reason = not_a_folder(&settings_path);
    let fallback = fallback.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "start path '{}' {} and no fallback directory is available",
                settings_path.display(),
                reason
            ),
        )
    })?;
    let notice = format!(
        "Start path '{}' {} — opened {}",
        settings_path.display(),
        reason,
        fallback.display()
    );
    Ok((fallback, Some(notice)))
}

/// Why `path`, which isn't a folder, can't be used.
fn not_a_folder(path: &Path) -> &'static str {
    if path.exists() {
        "is not a directory"
    } else {
        "not found"
    }
}

/// The folder to index: `root_dir`, or `start_path` with a notice for the UI when
/// `root_dir` isn't a folder.
fn resolve_index_root(root_dir: &str, start_path: &Path) -> (PathBuf, Option<String>) {
    let root =
        path_utils::normalize_path(Path::new(root_dir)).unwrap_or_else(|_| PathBuf::from(root_dir));
    if root.is_dir() {
        return (root, None);
    }
    let notice = format!(
        "root_dir '{}' {} — global search covers {}",
        root.display(),
        not_a_folder(&root),
        start_path.display()
    );
    (start_path.to_path_buf(), Some(notice))
}

/// Compute effective configuration by applying precedence rules
/// Precedence: CLI > ENV (future) > settings.toml > built-in defaults
pub fn compute_effective_config(
    cli_args: &CliArgs,
    settings: &Settings,
) -> io::Result<EffectiveConfig> {
    // Determine effective start path
    let cli_path = match cli_args.get_effective_start_path() {
        Some(cli_path) => {
            debug!("Using CLI-provided start path: {}", cli_path.display());
            Some(path_utils::normalize_path(&cli_path)?)
        }
        None => {
            debug!("Using settings start path: {}", settings.start_path);
            None
        }
    };
    let settings_path = path_utils::normalize_path(&PathBuf::from(&settings.start_path))
        .unwrap_or_else(|_| PathBuf::from(&settings.start_path));
    // Settings from 0.3.2 and earlier hold ~/Desktop even where there is none; open home
    // quietly there, as a new install's default does.
    let settings_path = match dirs::home_dir() {
        Some(home) if settings_path == home.join("Desktop") && !settings_path.exists() => home,
        _ => settings_path,
    };
    let fallback = env::current_dir()
        .ok()
        .filter(|dir| dir.is_dir())
        .or_else(dirs::home_dir);
    let (start_path, start_notice) = resolve_start_path(cli_path, settings_path, fallback)?;
    let (index_root, index_notice) = resolve_index_root(&settings.root_dir, &start_path);
    for notice in start_notice.iter().chain(&index_notice) {
        warn!("{}", notice);
    }

    // Determine effective theme (CLI > settings > default)
    let theme = cli_args
        .theme
        .clone()
        .or_else(|| Some("onedark".to_string())); // Default theme if none specified

    // Determine effective editor (CLI > settings > none)
    let editor = cli_args.editor.clone();

    // Determine effective layout style (CLI > settings > default)
    let layout_style = cli_args
        .layout
        .clone()
        .map(LayoutStyle::from)
        .unwrap_or_else(|| settings.layout_style.clone());

    // Print path mode (CLI only, no settings equivalent)
    let print_path = cli_args.print_path;

    debug!(
        "Effective config - Start: {}, Theme: {:?}, Editor: {:?}, Layout: {:?}, PrintPath: {}",
        start_path.display(),
        theme,
        editor,
        layout_style,
        print_path
    );

    Ok(EffectiveConfig {
        start_path,
        theme,
        editor,
        layout_style,
        print_path,
        start_notice,
        index_root,
        index_notice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_home_expands_a_leading_tilde_only() {
        use path_utils::expand_home;
        let home = dirs::home_dir().unwrap();
        let expand = |path: &str| expand_home(Path::new(path)).unwrap();
        assert_eq!(expand("~"), home);
        assert_eq!(expand("~/a"), home.join("a"));
        for kept in ["~a", "a/~/b", "/a"] {
            assert_eq!(expand(kept), Path::new(kept));
        }
    }

    #[cfg(windows)]
    #[test]
    fn expand_home_takes_a_backslash_on_windows() {
        use path_utils::expand_home;
        let home = dirs::home_dir().unwrap();
        let expanded = expand_home(Path::new(r"~\Documents\notes")).unwrap();
        assert_eq!(expanded, home.join("Documents").join("notes"));
        assert_eq!(
            expanded.to_string_lossy(),
            format!(r"{}\Documents\notes", home.display())
        );
    }

    #[test]
    fn shell_script_uses_private_result_file() {
        for shell in [Shell::Zsh, Shell::Bash] {
            let script = shell.generate_script();
            assert!(script.contains("mktemp"));
            assert!(script.contains(r#"FF_RESULT_FILE="$tmp" command ff --print-path"#));
            assert!(script.contains(r#"rm -f "$tmp""#));
            assert!(!script.contains("/tmp/ff_result"));
            // bash takes a CR as part of a command (the source may be checked out with CRLF).
            assert!(!script.contains('\r'));
        }
    }

    /// Quitting without a choice must fail, so `ff && nvim .` stops; a chosen folder cds;
    /// commands that don't open ff keep their own status. Runs in bash and zsh where present.
    #[cfg(unix)]
    #[test]
    fn shell_function_fails_on_cancel_and_cds_on_a_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        // A stand-in ff: writes `dest` as the result only when $PICK is set, and exits
        // with $CODE.
        let stub = bin.join("ff");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\n[ -n \"$PICK\" ] && printf %s '{}' > \"$FF_RESULT_FILE\"\nexit ${{CODE:-0}}\n",
                dest.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dest = dest.canonicalize().unwrap();

        for (shell, kind) in [("bash", Shell::Bash), ("zsh", Shell::Zsh)] {
            // `set -u` too: the function must not read unset arguments.
            let script = format!(
                "{}\nset -u\nff && echo ran; echo \"cancel=$?\"\nCODE=3 ff; echo \"failed=$?\"\n\
                 ff --version; echo \"version=$?\"\nPICK=1 ff; echo \"pick=$? $(pwd -P)\"\n",
                kind.generate_script()
            );
            let out = match std::process::Command::new(shell)
                .arg("-c")
                .arg(script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
            {
                Ok(out) => out,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("{shell}: {e}"),
            };
            let out = String::from_utf8(out.stdout).unwrap();
            let lines: Vec<&str> = out.lines().collect();

            assert!(!lines.contains(&"ran"), "{shell}: {out}");
            assert!(lines.contains(&"cancel=1"), "{shell}: {out}");
            assert!(lines.contains(&"failed=3"), "{shell}: {out}");
            assert!(lines.contains(&"version=0"), "{shell}: {out}");
            let pick = format!("pick=0 {}", dest.display());
            assert!(lines.contains(&pick.as_str()), "{shell}: {out}");
        }
    }

    /// A chosen file goes to the first clipboard tool that works: a failing wl-copy (X11
    /// with wl-clipboard installed) falls through to xclip, and "Path copied" only shows
    /// when a tool took the path.
    #[cfg(unix)]
    #[test]
    fn shell_function_copies_a_file_with_the_first_tool_that_works() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let file = dir.path().join("notes.md");
        let clip = dir.path().join("clip");
        let stub = |name: &str, body: String| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "ff",
            format!("printf %s '{}' > \"$FF_RESULT_FILE\"\n", file.display()),
        );
        stub("wl-copy", "echo 'no Wayland' >&2\nexit 1\n".into());
        stub(
            "xclip",
            format!("[ -z \"$XCLIP_FAIL\" ] && cat > '{}'\n", clip.display()),
        );
        // Found on this machine's PATH; the function runs with only the stubs and these.
        let which = |tool: &str| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join(tool))
                .find(|path| path.is_file())
        };
        for tool in ["mktemp", "cat", "rm"] {
            std::os::unix::fs::symlink(which(tool).unwrap(), bin.join(tool)).unwrap();
        }

        let mut ran = 0;
        for (shell, kind, flags) in [
            ("bash", Shell::Bash, &["-c"][..]),
            ("zsh", Shell::Zsh, &["-f", "-c"][..]),
        ] {
            let Some(shell_path) = which(shell) else {
                continue;
            };
            ran += 1;
            let _ = std::fs::remove_file(&clip);
            let script = format!(
                "{}\nff; echo \"rc=$?\"\nexport XCLIP_FAIL=1\nff; echo \"rc=$?\"\n",
                kind.generate_script()
            );
            let out = std::process::Command::new(shell_path)
                .args(flags)
                .arg(script)
                .env("PATH", &bin)
                .output()
                .unwrap();
            let stdout = String::from_utf8(out.stdout).unwrap();
            let stderr = String::from_utf8(out.stderr).unwrap();
            let file = file.display().to_string();
            let copied = format!("Path copied: {file}");
            assert_eq!(
                stdout.lines().collect::<Vec<_>>(),
                [copied.as_str(), "rc=0", file.as_str(), "rc=0"],
                "{shell}: {stdout}{stderr}"
            );
            assert_eq!(std::fs::read_to_string(&clip).unwrap(), file, "{shell}");
            assert_eq!(stderr, "", "{shell}");
        }
        assert!(ran > 0, "no bash or zsh to run the function in");
    }

    #[cfg(windows)]
    #[test]
    fn powershell_script_is_ascii_and_uses_private_result_file() {
        let script = Shell::Powershell.generate_script();
        assert!(script.is_ascii());
        assert!(script.contains("[System.IO.Path]::GetTempFileName()"));
        assert!(script.contains("& $ffExe --print-path @args"));
        assert!(script.contains("Remove-Item -LiteralPath $tmp"));
    }

    /// Runs the PowerShell function against a stand-in `ff.cmd`, in every PowerShell
    /// installed (Windows PowerShell 5.1 as `powershell`, PowerShell 7 as `pwsh`).
    #[cfg(windows)]
    mod powershell {
        use super::Shell;
        use std::path::{Path, PathBuf};

        /// The stand-in ff: logs its arguments and the result file it was given, prints
        /// the script for `init`, copies $PICK over the result file (exact bytes) and
        /// exits with $CODE.
        const STUB: &str = "@echo off\r\n\
            set \"FILE=none\"\r\n\
            if defined FF_RESULT_FILE set \"FILE=%FF_RESULT_FILE%\"\r\n\
            >>\"%FF_LOG%\" echo [%*] %FILE%\r\n\
            if \"%~1\"==\"init\" type \"%FF_SCRIPT%\"\r\n\
            if defined PICK copy /y /b \"%PICK%\" \"%FF_RESULT_FILE%\" >nul\r\n\
            if defined CODE exit /b %CODE%\r\n\
            exit /b 0\r\n";

        /// Run before each test body: strict, failing on any error, with a Set-Clipboard
        /// that never reaches the real clipboard, and the function loaded the way a
        /// profile loads it.
        const PREAMBLE: &str = r#"$ProgressPreference = 'SilentlyContinue'
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
function Set-Clipboard {
    [CmdletBinding()]
    param([Parameter(Mandatory = $true)] $Value)
    if ($env:CLIP_FAIL) { throw 'no clipboard here' }
    [System.IO.File]::WriteAllText($env:FF_CLIP, $Value)
}
if ((Get-Command Set-Clipboard).CommandType -ne 'Function') { throw 'Set-Clipboard is not the stand-in' }
function Write-Report($Line) { [System.IO.File]::AppendAllText($env:FF_REPORT, "$Line`n") }
Invoke-Expression (& ff init powershell | Out-String)
"#;

        pub struct Run {
            pub shell: &'static str,
            pub stdout: String,
            /// Lines from Write-Report (UTF-8, unlike PowerShell's stdout)
            pub report: Vec<String>,
            /// The stand-in's log: `[arguments] result file`
            pub log: Vec<String>,
            pub clip: Option<String>,
        }

        pub struct Harness {
            pub dir: tempfile::TempDir,
        }

        impl Harness {
            pub fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let bin = dir.path().join("bin");
                std::fs::create_dir(&bin).unwrap();
                std::fs::write(bin.join("ff.cmd"), STUB).unwrap();
                std::fs::write(
                    dir.path().join("script.txt"),
                    Shell::Powershell.generate_script(),
                )
                .unwrap();
                Harness { dir }
            }

            pub fn path(&self, name: &str) -> PathBuf {
                self.dir.path().join(name)
            }

            /// Run `body` after the preamble in each PowerShell found; `envs` are set for it.
            pub fn run(&self, body: &str, envs: &[(&str, &Path)]) -> Vec<Run> {
                let mut runs = Vec::new();
                for shell in ["powershell", "pwsh"] {
                    let Some(exe) = find_on_path(shell) else {
                        continue;
                    };
                    let (log, report, clip) =
                        (self.path("log"), self.path("report"), self.path("clip"));
                    for file in [&log, &report, &clip] {
                        let _ = std::fs::remove_file(file);
                    }
                    // Only the stand-in and system tools on PATH, so the real ff is never run.
                    let system = std::env::var("SystemRoot").unwrap();
                    let mut command = std::process::Command::new(exe);
                    command
                        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
                        .arg(encode_command(&format!("{PREAMBLE}{body}")))
                        .current_dir(self.dir.path())
                        .env(
                            "PATH",
                            format!(r"{};{system}\System32", self.path("bin").display()),
                        )
                        .env("FF_LOG", &log)
                        .env("FF_REPORT", &report)
                        .env("FF_CLIP", &clip)
                        .env("FF_SCRIPT", self.path("script.txt"))
                        .stdin(std::process::Stdio::null());
                    for name in ["FF_RESULT_FILE", "PICK", "CODE", "CLIP_FAIL"] {
                        command.env_remove(name);
                    }
                    for (name, value) in envs {
                        command.env(name, value);
                    }
                    let out = command.output().unwrap();
                    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    assert!(out.status.success(), "{shell}: {stdout}{stderr}");
                    assert_eq!(stderr, "", "{shell}: {stdout}");
                    let lines = |path: &Path| {
                        std::fs::read_to_string(path)
                            .unwrap_or_default()
                            .lines()
                            .map(|line| line.trim_end().to_string())
                            .collect::<Vec<_>>()
                    };
                    runs.push(Run {
                        shell,
                        stdout,
                        report: lines(&report),
                        log: lines(&log),
                        clip: std::fs::read_to_string(&clip).ok(),
                    });
                }
                assert!(
                    !runs.is_empty(),
                    "no powershell or pwsh to run the function in"
                );
                runs
            }
        }

        fn find_on_path(name: &str) -> Option<PathBuf> {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join(format!("{name}.exe")))
                .find(|path| path.is_file())
        }

        /// The script for -EncodedCommand (base64 of UTF-16LE): no script file, which the
        /// execution policy could block, and no quoting or code page in the way.
        fn encode_command(script: &str) -> String {
            const DIGITS: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let n = chunk
                    .iter()
                    .enumerate()
                    .fold(0u32, |n, (i, &b)| n | ((b as u32) << (16 - 8 * i)));
                for i in 0..4 {
                    if i <= chunk.len() {
                        out.push(DIGITS[((n >> (18 - 6 * i)) & 63) as usize] as char);
                    } else {
                        out.push('=');
                    }
                }
            }
            out
        }

        /// A file holding `text` as UTF-8 for the stand-in to hand back as the result.
        pub fn result_file(harness: &Harness, name: &str, text: &str) -> PathBuf {
            let path = harness.path(name);
            std::fs::write(&path, text).unwrap();
            path
        }

        /// The result file the stand-in was given, from its log line.
        pub fn logged_result_file(line: &str) -> PathBuf {
            let (_, file) = line.rsplit_once("] ").unwrap();
            assert_ne!(file, "none", "{line}");
            PathBuf::from(file)
        }
    }

    /// Quitting changes nothing and keeps ff's status; a chosen folder, even one with
    /// a space, brackets, `$`, a backtick, an apostrophe and non-ASCII in its name,
    /// becomes the current location; a missing ff is a clear error.
    #[cfg(windows)]
    #[test]
    fn powershell_function_does_nothing_on_cancel_and_cds_on_a_folder() {
        let harness = powershell::Harness::new();
        let plain = harness.path("dest");
        let odd = harness.path("it's [1] $HOME `n \u{e9}\u{4e2d}");
        std::fs::create_dir(&plain).unwrap();
        std::fs::create_dir(&odd).unwrap();
        // ff hands back canonical paths; CI temp folders have short RUNNER~1 names.
        let plain = crate::utils::paths::canonicalize(&plain).unwrap();
        let odd = crate::utils::paths::canonicalize(&odd).unwrap();
        let start = crate::utils::paths::canonicalize(harness.dir.path()).unwrap();
        let pick_plain = powershell::result_file(&harness, "pick_plain", plain.to_str().unwrap());
        let pick_odd = powershell::result_file(&harness, "pick_odd", odd.to_str().unwrap());

        let body = r#"Set-Location -LiteralPath $env:START
ff; Write-Report "cancel=$LASTEXITCODE $((Get-Location).Path)"
$env:CODE = '3'; ff; Remove-Item Env:CODE
Write-Report "failed=$LASTEXITCODE $((Get-Location).Path)"
$env:PICK = $env:PICK_PLAIN; ff; Write-Report "pick=$LASTEXITCODE $((Get-Location).Path)"
$env:PICK = $env:PICK_ODD; ff; Write-Report "odd=$LASTEXITCODE $((Get-Location).Path)"
Remove-Item Env:PICK
$env:PATH = "$env:SystemRoot\System32"
try { ff } catch { Write-Report "missing=$($_.Exception.Message)" }
"#;
        for run in harness.run(
            body,
            &[
                ("START", &start),
                ("PICK_PLAIN", &pick_plain),
                ("PICK_ODD", &pick_odd),
            ],
        ) {
            let shell = run.shell;
            assert_eq!(run.stdout, "", "{shell}");
            assert_eq!(
                run.report,
                [
                    format!("cancel=0 {}", start.display()),
                    format!("failed=3 {}", start.display()),
                    format!("pick=0 {}", plain.display()),
                    format!("odd=0 {}", odd.display()),
                    "missing=ff: the ff program was not found on PATH".to_string(),
                ],
                "{shell}"
            );
        }
    }

    /// Arguments reach ff after --print-path as they were typed; commands that don't open
    /// ff (matched case-sensitively) run without --print-path or a result file; loading
    /// the function again, with it already defined, works.
    #[cfg(windows)]
    #[test]
    fn powershell_function_passes_arguments_and_commands_through() {
        let harness = powershell::Harness::new();
        let body = r#"Invoke-Expression (& ff init powershell | Out-String)
Write-Report "loaded=$((Get-Command ff).CommandType)"
ff -s x -e nvim --layout miller
ff -v
ff Init
ff x setup
ff --version
ff -V
ff setup
ff help
ff -s x --help
ff -h
ff --reset-config
"#;
        for run in harness.run(body, &[]) {
            let shell = run.shell;
            assert_eq!(run.stdout, "", "{shell}");
            assert_eq!(run.report, ["loaded=Function"], "{shell}");
            let opened = [
                "--print-path -s x -e nvim --layout miller",
                "--print-path -v",
                "--print-path Init",
                "--print-path x setup",
            ];
            let direct = [
                "--version",
                "-V",
                "setup",
                "help",
                "-s x --help",
                "-h",
                "--reset-config",
            ];
            let log = &run.log;
            assert_eq!(
                log.len(),
                2 + opened.len() + direct.len(),
                "{shell}: {log:?}"
            );
            // Loaded twice: once by the preamble, once again by the body.
            assert_eq!(log[..2], ["[init powershell] none"; 2], "{shell}");
            for (line, args) in log[2..].iter().zip(opened) {
                assert!(line.starts_with(&format!("[{args}] ")), "{shell}: {line}");
                let file = powershell::logged_result_file(line);
                assert!(!file.exists(), "{shell}: {} left behind", file.display());
            }
            let direct: Vec<String> = direct.iter().map(|args| format!("[{args}] none")).collect();
            assert_eq!(log[2 + opened.len()..], direct, "{shell}");
        }
    }

    /// FF_RESULT_FILE is the caller's again afterwards: unset stays unset, a value is
    /// kept, whether or not something was chosen; each run gets its own temp file.
    #[cfg(windows)]
    #[test]
    fn powershell_function_restores_ff_result_file() {
        let harness = powershell::Harness::new();
        let dest = harness.path("dest");
        std::fs::create_dir(&dest).unwrap();
        let dest = crate::utils::paths::canonicalize(&dest).unwrap();
        let pick = powershell::result_file(&harness, "pick", dest.to_str().unwrap());

        let body = r#"ff; Write-Report "unset=$(Test-Path Env:FF_RESULT_FILE)"
$env:PICK = $env:PICK_DEST; ff; Remove-Item Env:PICK
Write-Report "unset=$(Test-Path Env:FF_RESULT_FILE)"
$env:FF_RESULT_FILE = 'C:\keep [me]'
ff; Write-Report "set=$env:FF_RESULT_FILE"
$env:PICK = $env:PICK_DEST; ff; Write-Report "set=$env:FF_RESULT_FILE"
"#;
        for run in harness.run(body, &[("PICK_DEST", &pick)]) {
            let shell = run.shell;
            assert_eq!(run.stdout, "", "{shell}");
            assert_eq!(
                run.report,
                [
                    "unset=False",
                    "unset=False",
                    r"set=C:\keep [me]",
                    r"set=C:\keep [me]"
                ],
                "{shell}"
            );
            let files: Vec<PathBuf> = run.log[1..]
                .iter()
                .map(|line| powershell::logged_result_file(line))
                .collect();
            assert_eq!(files.len(), 4, "{shell}: {:?}", run.log);
            for (i, file) in files.iter().enumerate() {
                assert!(!file.exists(), "{shell}: {} left behind", file.display());
                assert!(
                    !files[..i].contains(file),
                    "{shell}: {} reused",
                    file.display()
                );
            }
        }
    }

    /// A chosen file goes to Set-Clipboard (the test's stand-in, never the real one) with
    /// "Path copied"; when Set-Clipboard fails, only the path is printed.
    #[cfg(windows)]
    #[test]
    fn powershell_function_copies_a_chosen_file() {
        let harness = powershell::Harness::new();
        let file = harness.path("notes it's [1].md");
        std::fs::write(&file, "").unwrap();
        let file = crate::utils::paths::canonicalize(&file).unwrap();
        let pick = powershell::result_file(&harness, "pick", file.to_str().unwrap());

        let body = r#"$env:PICK = $env:PICK_FILE
ff; Write-Report "rc=$LASTEXITCODE"
$env:CLIP_FAIL = '1'
ff; Write-Report "rc=$LASTEXITCODE"
"#;
        for run in harness.run(body, &[("PICK_FILE", &pick)]) {
            let shell = run.shell;
            let file = file.display().to_string();
            assert_eq!(
                run.stdout.lines().collect::<Vec<_>>(),
                [format!("Path copied: {file}"), file.clone()],
                "{shell}"
            );
            assert_eq!(run.report, ["rc=0", "rc=0"], "{shell}");
            assert_eq!(run.clip.as_deref(), Some(file.as_str()), "{shell}");
        }
    }

    /// Runs the bash function in Git for Windows' bash against a stand-in `ff`; the
    /// tests skip when Git isn't installed.
    #[cfg(windows)]
    mod git_bash {
        use super::Shell;
        use std::path::{Path, PathBuf};
        use std::process::Command;

        /// The stand-in ff, a bash script: logs its arguments and the result file it was
        /// given, has a Windows program (as the real ff is) copy $PICK over the result
        /// file, and exits with $CODE.
        const STUB: &str = "#!/bin/sh\n\
            { for arg; do printf '<%s>' \"$arg\"; done; printf ' %s\\n' \"${FF_RESULT_FILE-none}\"; } >>\"$FF_LOG\"\n\
            if [ -n \"${PICK-}\" ]; then write.cmd; fi\n\
            exit ${CODE:-0}\n";

        /// What the stand-in runs to write the result: logs the result file as a Windows
        /// program sees it and copies $PICK over it (exact bytes).
        const WRITE: &str = "@echo off\r\n\
            >>\"%FF_LOG%\" echo native %FF_RESULT_FILE%\r\n\
            copy /y /b \"%PICK%\" \"%FF_RESULT_FILE%\" >nul\r\n";

        /// The device the function copies to. The tests put `"$FF_CLIP"` in its place,
        /// so they never write the real clipboard.
        const CLIPBOARD: &str = ">/dev/clipboard";

        /// Git for Windows' own bash (`bash` on PATH may be WSL's): in Program Files, or
        /// next to the `git` on PATH.
        fn find_git_bash() -> Option<PathBuf> {
            let program_files = std::env::var_os("ProgramFiles")
                .map(|dir| PathBuf::from(dir).join(r"Git\usr\bin\bash.exe"));
            let next_to_git = || {
                let out = Command::new("git").arg("--exec-path").output().ok()?;
                // <Git>\<mingw64 or ucrt64>\libexec\git-core
                let exec_path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
                Some(exec_path.ancestors().nth(3)?.join(r"usr\bin\bash.exe"))
            };
            program_files
                .filter(|bash| bash.is_file())
                .or_else(|| next_to_git().filter(|bash| bash.is_file()))
        }

        pub struct Run {
            pub stdout: String,
            /// The stand-in's log: `<argument>... result file`, and `native <result file>`
            /// from the Windows program
            pub log: Vec<String>,
        }

        pub struct Harness {
            pub dir: tempfile::TempDir,
            bash: PathBuf,
        }

        impl Harness {
            /// `None` without Git Bash.
            pub fn new() -> Option<Self> {
                let bash = find_git_bash()?;
                let dir = tempfile::tempdir().unwrap();
                let bin = dir.path().join("bin");
                std::fs::create_dir(&bin).unwrap();
                std::fs::create_dir(dir.path().join("tmp")).unwrap();
                std::fs::write(bin.join("ff"), STUB).unwrap();
                std::fs::write(bin.join("write.cmd"), WRITE).unwrap();
                let script = Shell::Bash.generate_script();
                assert_eq!(script.matches("/dev/clipboard").count(), 1, "{script}");
                assert_eq!(script.matches(CLIPBOARD).count(), 1, "{script}");
                let script = script.replace(CLIPBOARD, r#">"$FF_CLIP""#);
                std::fs::write(dir.path().join("script.sh"), script).unwrap();
                Some(Harness { dir, bash })
            }

            pub fn path(&self, name: &str) -> PathBuf {
                self.dir.path().join(name)
            }

            /// Run `body` in bash, strict about unset variables, after loading the function
            /// the way `eval "$(ff init bash)"` does; `envs` are set for it.
            pub fn run(&self, body: &str, envs: &[(&str, &Path)]) -> Run {
                let log = self.path("log");
                let _ = std::fs::remove_file(&log);
                let body_file = self.path("body.sh");
                std::fs::write(
                    &body_file,
                    format!("eval \"$(cat \"$FF_SCRIPT\")\"\nset -u\n{body}"),
                )
                .unwrap();
                // Only the stand-in, Git's tools and Windows' on PATH, so the real ff is
                // never run; this process's environment needn't be a Git Bash one.
                let system = std::env::var("SystemRoot").unwrap();
                let mut command = Command::new(&self.bash);
                command
                    .args(["--noprofile", "--norc"])
                    .arg(&body_file)
                    .current_dir(self.dir.path())
                    .env(
                        "PATH",
                        format!(
                            r"{};{};{system}\System32",
                            self.path("bin").display(),
                            self.bash.parent().unwrap().display()
                        ),
                    )
                    .env("HOME", self.path("home"))
                    .env("TMPDIR", self.path("tmp"))
                    // Git Bash's own UTF-8 locale, whatever this process has.
                    .env("LANG", "C.UTF-8")
                    .env_remove("LC_ALL")
                    .env_remove("LC_CTYPE")
                    .env("FF_LOG", &log)
                    .env("FF_SCRIPT", self.path("script.sh"))
                    .env("FF_CLIP", self.path("clip"))
                    .stdin(std::process::Stdio::null());
                for name in [
                    "FF_RESULT_FILE",
                    "PICK",
                    "CODE",
                    "BASH_ENV",
                    "ENV",
                    "CDPATH",
                ] {
                    command.env_remove(name);
                }
                for (name, value) in envs {
                    command.env(name, value);
                }
                let out = command.output().unwrap();
                let stdout = String::from_utf8(out.stdout).unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(out.status.success(), "{stdout}{stderr}");
                assert_eq!(stderr, "", "{stdout}");
                // The result files, made in $TMPDIR, are all gone.
                let left: Vec<_> = std::fs::read_dir(self.path("tmp")).unwrap().collect();
                assert!(left.is_empty(), "{left:?}");
                Run {
                    stdout,
                    log: std::fs::read_to_string(&log)
                        .unwrap_or_default()
                        .lines()
                        .map(|line| line.trim_end().to_string())
                        .collect(),
                }
            }
        }

        /// A file holding `text` as UTF-8 for the stand-in to hand back as the result.
        pub fn result_file(harness: &Harness, name: &str, text: &str) -> PathBuf {
            let path = harness.path(name);
            std::fs::write(&path, text).unwrap();
            path
        }
    }

    /// Quitting without a choice fails and stays put, so `ff && nvim .` stops; a chosen
    /// folder, given as a Windows path with backslashes, a space, quotes, `$`, a backtick
    /// and non-ASCII in it, becomes the current folder; the result file reaches the
    /// Windows program as a Windows path.
    #[cfg(windows)]
    #[test]
    fn git_bash_function_fails_on_cancel_and_cds_on_a_folder() {
        let Some(harness) = git_bash::Harness::new() else {
            return;
        };
        let plain = harness.path("dest");
        let odd = harness.path("it's [1] $HOME `n \u{e9}\u{4e2d}");
        std::fs::create_dir(&plain).unwrap();
        std::fs::create_dir(&odd).unwrap();
        // ff hands back canonical paths; CI temp folders have short RUNNER~1 names.
        let plain = crate::utils::paths::canonicalize(&plain).unwrap();
        let odd = crate::utils::paths::canonicalize(&odd).unwrap();
        let start = crate::utils::paths::canonicalize(harness.dir.path()).unwrap();
        let pick_plain = git_bash::result_file(&harness, "pick_plain", plain.to_str().unwrap());
        let pick_odd = git_bash::result_file(&harness, "pick_odd", odd.to_str().unwrap());

        let body = r#"cd "$START"
ff && echo ran; echo "cancel=$? $(cygpath -w "$PWD")"
CODE=3 ff; echo "failed=$? $(cygpath -w "$PWD")"
PICK="$PICK_PLAIN" ff; echo "pick=$? $(cygpath -w "$PWD")"
PICK="$PICK_ODD" ff; echo "odd=$? $(cygpath -w "$PWD")"
"#;
        let run = harness.run(
            body,
            &[
                ("START", &start),
                ("PICK_PLAIN", &pick_plain),
                ("PICK_ODD", &pick_odd),
            ],
        );
        assert_eq!(
            run.stdout.lines().collect::<Vec<_>>(),
            [
                format!("cancel=1 {}", start.display()),
                format!("failed=3 {}", start.display()),
                format!("pick=0 {}", plain.display()),
                format!("odd=0 {}", odd.display()),
            ]
        );
        let log = &run.log;
        assert_eq!(log.len(), 6, "{log:?}");
        for line in &log[..2] {
            assert!(line.starts_with("<--print-path> /"), "{log:?}");
        }
        // Each pick: bash's result file, then the same file as the Windows program saw it.
        for pair in log[2..].chunks(2) {
            let posix = pair[0].strip_prefix("<--print-path> ").unwrap();
            let native = pair[1].strip_prefix("native ").unwrap();
            assert!(posix.starts_with('/'), "{log:?}");
            assert!(native.chars().nth(1) == Some(':'), "{log:?}");
            assert_eq!(
                posix.rsplit('/').next(),
                native.rsplit(['/', '\\']).next(),
                "{log:?}"
            );
        }
    }

    /// Arguments reach ff after --print-path as they were typed; commands that don't open
    /// ff (matched case-sensitively) run without --print-path or a result file.
    #[cfg(windows)]
    #[test]
    fn git_bash_function_passes_arguments_and_commands_through() {
        let Some(harness) = git_bash::Harness::new() else {
            return;
        };
        let body = r#"ff -s 'C:\My Files' -e nvim --layout miller
ff -v
ff Init
ff x setup
ff init bash
ff --version
ff -V
ff setup
ff help
ff -s x --help
ff -h
ff --reset-config
"#;
        let run = harness.run(body, &[]);
        assert_eq!(run.stdout, "");
        let opened = [
            r"<--print-path><-s><C:\My Files><-e><nvim><--layout><miller>",
            "<--print-path><-v>",
            "<--print-path><Init>",
            "<--print-path><x><setup>",
        ];
        let direct = [
            "<init><bash>",
            "<--version>",
            "<-V>",
            "<setup>",
            "<help>",
            "<-s><x><--help>",
            "<-h>",
            "<--reset-config>",
        ];
        let log = &run.log;
        assert_eq!(log.len(), opened.len() + direct.len(), "{log:?}");
        for (line, args) in log.iter().zip(opened) {
            let file = line.strip_prefix(&format!("{args} ")).unwrap_or("none");
            assert!(file.starts_with('/'), "{line}");
        }
        let direct: Vec<String> = direct.iter().map(|args| format!("{args} none")).collect();
        assert_eq!(log[opened.len()..], direct);
    }

    /// A chosen file is written to the clipboard device (here a stand-in file, never the
    /// real clipboard) with "Path copied"; when the device can't be opened, only the path
    /// is printed, without bash's error.
    #[cfg(windows)]
    #[test]
    fn git_bash_function_copies_a_chosen_file() {
        let Some(harness) = git_bash::Harness::new() else {
            return;
        };
        let file = harness.path("notes it's [1] \u{e9}.md");
        std::fs::write(&file, "").unwrap();
        let file = crate::utils::paths::canonicalize(&file).unwrap();
        let pick = git_bash::result_file(&harness, "pick", file.to_str().unwrap());
        let no_clipboard = harness.path("missing").join("clip");

        let body = r#"PICK="$PICK_FILE" ff; echo "rc=$?"
FF_CLIP="$NO_CLIPBOARD" PICK="$PICK_FILE" ff; echo "rc=$?"
"#;
        let run = harness.run(
            body,
            &[("PICK_FILE", &pick), ("NO_CLIPBOARD", &no_clipboard)],
        );
        let file = file.display().to_string();
        let copied = format!("Path copied: {file}");
        assert_eq!(
            run.stdout.lines().collect::<Vec<_>>(),
            [copied.as_str(), "rc=0", file.as_str(), "rc=0"]
        );
        assert_eq!(std::fs::read_to_string(harness.path("clip")).unwrap(), file);
    }

    #[test]
    fn cli_start_path_missing_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");

        let err = resolve_start_path(Some(missing.clone()), dir.path().into(), None).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("start path '{}' does not exist", missing.display())
        );
    }

    #[test]
    fn cli_start_path_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "").unwrap();

        let err = resolve_start_path(Some(file.clone()), dir.path().into(), None).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("start path '{}' is not a directory", file.display())
        );
    }

    #[test]
    fn cli_start_path_valid_is_used() {
        let cli_dir = tempfile::tempdir().unwrap();
        let settings_dir = tempfile::tempdir().unwrap();

        let (path, notice) = resolve_start_path(
            Some(cli_dir.path().into()),
            settings_dir.path().into(),
            None,
        )
        .unwrap();

        assert_eq!(path, cli_dir.path());
        assert_eq!(notice, None);
    }

    #[test]
    fn settings_start_path_missing_falls_back_with_notice() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("Desktop");
        let cwd = tempfile::tempdir().unwrap();

        let (path, notice) =
            resolve_start_path(None, missing.clone(), Some(cwd.path().into())).unwrap();

        assert_eq!(path, cwd.path());
        assert_eq!(
            notice.unwrap(),
            format!(
                "Start path '{}' not found — opened {}",
                missing.display(),
                cwd.path().display()
            )
        );
    }

    #[test]
    fn the_index_covers_root_dir_whatever_folder_ff_opens_in() {
        let root = tempfile::tempdir().unwrap();
        let start = tempfile::tempdir().unwrap();
        let opened = tempfile::tempdir().unwrap();
        let settings = Settings {
            root_dir: root.path().to_string_lossy().into_owned(),
            start_path: start.path().to_string_lossy().into_owned(),
            ..Settings::default()
        };
        let canonical =
            |dir: &tempfile::TempDir| crate::utils::paths::canonicalize(dir.path()).unwrap();

        for args in [
            vec!["ff"],
            vec!["ff", opened.path().to_str().unwrap()],
            vec!["ff", "--rebuild-cache", opened.path().to_str().unwrap()],
        ] {
            let cli = CliArgs::try_parse_from(&args).unwrap();
            let config = compute_effective_config(&cli, &settings).unwrap();
            let start_path = if args.len() == 1 {
                canonical(&start)
            } else {
                canonical(&opened)
            };
            assert_eq!(config.start_path, start_path, "{args:?}");
            assert_eq!(config.index_root, canonical(&root), "{args:?}");
            assert_eq!(config.index_notice, None, "{args:?}");
        }
    }

    #[test]
    fn root_dir_that_is_not_a_folder_falls_back_to_the_start_path_with_notice() {
        let dir = tempfile::tempdir().unwrap();
        let start = dir.path().join("start");
        std::fs::create_dir(&start).unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "").unwrap();
        let missing = dir.path().join("missing");

        for (root_dir, reason) in [(&missing, "not found"), (&file, "is not a directory")] {
            let (root, notice) = resolve_index_root(root_dir.to_str().unwrap(), &start);
            assert_eq!(root, start);
            assert_eq!(
                notice.unwrap(),
                format!(
                    "root_dir '{}' {reason} — global search covers {}",
                    crate::utils::paths::canonicalize(root_dir)
                        .unwrap_or(root_dir.clone())
                        .display(),
                    start.display()
                )
            );
        }
        // `~` is the home folder, as for the start path.
        let (root, notice) = resolve_index_root("~", &start);
        assert_eq!(
            (root, notice),
            (
                crate::utils::paths::canonicalize(dirs::home_dir().unwrap()).unwrap(),
                None
            )
        );
    }

    #[test]
    fn settings_start_path_valid_is_used_without_notice() {
        let settings_dir = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();

        let (path, notice) =
            resolve_start_path(None, settings_dir.path().into(), Some(cwd.path().into())).unwrap();

        assert_eq!(path, settings_dir.path());
        assert_eq!(notice, None);
    }
}
