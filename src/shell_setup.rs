//! Setting up the shell integration for the user: finding the shell's config file,
//! adding the `ff init` line to it, the question at first launch and `ff setup`.

use std::{
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

use crate::utils::format::replace_home_with_tilde;

/// A shell `ff init` supports, with the config file that loads the integration.
#[derive(Debug, PartialEq)]
pub struct ShellConfig {
    pub name: &'static str,
    pub rc: PathBuf,
}

/// `ShellConfig::name` for both PowerShell editions; their profiles differ.
#[cfg(windows)]
const POWERSHELL: &str = "powershell";

/// The line above the `ff init` line in the config file.
const INTEGRATION_COMMENT: &str =
    "# ff shell integration: Enter in ff takes your shell to the folder you pick";

impl ShellConfig {
    /// From `$SHELL`'s file name; `None` for shells `ff init` doesn't support. macOS
    /// terminals start bash as a login shell, which reads `~/.bash_profile`, not `~/.bashrc`.
    pub fn detect(
        shell: Option<&str>,
        home: &Path,
        zdotdir: Option<&str>,
        macos: bool,
    ) -> Option<Self> {
        match Path::new(shell?).file_name()?.to_str()? {
            "zsh" => {
                let dir = zdotdir.filter(|dir| !dir.is_empty()).map(Path::new);
                Some(Self {
                    name: "zsh",
                    rc: dir.unwrap_or(home).join(".zshrc"),
                })
            }
            "bash" => Some(Self {
                name: "bash",
                rc: home.join(if macos { ".bash_profile" } else { ".bashrc" }),
            }),
            _ => None,
        }
    }

    /// PowerShell when `parent` (ff's parent process's executable) is one, with its
    /// "current user, current host" profile under `documents`, the file `$PROFILE` names.
    #[cfg(windows)]
    pub fn detect_powershell(parent: &Path, documents: &Path) -> Option<Self> {
        Some(Self {
            name: POWERSHELL,
            rc: documents
                .join(powershell_folder(parent)?)
                .join("Microsoft.PowerShell_profile.ps1"),
        })
    }

    /// Git Bash when `$SHELL` is bash (a Windows program sees
    /// `C:\Program Files\Git\bin\bash.exe`). Git Bash starts bash as a login shell, and
    /// the `~/.bash_profile` Git creates loads `~/.bashrc`. bash finds it in `$HOME`,
    /// which can differ from the profile folder `home`, so `home_var` (`HOME`) comes first.
    #[cfg(windows)]
    fn detect_git_bash(shell: Option<&str>, home_var: Option<&Path>, home: &Path) -> Option<Self> {
        let name = Path::new(shell?)
            .file_name()?
            .to_str()?
            .to_ascii_lowercase();
        if name != "bash" && name != "bash.exe" {
            return None;
        }
        let home = home_var
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(home);
        Some(Self {
            name: "bash",
            rc: home.join(".bashrc"),
        })
    }

    /// PowerShell from ff's parent process first: a PowerShell started from Git Bash
    /// inherits `SHELL`. Otherwise Git Bash from `$SHELL`; no other shell on Windows.
    #[cfg(windows)]
    fn detect_on_windows(
        parent: Option<&Path>,
        documents: Option<&Path>,
        shell: Option<&str>,
        home_var: Option<&Path>,
        home: &Path,
    ) -> Option<Self> {
        parent
            .zip(documents)
            .and_then(|(parent, documents)| Self::detect_powershell(parent, documents))
            .or_else(|| Self::detect_git_bash(shell, home_var, home))
    }

    /// The user's shell, from this process's environment.
    #[cfg(not(windows))]
    pub fn current() -> Option<Self> {
        let home = dirs::home_dir()?;
        let shell = std::env::var("SHELL").ok();
        let zdotdir = std::env::var("ZDOTDIR").ok();
        Self::detect(
            shell.as_deref(),
            &home,
            zdotdir.as_deref(),
            cfg!(target_os = "macos"),
        )
    }

    /// The user's shell, from ff's parent process and this process's environment.
    #[cfg(windows)]
    pub fn current() -> Option<Self> {
        let home = dirs::home_dir()?;
        let shell = std::env::var("SHELL").ok();
        let home_var = std::env::var_os("HOME").map(PathBuf::from);
        Self::detect_on_windows(
            parent_process_exe().as_deref(),
            dirs::document_dir().as_deref(),
            shell.as_deref(),
            home_var.as_deref(),
            &home,
        )
    }

    #[cfg(windows)]
    fn is_powershell(&self) -> bool {
        self.name == POWERSHELL
    }

    /// Git Bash: the only bash ff detects on Windows.
    #[cfg(windows)]
    fn is_git_bash(&self) -> bool {
        self.name == "bash"
    }

    pub fn init_line(&self) -> String {
        #[cfg(windows)]
        if self.is_powershell() {
            return "Invoke-Expression (& ff init powershell | Out-String)".to_string();
        }
        format!("eval \"$(ff init {})\"", self.name)
    }

    /// The config file as shown to the user, with `~` for home.
    pub fn rc_shown(&self) -> String {
        // Git Bash's is `$HOME/.bashrc` by construction, and a path with backslashes
        // can't be typed after `source` there, so this also makes `source ~/.bashrc`.
        #[cfg(windows)]
        if self.is_git_bash() {
            return "~/.bashrc".to_string();
        }
        replace_home_with_tilde(&self.rc.to_string_lossy())
    }

    /// The command that loads the config file in the running shell.
    pub fn source_command(&self) -> String {
        // The running PowerShell's own profile, whatever its path.
        #[cfg(windows)]
        if self.is_powershell() {
            return ". $PROFILE".to_string();
        }
        let shown = self.rc_shown();
        if shown.contains(' ') {
            format!("source \"{}\"", self.rc.display())
        } else {
            format!("source {shown}")
        }
    }

    /// The config file's text; bytes that aren't UTF-8 don't hide the `ff init` line.
    fn read_rc(&self) -> Option<String> {
        let bytes = fs::read(&self.rc).ok()?;
        #[cfg(windows)]
        if self.is_powershell() {
            return Some(decode(&bytes).0);
        }
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Whether the config file already runs `ff init` (an unreadable file counts as no).
    pub fn has_integration(&self) -> bool {
        self.read_rc().is_some_and(|text| runs_ff_init(&text))
    }

    /// Append the `ff init` line unless it's already there; true when it was added.
    pub fn add_integration(&self) -> io::Result<bool> {
        #[cfg(windows)]
        if self.is_powershell() {
            return self.add_powershell_integration();
        }
        let text = self.read_rc().unwrap_or_default();
        if runs_ff_init(&text) {
            return Ok(false);
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.rc)?;
        // A blank line separates it from what's already there.
        let gap = match text.chars().last() {
            None => "",
            Some('\n') => "\n",
            Some(_) => "\n\n",
        };
        // LF on Windows too: bash would take a CR as part of the command.
        write!(file, "{gap}{INTEGRATION_COMMENT}\n{}\n", self.init_line())?;
        Ok(true)
    }

    /// The PowerShell profile's folder often doesn't exist yet, and Windows PowerShell
    /// writes UTF-16 files, so the lines go in the file's own encoding and line endings.
    #[cfg(windows)]
    fn add_powershell_integration(&self) -> io::Result<bool> {
        let bytes = match fs::read(&self.rc) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let (text, encoding) = decode(&bytes);
        if runs_ff_init(&text) {
            return Ok(false);
        }
        let newline = if text.contains('\n') && !text.contains("\r\n") {
            "\n"
        } else {
            "\r\n"
        };
        // A blank line separates it from what's already there.
        let gap = match text.chars().last() {
            None => String::new(),
            Some('\n') => newline.to_string(),
            Some(_) => newline.repeat(2),
        };
        let added = format!(
            "{gap}{INTEGRATION_COMMENT}{newline}{}{newline}",
            self.init_line()
        );
        if let Some(dir) = self.rc.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.rc)?
            .write_all(&encode(&added, encoding))?;
        Ok(true)
    }

    /// What to do after the line was added: the running shell read its config before.
    fn reload_message(&self) -> String {
        format!(
            "Added the ff shell integration to {}.\n\
             This terminal started before that line existed, so load it first:\n  \
             {}   (or open a new terminal), then run ff.",
            self.rc_shown(),
            self.source_command()
        )
    }

    /// After the line was added to a profile the execution policy `policy` blocks.
    fn added_but_blocked_message(&self, policy: &str) -> String {
        format!(
            "Added the ff shell integration to {}.\n\
             PowerShell won't load it until scripts are allowed for your account \
             (execution policy: {policy}). Allow them with:\n  \
             {ALLOW_SCRIPTS}\nthen open a new PowerShell window and run ff.",
            self.rc_shown()
        )
    }
}

/// The profile folder under Documents for a PowerShell executable; `None` for others.
#[cfg(windows)]
fn powershell_folder(exe: &Path) -> Option<&'static str> {
    match exe.file_name()?.to_str()?.to_ascii_lowercase().as_str() {
        "powershell.exe" => Some("WindowsPowerShell"),
        "pwsh.exe" => Some("PowerShell"),
        _ => None,
    }
}

/// The executable of the process that started ff (only the direct parent).
#[cfg(windows)]
pub fn parent_process_exe() -> Option<PathBuf> {
    process_exe(parent_process_id()?)
}

/// Closes a Win32 handle when dropped.
#[cfg(windows)]
struct OwnedHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful call and is closed only here.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// ff's parent process id, from its entry in a snapshot of the running processes.
#[cfg(windows)]
fn parent_process_id() -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: no pointers are passed; the result is checked before use.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = OwnedHandle(snapshot);
    let own = std::process::id();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot is open and `entry` is a writable PROCESSENTRY32W with
    // dwSize set, as both calls require.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID == own {
            return Some(entry.th32ParentProcessID);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    None
}

/// The full path of process `pid`'s executable; `None` when it's gone or not ours to see.
#[cfg(windows)]
fn process_exe(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: no pointers are passed; the result is checked before use.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let process = OwnedHandle(process);
    // Long paths can exceed MAX_PATH; this is the longest Windows allows.
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    // SAFETY: the process handle is open, and `buffer` has `len` writable u16s.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return None;
    }
    buffer.truncate(len as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

/// A PowerShell profile's encoding, from its byte-order mark.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq)]
enum Encoding {
    /// UTF-8, with or without a mark, or anything else without one.
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// A profile's text, without its byte-order mark, and the encoding to append in.
#[cfg(windows)]
fn decode(bytes: &[u8]) -> (String, Encoding) {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| -> String {
        char::decode_utf16(rest.as_chunks::<2>().0.iter().map(|&pair| unit(pair)))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => (utf16(rest, u16::from_le_bytes), Encoding::Utf16Le),
        [0xFE, 0xFF, rest @ ..] => (utf16(rest, u16::from_be_bytes), Encoding::Utf16Be),
        [0xEF, 0xBB, 0xBF, rest @ ..] => {
            (String::from_utf8_lossy(rest).into_owned(), Encoding::Utf8)
        }
        _ => (String::from_utf8_lossy(bytes).into_owned(), Encoding::Utf8),
    }
}

/// `text` as bytes to append to a file in `encoding` (no mark: the file has one).
#[cfg(windows)]
fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        Encoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
    }
}

/// The command ff shows for an execution policy that blocks profiles; ff never runs it.
const ALLOW_SCRIPTS: &str = "Set-ExecutionPolicy -Scope CurrentUser RemoteSigned";

/// The values `Get-ExecutionPolicy` prints.
#[cfg(windows)]
const EXECUTION_POLICIES: [&str; 7] = [
    "Restricted",
    "AllSigned",
    "RemoteSigned",
    "Unrestricted",
    "Bypass",
    "Undefined",
    "Default",
];

/// Whether PowerShell refuses to load profile files under `policy`.
#[cfg(windows)]
fn blocks_profiles(policy: &str) -> bool {
    matches!(policy, "Restricted" | "AllSigned")
}

/// The policy in `Get-ExecutionPolicy`'s output; `None` for anything but one known value.
#[cfg(windows)]
fn parse_execution_policy(stdout: &[u8]) -> Option<&'static str> {
    let word = std::str::from_utf8(stdout)
        .ok()?
        .trim_start_matches('\u{feff}')
        .trim();
    EXECUTION_POLICIES
        .into_iter()
        .find(|policy| policy.eq_ignore_ascii_case(word))
}

/// How long the execution policy query may take before ff gives up on it.
#[cfg(windows)]
const POLICY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Ask the PowerShell at `exe` for its effective execution policy. A process-scope
/// policy reaches it through `PSExecutionPolicyPreference`; `envs` adds variables for
/// it alone. `None` when it fails, prints something else or takes longer than `timeout`.
///
/// It starts without `PSModulePath`, so it works out its own. The two editions keep
/// different folders there, and Windows PowerShell given PowerShell 7's (it is inherited,
/// e.g. by a terminal opened from PowerShell 7) can't load the module the query needs.
#[cfg(windows)]
fn query_execution_policy(
    exe: &Path,
    envs: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Option<&'static str> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-ExecutionPolicy",
        ])
        .envs(envs.iter().copied())
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on the side so a full pipe can't stall the child while ff waits for it.
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let out = reader.join().ok()?;
    if succeeded {
        parse_execution_policy(&out)
    } else {
        None
    }
}

/// The execution policy that keeps the running PowerShell from loading `shell`'s
/// profile, if any. Starts a PowerShell, so only for the question and `ff setup`.
#[cfg(windows)]
fn blocking_policy(shell: &ShellConfig) -> Option<&'static str> {
    if !shell.is_powershell() {
        return None;
    }
    let exe = parent_process_exe().filter(|exe| powershell_folder(exe).is_some())?;
    query_execution_policy(&exe, &[], POLICY_TIMEOUT).filter(|policy| blocks_profiles(policy))
}

/// Only PowerShell has an execution policy.
#[cfg(not(windows))]
fn blocking_policy(_shell: &ShellConfig) -> Option<&'static str> {
    None
}

/// Whether a config file's text runs `ff init` for a supported shell outside a comment.
fn runs_ff_init(text: &str) -> bool {
    text.lines().any(|line| {
        let code = line.split('#').next().unwrap_or_default();
        FF_INIT_CALLS.iter().any(|call| {
            code.match_indices(call).any(|(at, _)| {
                // `ff` is a command of its own, not the end of a longer word.
                !code[..at]
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_alphanumeric() || "_-.".contains(c))
            })
        })
    })
}

/// The `ff init` calls `runs_ff_init` looks for.
#[cfg(not(windows))]
const FF_INIT_CALLS: [&str; 2] = ["ff init zsh", "ff init bash"];
#[cfg(windows)]
const FF_INIT_CALLS: [&str; 5] = [
    "ff init zsh",
    "ff init bash",
    "ff.exe init bash",
    "ff init powershell",
    "ff.exe init powershell",
];

/// An empty answer, `y` or `yes` (any case) accepts.
fn accepts(answer: &str) -> bool {
    matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

/// Records that the user declined, so ff doesn't ask at every launch.
fn declined_marker() -> Option<PathBuf> {
    crate::config::get_config_dir()
        .ok()
        .map(|dir| dir.join("shell_setup_declined"))
}

/// Before the app opens, offer to add the shell integration when ff was started
/// without it. True when ff should exit: the line was added and the shell must load it.
///
/// Asks only in a terminal, for a shell ff can set up, with no editor set (Enter opens
/// files then), when the config file doesn't run `ff init` yet and the user hasn't declined.
pub fn offer_on_launch(print_path: bool, editor_set: bool) -> bool {
    if print_path || editor_set || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return false;
    }
    let (Some(shell), Some(marker)) = (ShellConfig::current(), declined_marker()) else {
        return false;
    };
    if marker.exists() || shell.has_integration() {
        return false;
    }
    let blocked = blocking_policy(&shell);
    ask_with_policy(
        &shell,
        blocked,
        &mut io::stdin().lock(),
        &mut io::stdout(),
        &marker,
    )
    .unwrap_or(false)
}

/// The question, for a shell that loads its config file.
#[cfg(test)]
fn ask(
    shell: &ShellConfig,
    input: &mut impl BufRead,
    output: &mut impl Write,
    marker: &Path,
) -> io::Result<bool> {
    ask_with_policy(shell, None, input, output, marker)
}

/// The question itself. Yes adds the line and returns true; no writes `marker`;
/// end of input (Ctrl-D) changes nothing, so ff asks again next time. `blocked` is the
/// execution policy that keeps PowerShell from loading the profile, said up front.
fn ask_with_policy(
    shell: &ShellConfig,
    blocked: Option<&str>,
    input: &mut impl BufRead,
    output: &mut impl Write,
    marker: &Path,
) -> io::Result<bool> {
    write!(
        output,
        "ff can take your shell into the folder you pick. That needs one line in {}:\n  {}\n",
        shell.rc_shown(),
        shell.init_line()
    )?;
    if let Some(policy) = blocked {
        writeln!(
            output,
            "PowerShell on this computer doesn't run profile files yet (execution policy: \
             {policy}); ff will show the command that allows it."
        )?;
    }
    write!(output, "Add it now? [Y/n] ")?;
    output.flush()?;
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        writeln!(output)?;
        return Ok(false);
    }
    if !accepts(&answer) {
        if let Some(dir) = marker.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(marker, "")?;
        writeln!(output, "Skipped. Run \"ff setup\" any time.")?;
        return Ok(false);
    }
    match shell.add_integration() {
        Ok(_) => {
            let message = match blocked {
                Some(policy) => shell.added_but_blocked_message(policy),
                None => shell.reload_message(),
            };
            writeln!(output, "{message}")?;
            Ok(true)
        }
        Err(error) => {
            writeln!(
                output,
                "ff: could not write {}: {error}\nAdd this line to it yourself:  {}",
                shell.rc_shown(),
                shell.init_line()
            )?;
            Ok(false)
        }
    }
}

/// `ff setup` for a shell this system's ff can't set up.
#[cfg(not(windows))]
const NO_SHELL_MESSAGE: &str =
    "ff: setup supports zsh and bash. In zsh or bash, add one of these to its config:\n  \
     eval \"$(ff init zsh)\"    # ~/.zshrc\n  \
     eval \"$(ff init bash)\"   # ~/.bashrc";
#[cfg(windows)]
const NO_SHELL_MESSAGE: &str =
    "ff: setup supports PowerShell and Git Bash. Run \"ff setup\" from one of them, or add \
     the line to its config yourself:\n  \
     Invoke-Expression (& ff init powershell | Out-String)   # PowerShell: $PROFILE\n  \
     eval \"$(ff init bash)\"   # Git Bash: ~/.bashrc";

/// `ff setup`: add the shell integration without asking. Returns the exit code.
pub fn run_setup() -> i32 {
    let shell = ShellConfig::current();
    let blocked = shell.as_ref().and_then(blocking_policy);
    let (code, message) = setup(shell.as_ref(), blocked);
    if code == 0 {
        println!("{message}");
    } else {
        eprintln!("{message}");
    }
    code
}

/// What `ff setup` does for `shell`: the exit code and the message, for stdout on 0
/// and stderr otherwise. `blocked` as for the question.
fn setup(shell: Option<&ShellConfig>, blocked: Option<&str>) -> (i32, String) {
    let Some(shell) = shell else {
        return (1, NO_SHELL_MESSAGE.to_string());
    };
    match (shell.add_integration(), blocked) {
        (Ok(true), None) => (0, shell.reload_message()),
        (Ok(true), Some(policy)) => (0, shell.added_but_blocked_message(policy)),
        (Ok(false), None) => (
            0,
            format!(
                "{} already has the ff shell integration. If Enter doesn't take you to the \
                 folder, run: {}   (or open a new terminal)",
                shell.rc_shown(),
                shell.source_command()
            ),
        ),
        (Ok(false), Some(policy)) => (
            0,
            format!(
                "{} already has the ff shell integration, but PowerShell isn't loading it \
                 (execution policy: {policy}). Allow scripts for your account with:\n  \
                 {ALLOW_SCRIPTS}\nthen open a new PowerShell window and run ff.",
                shell.rc_shown()
            ),
        ),
        (Err(error), _) => (
            1,
            format!(
                "ff: could not write {}: {error}\nAdd this line to it yourself:  {}",
                shell.rc_shown(),
                shell.init_line()
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zsh_in(dir: &Path) -> ShellConfig {
        ShellConfig {
            name: "zsh",
            rc: dir.join(".zshrc"),
        }
    }

    #[test]
    fn detect_picks_the_config_file_for_zsh_and_bash_only() {
        let home = Path::new("/home/u");
        let rc = |shell, zdotdir, macos| {
            ShellConfig::detect(Some(shell), home, zdotdir, macos).map(|config| config.rc)
        };
        assert_eq!(rc("/bin/zsh", None, true), Some(home.join(".zshrc")));
        assert_eq!(
            rc("/bin/zsh", Some("/home/u/.config/zsh"), false),
            Some(home.join(".config/zsh/.zshrc"))
        );
        assert_eq!(rc("zsh", Some(""), false), Some(home.join(".zshrc")));
        assert_eq!(rc("/usr/bin/bash", None, false), Some(home.join(".bashrc")));
        assert_eq!(
            rc("/opt/homebrew/bin/bash", None, true),
            Some(home.join(".bash_profile"))
        );
        assert_eq!(rc("/usr/bin/fish", None, true), None);
        assert_eq!(ShellConfig::detect(None, home, None, true), None);
    }

    #[test]
    fn runs_ff_init_ignores_commented_lines() {
        assert!(runs_ff_init("export A=1\n  eval \"$(ff init zsh)\"\n"));
        assert!(runs_ff_init("eval \"$(/opt/homebrew/bin/ff init bash)\""));
        for not_it in [
            "# eval \"$(ff init zsh)\"",
            "export A=1 # ff init zsh later",
            "alias gdi=\"git diff init\"",
            "eval \"$(tiff init zsh)\"",
            "",
        ] {
            assert!(!runs_ff_init(not_it), "{not_it:?}");
        }
    }

    #[test]
    fn add_integration_appends_once_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let shell = zsh_in(dir.path());
        fs::write(&shell.rc, "export A=1").unwrap();

        assert!(shell.add_integration().unwrap());
        assert!(!shell.add_integration().unwrap());

        let text = fs::read_to_string(&shell.rc).unwrap();
        assert!(
            text.starts_with("export A=1\n\n# ff shell integration"),
            "{text:?}"
        );
        assert_eq!(text.matches("ff init zsh").count(), 1);
        assert!(shell.has_integration());
    }

    #[test]
    fn add_integration_sees_the_line_in_a_file_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let shell = zsh_in(dir.path());
        fs::write(&shell.rc, b"export N=caf\xe9\neval \"$(ff init zsh)\"\n").unwrap();

        assert!(shell.has_integration());
        assert!(!shell.add_integration().unwrap());
    }

    #[test]
    fn source_command_quotes_paths_with_spaces() {
        let shell = ShellConfig {
            name: "zsh",
            rc: PathBuf::from("/Volumes/My Disk/.zshrc"),
        };
        assert_eq!(shell.source_command(), "source \"/Volumes/My Disk/.zshrc\"");
    }

    #[test]
    fn add_integration_creates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let shell = zsh_in(dir.path());
        assert!(!shell.has_integration());
        assert!(shell.add_integration().unwrap());
        let text = fs::read_to_string(&shell.rc).unwrap();
        assert!(text.starts_with("# ff shell integration"), "{text:?}");
        assert!(shell.has_integration());
    }

    #[test]
    fn accepts_enter_and_yes_only() {
        for yes in ["\n", "y\n", "Y", " yes \n"] {
            assert!(accepts(yes), "{yes:?}");
        }
        for no in ["n\n", "no", "nope", "q"] {
            assert!(!accepts(no), "{no:?}");
        }
    }

    #[test]
    fn ask_adds_the_line_on_yes_and_remembers_no() {
        let dir = tempfile::tempdir().unwrap();
        let shell = zsh_in(dir.path());
        let marker = dir.path().join("config").join("shell_setup_declined");
        let mut out = Vec::new();

        // End of input: nothing changes.
        assert!(!ask(&shell, &mut "".as_bytes(), &mut out, &marker).unwrap());
        assert!(!marker.exists() && !shell.rc.exists());

        assert!(!ask(&shell, &mut "n\n".as_bytes(), &mut out, &marker).unwrap());
        assert!(marker.exists() && !shell.rc.exists());

        assert!(ask(&shell, &mut "\n".as_bytes(), &mut out, &marker).unwrap());
        assert!(shell.has_integration());

        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Add it now? [Y/n]"));
        assert!(out.contains("Skipped. Run \"ff setup\" any time."));
        assert!(out.contains("This terminal started before that line existed"));
    }

    #[test]
    fn setup_adds_the_line_then_says_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let shell = zsh_in(dir.path());

        let (code, message) = setup(Some(&shell), None);
        assert_eq!(code, 0);
        assert!(message.starts_with("Added the ff shell integration to "));
        assert!(message.contains("This terminal started before that line existed"));

        let (code, message) = setup(Some(&shell), None);
        assert_eq!(code, 0);
        assert!(message.contains(" already has the ff shell integration. If Enter"));

        let (code, message) = setup(None, None);
        assert_eq!(code, 1);
        assert_eq!(message, NO_SHELL_MESSAGE);
    }

    /// PowerShell only exists for ff on Windows.
    #[cfg(windows)]
    mod powershell {
        use super::*;

        const LINE: &str = "Invoke-Expression (& ff init powershell | Out-String)";
        const COMMENT: &str = INTEGRATION_COMMENT;

        fn powershell_in(dir: &Path) -> ShellConfig {
            ShellConfig {
                name: POWERSHELL,
                rc: dir
                    .join("WindowsPowerShell")
                    .join("Microsoft.PowerShell_profile.ps1"),
            }
        }

        fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
            let mut bytes = if little_endian {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in text.encode_utf16() {
                bytes.extend(if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            bytes
        }

        #[test]
        fn detect_powershell_from_the_parent_executable() {
            let documents = Path::new(r"C:\Users\u\OneDrive\Documents");
            let rc = |parent: &str| {
                ShellConfig::detect_powershell(Path::new(parent), documents).map(|config| {
                    assert_eq!(config.name, POWERSHELL);
                    config.rc
                })
            };
            let windows_powershell =
                documents.join(r"WindowsPowerShell\Microsoft.PowerShell_profile.ps1");
            let powershell_7 = documents.join(r"PowerShell\Microsoft.PowerShell_profile.ps1");
            assert_eq!(
                rc(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
                Some(windows_powershell.clone())
            );
            assert_eq!(
                rc(r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\PowerShell.EXE"),
                Some(windows_powershell)
            );
            assert_eq!(
                rc(r"C:\Program Files\PowerShell\7\pwsh.exe"),
                Some(powershell_7.clone())
            );
            assert_eq!(
                rc(r"C:\Program Files\PowerShell\7\PWSH.exe"),
                Some(powershell_7)
            );
            for other in [
                r"C:\Windows\System32\cmd.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
                r"C:\tools\powershell.exe.bak",
                r"C:\tools\pwsh",
                r"C:\Users\u\.cargo\bin\cargo.exe",
            ] {
                assert_eq!(rc(other), None, "{other}");
            }
        }

        #[test]
        fn powershell_parent_wins_over_shell_and_others_fall_back_to_it() {
            let home = Path::new(r"C:\Users\u");
            let documents = Path::new(r"C:\Users\u\Documents");
            let pwsh = Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe");
            let cargo = Path::new(r"C:\Users\u\.cargo\bin\cargo.exe");
            let git_bash = r"C:\Program Files\Git\bin\bash.exe";
            let detect = |parent, documents, shell| {
                ShellConfig::detect_on_windows(parent, documents, shell, None, home)
            };

            let found = detect(Some(pwsh), Some(documents), Some(git_bash)).unwrap();
            assert_eq!(found.name, POWERSHELL);
            assert_eq!(
                found.rc,
                documents.join(r"PowerShell\Microsoft.PowerShell_profile.ps1")
            );

            // Not PowerShell, or no Documents folder: Git Bash from $SHELL.
            let bash = detect(Some(cargo), Some(documents), Some(git_bash)).unwrap();
            assert_eq!((bash.name, bash.rc), ("bash", home.join(".bashrc")));
            let bash = detect(Some(pwsh), None, Some("/usr/bin/bash")).unwrap();
            assert_eq!(bash.name, "bash");
            // No other shell on Windows.
            assert_eq!(detect(None, Some(documents), Some("zsh")), None);
            assert_eq!(detect(Some(cargo), Some(documents), None), None);
        }

        #[test]
        fn powershell_line_reload_command_and_shown_path() {
            let home = dirs::home_dir().unwrap();
            let shell = ShellConfig {
                name: POWERSHELL,
                rc: home.join(r"My Documents\WindowsPowerShell\Microsoft.PowerShell_profile.ps1"),
            };
            assert_eq!(shell.init_line(), LINE);
            assert_eq!(shell.source_command(), ". $PROFILE");
            assert_eq!(
                shell.rc_shown(),
                r"~\My Documents\WindowsPowerShell\Microsoft.PowerShell_profile.ps1"
            );
        }

        #[test]
        fn runs_ff_init_sees_the_powershell_line() {
            for it in [
                LINE,
                "Invoke-Expression (& ff.exe init powershell | Out-String)",
                r"Invoke-Expression (& C:\tools\ff.exe init powershell | Out-String)",
                "  Invoke-Expression (& ff init powershell | Out-String)  # ff",
            ] {
                assert!(runs_ff_init(it), "{it:?}");
            }
            for not_it in [
                "# Invoke-Expression (& ff init powershell | Out-String)",
                "Write-Host hi # ff init powershell",
                "Invoke-Expression (& tiff init powershell | Out-String)",
                "Invoke-Expression (& my-ff.exe init powershell | Out-String)",
            ] {
                assert!(!runs_ff_init(not_it), "{not_it:?}");
            }
        }

        #[test]
        fn add_integration_creates_the_profile_and_its_folder() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            assert!(!shell.has_integration());

            assert!(shell.add_integration().unwrap());
            assert!(!shell.add_integration().unwrap());

            assert_eq!(
                fs::read(&shell.rc).unwrap(),
                format!("{COMMENT}\r\n{LINE}\r\n").as_bytes()
            );
            assert!(shell.has_integration());
        }

        #[test]
        fn add_integration_keeps_utf8_profiles_line_endings() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            fs::create_dir_all(shell.rc.parent().unwrap()).unwrap();
            for (before, after) in [
                // CRLF, and no newline at the end.
                (
                    "Set-Alias g git\r\nImport-Module posh-git".to_string(),
                    format!(
                        "Set-Alias g git\r\nImport-Module posh-git\r\n\r\n{COMMENT}\r\n{LINE}\r\n"
                    ),
                ),
                // Bare LF, with a newline at the end.
                (
                    "Set-Alias g git\nImport-Module posh-git\n".to_string(),
                    format!("Set-Alias g git\nImport-Module posh-git\n\n{COMMENT}\n{LINE}\n"),
                ),
                // A UTF-8 mark, and one line without a newline.
                (
                    "\u{feff}Set-Alias g git".to_string(),
                    format!("\u{feff}Set-Alias g git\r\n\r\n{COMMENT}\r\n{LINE}\r\n"),
                ),
            ] {
                fs::write(&shell.rc, &before).unwrap();
                assert!(shell.add_integration().unwrap(), "{before:?}");
                assert!(!shell.add_integration().unwrap(), "{before:?}");
                assert_eq!(fs::read_to_string(&shell.rc).unwrap(), after);
                assert!(shell.has_integration());
            }
        }

        #[test]
        fn add_integration_appends_in_a_utf16_profiles_own_encoding() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            fs::create_dir_all(shell.rc.parent().unwrap()).unwrap();
            let before = "Set-Alias g git\r\n$env:NAME = 'Café ☕'\r\n";
            let after = format!("{before}\r\n{COMMENT}\r\n{LINE}\r\n");
            for little_endian in [true, false] {
                fs::write(&shell.rc, utf16(before, little_endian)).unwrap();
                assert!(!shell.has_integration());

                assert!(shell.add_integration().unwrap());
                assert!(!shell.add_integration().unwrap());

                assert_eq!(fs::read(&shell.rc).unwrap(), utf16(&after, little_endian));
                assert!(shell.has_integration());
            }
        }

        #[test]
        fn has_integration_reads_utf16_profiles() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            fs::create_dir_all(shell.rc.parent().unwrap()).unwrap();
            for little_endian in [true, false] {
                fs::write(&shell.rc, utf16(&format!("{LINE}\r\n"), little_endian)).unwrap();
                assert!(shell.has_integration());
                assert!(!shell.add_integration().unwrap());
            }
        }

        #[test]
        fn restricted_and_all_signed_block_profiles() {
            for blocks in ["Restricted", "AllSigned"] {
                assert!(blocks_profiles(blocks), "{blocks}");
            }
            for allows in [
                "RemoteSigned",
                "Unrestricted",
                "Bypass",
                "Undefined",
                "Default",
            ] {
                assert!(!blocks_profiles(allows), "{allows}");
            }
        }

        #[test]
        fn parse_execution_policy_takes_one_known_word() {
            assert_eq!(
                parse_execution_policy(b"Restricted\r\n"),
                Some("Restricted")
            );
            assert_eq!(
                parse_execution_policy(b"RemoteSigned\n"),
                Some("RemoteSigned")
            );
            assert_eq!(parse_execution_policy(b"  AllSigned  "), Some("AllSigned"));
            assert_eq!(parse_execution_policy(b"bypass\r\n"), Some("Bypass"));
            assert_eq!(
                parse_execution_policy("\u{feff}Unrestricted\r\n".as_bytes()),
                Some("Unrestricted")
            );
            for garbage in [
                &b""[..],
                b"\r\n",
                b"Restricted\r\nRemoteSigned\r\n",
                b"Get-ExecutionPolicy : The term is not recognized",
                b"Restrict",
                b"\xff\xfeR\x00",
            ] {
                assert_eq!(parse_execution_policy(garbage), None, "{garbage:?}");
            }
        }

        #[test]
        fn ask_says_up_front_when_the_policy_blocks_profiles() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            let marker = dir.path().join("config").join("shell_setup_declined");

            let mut out = Vec::new();
            assert!(!ask_with_policy(
                &shell,
                Some("Restricted"),
                &mut "n\n".as_bytes(),
                &mut out,
                &marker
            )
            .unwrap());
            assert!(marker.exists() && !shell.rc.exists());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!(
                    "ff can take your shell into the folder you pick. That needs one line in {}:\n  \
                     {LINE}\n\
                     PowerShell on this computer doesn't run profile files yet (execution \
                     policy: Restricted); ff will show the command that allows it.\n\
                     Add it now? [Y/n] Skipped. Run \"ff setup\" any time.\n",
                    shell.rc_shown()
                )
            );

            let mut out = Vec::new();
            assert!(ask_with_policy(
                &shell,
                Some("AllSigned"),
                &mut "y\n".as_bytes(),
                &mut out,
                &marker
            )
            .unwrap());
            assert!(shell.has_integration());
            let out = String::from_utf8(out).unwrap();
            assert!(
                out.ends_with(&format!(
                    "Add it now? [Y/n] Added the ff shell integration to {}.\n\
                     PowerShell won't load it until scripts are allowed for your account \
                     (execution policy: AllSigned). Allow them with:\n  \
                     Set-ExecutionPolicy -Scope CurrentUser RemoteSigned\n\
                     then open a new PowerShell window and run ff.\n",
                    shell.rc_shown()
                )),
                "{out}"
            );
        }

        #[test]
        fn ask_without_a_blocking_policy_is_the_usual_question() {
            let dir = tempfile::tempdir().unwrap();
            let shell = powershell_in(dir.path());
            let marker = dir.path().join("config").join("shell_setup_declined");

            let mut out = Vec::new();
            assert!(
                ask_with_policy(&shell, None, &mut "\n".as_bytes(), &mut out, &marker).unwrap()
            );
            assert!(shell.has_integration() && !marker.exists());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!(
                    "ff can take your shell into the folder you pick. That needs one line in {0}:\n  \
                     {LINE}\nAdd it now? [Y/n] Added the ff shell integration to {0}.\n\
                     This terminal started before that line existed, so load it first:\n  \
                     . $PROFILE   (or open a new terminal), then run ff.\n",
                    shell.rc_shown()
                )
            );
        }

        #[test]
        fn setup_messages_with_and_without_a_blocking_policy() {
            let dir = tempfile::tempdir().unwrap();
            let shown = powershell_in(dir.path()).rc_shown();

            let shell = powershell_in(dir.path());
            assert_eq!(
                setup(Some(&shell), Some("Restricted")),
                (
                    0,
                    format!(
                        "Added the ff shell integration to {shown}.\n\
                         PowerShell won't load it until scripts are allowed for your account \
                         (execution policy: Restricted). Allow them with:\n  \
                         Set-ExecutionPolicy -Scope CurrentUser RemoteSigned\n\
                         then open a new PowerShell window and run ff."
                    )
                )
            );
            assert_eq!(
                setup(Some(&shell), Some("Restricted")),
                (
                    0,
                    format!(
                        "{shown} already has the ff shell integration, but PowerShell isn't \
                         loading it (execution policy: Restricted). Allow scripts for your \
                         account with:\n  \
                         Set-ExecutionPolicy -Scope CurrentUser RemoteSigned\n\
                         then open a new PowerShell window and run ff."
                    )
                )
            );
            assert_eq!(
                setup(Some(&shell), None),
                (
                    0,
                    format!(
                        "{shown} already has the ff shell integration. If Enter doesn't take \
                         you to the folder, run: . $PROFILE   (or open a new terminal)"
                    )
                )
            );

            fs::remove_file(&shell.rc).unwrap();
            assert_eq!(
                setup(Some(&shell), None),
                (
                    0,
                    format!(
                        "Added the ff shell integration to {shown}.\n\
                         This terminal started before that line existed, so load it first:\n  \
                         . $PROFILE   (or open a new terminal), then run ff."
                    )
                )
            );
        }

        #[test]
        fn setup_without_a_shell_names_powershell_and_git_bash_and_their_lines() {
            let (code, message) = setup(None, None);
            assert_eq!(code, 1);
            assert_eq!(
                message.lines().collect::<Vec<_>>(),
                [
                    "ff: setup supports PowerShell and Git Bash. Run \"ff setup\" from one of \
                     them, or add the line to its config yourself:",
                    &format!("  {LINE}   # PowerShell: $PROFILE"),
                    "  eval \"$(ff init bash)\"   # Git Bash: ~/.bashrc",
                ]
            );
            assert!(!message.contains("zsh"), "{message}");
        }

        #[test]
        fn parent_process_exe_is_an_existing_executable() {
            let exe = parent_process_exe().expect("no parent process found");
            assert!(exe.is_absolute(), "{}", exe.display());
            assert!(exe.is_file(), "{}", exe.display());
        }

        /// Longer than ff waits: a loaded test machine starts PowerShell slowly.
        const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

        fn find_on_path(name: &str) -> Option<PathBuf> {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join(format!("{name}.exe")))
                .find(|path| path.is_file())
        }

        /// Asks the real Windows PowerShell, with the policy set for that child alone.
        #[test]
        fn query_execution_policy_asks_windows_powershell() {
            let exe = find_on_path("powershell").unwrap_or_else(|| {
                PathBuf::from(std::env::var("SystemRoot").unwrap())
                    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
            });
            assert!(exe.is_file(), "no powershell.exe at {}", exe.display());
            for policy in ["Restricted", "RemoteSigned"] {
                assert_eq!(
                    query_execution_policy(
                        &exe,
                        &[("PSExecutionPolicyPreference", policy)],
                        TEST_TIMEOUT
                    ),
                    Some(policy)
                );
            }
        }

        /// A module folder listed first in `PSModulePath` whose `Get-ExecutionPolicy` can't
        /// be loaded, as PowerShell 7's can't be by Windows PowerShell.
        #[test]
        fn query_execution_policy_ignores_an_inherited_module_path() {
            let dir = tempfile::tempdir().unwrap();
            let module = dir.path().join("Microsoft.PowerShell.Security");
            fs::create_dir(&module).unwrap();
            fs::write(
                module.join("Microsoft.PowerShell.Security.psd1"),
                "@{\r\nModuleVersion = '7.0.0.0'\r\n\
                 GUID = 'a94c8c7e-9810-47c0-b8af-65089c13a35a'\r\n\
                 CmdletsToExport = 'Get-ExecutionPolicy'\r\n\
                 NestedModules = 'Missing.dll'\r\n}\r\n",
            )
            .unwrap();
            let system = PathBuf::from(std::env::var("SystemRoot").unwrap())
                .join(r"System32\WindowsPowerShell\v1.0");
            let module_path = format!(
                "{};{}",
                dir.path().display(),
                system.join("Modules").display()
            );
            assert_eq!(
                query_execution_policy(
                    &system.join("powershell.exe"),
                    &[
                        ("PSModulePath", module_path.as_str()),
                        ("PSExecutionPolicyPreference", "Restricted"),
                    ],
                    TEST_TIMEOUT,
                ),
                Some("Restricted")
            );
        }

        /// PowerShell 7 when installed. Under Restricted it can't load its own module's
        /// type file, so `Get-ExecutionPolicy` fails there and the policy is unknown.
        #[test]
        fn query_execution_policy_asks_pwsh_when_installed() {
            let Some(exe) = find_on_path("pwsh") else {
                return;
            };
            let query = |policy| {
                query_execution_policy(
                    &exe,
                    &[("PSExecutionPolicyPreference", policy)],
                    TEST_TIMEOUT,
                )
            };
            assert_eq!(query("RemoteSigned"), Some("RemoteSigned"));
            let restricted = query("Restricted");
            assert!(
                restricted.is_none() || restricted == Some("Restricted"),
                "{restricted:?}"
            );
        }

        #[test]
        fn query_execution_policy_is_unknown_when_powershell_fails() {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(
                query_execution_policy(&dir.path().join("powershell.exe"), &[], TEST_TIMEOUT),
                None
            );
        }
    }

    /// Git Bash, the bash ff sets up on Windows.
    #[cfg(windows)]
    mod git_bash {
        use super::*;

        fn bash_in(dir: &Path) -> ShellConfig {
            ShellConfig {
                name: "bash",
                rc: dir.join(".bashrc"),
            }
        }

        #[test]
        fn detect_git_bash_from_the_shell_file_name() {
            let home = Path::new(r"C:\Users\u");
            for shell in [
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\BASH.EXE",
                r"D:\PortableGit\bin\Bash.exe",
                "/usr/bin/bash",
                "/bin/bash.exe",
                "bash",
            ] {
                assert_eq!(
                    ShellConfig::detect_git_bash(Some(shell), None, home),
                    Some(bash_in(home)),
                    "{shell}"
                );
            }
            for other in [
                r"C:\msys64\usr\bin\zsh.exe",
                "/usr/bin/zsh",
                r"C:\Windows\System32\cmd.exe",
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                r"C:\tools\bash.exe.bak",
                r"C:\tools\rbash.exe",
                "",
            ] {
                assert_eq!(
                    ShellConfig::detect_git_bash(Some(other), None, home),
                    None,
                    "{other}"
                );
            }
            assert_eq!(ShellConfig::detect_git_bash(None, None, home), None);
        }

        #[test]
        fn git_bash_config_is_in_home_when_it_is_set() {
            let profile = Path::new(r"C:\Users\u");
            let home = Path::new(r"D:\home\u");
            let shell = Some(r"C:\Program Files\Git\bin\bash.exe");
            let rc = |home_var| {
                ShellConfig::detect_git_bash(shell, home_var, profile)
                    .unwrap()
                    .rc
            };
            assert_eq!(rc(Some(home)), home.join(".bashrc"));
            assert_eq!(rc(None), profile.join(".bashrc"));
            assert_eq!(rc(Some(Path::new(""))), profile.join(".bashrc"));
            // Through the PowerShell check, which doesn't apply.
            let cargo = Path::new(r"C:\Users\u\.cargo\bin\cargo.exe");
            assert_eq!(
                ShellConfig::detect_on_windows(
                    Some(cargo),
                    Some(Path::new(r"C:\Users\u\Documents")),
                    shell,
                    Some(home),
                    profile
                ),
                Some(bash_in(home))
            );
        }

        /// A Windows path with backslashes can't be typed after `source` in Git Bash.
        #[test]
        fn git_bash_line_reload_command_and_shown_path() {
            for rc in [r"C:\Users\u\.bashrc", r"D:\My Home\.bashrc"] {
                let shell = ShellConfig {
                    name: "bash",
                    rc: PathBuf::from(rc),
                };
                assert_eq!(shell.init_line(), "eval \"$(ff init bash)\"");
                assert_eq!(shell.rc_shown(), "~/.bashrc");
                assert_eq!(shell.source_command(), "source ~/.bashrc");
            }
        }

        #[test]
        fn git_bash_question_and_setup_show_the_bash_path_and_command() {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("My Home");
            fs::create_dir(&home).unwrap();
            let shell = bash_in(&home);
            let marker = dir.path().join("config").join("shell_setup_declined");

            let mut out = Vec::new();
            assert!(ask(&shell, &mut "y\n".as_bytes(), &mut out, &marker).unwrap());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "ff can take your shell into the folder you pick. That needs one line in \
                 ~/.bashrc:\n  eval \"$(ff init bash)\"\nAdd it now? [Y/n] Added the ff shell \
                 integration to ~/.bashrc.\n\
                 This terminal started before that line existed, so load it first:\n  \
                 source ~/.bashrc   (or open a new terminal), then run ff.\n"
            );
            assert_eq!(
                setup(Some(&shell), None),
                (
                    0,
                    "~/.bashrc already has the ff shell integration. If Enter doesn't take you \
                     to the folder, run: source ~/.bashrc   (or open a new terminal)"
                        .to_string()
                )
            );
        }

        /// bash reads a CR at the end of a line as part of the command.
        #[test]
        fn add_integration_writes_lf_line_endings_to_bashrc() {
            let dir = tempfile::tempdir().unwrap();
            let shell = bash_in(dir.path());
            let added = format!("{INTEGRATION_COMMENT}\neval \"$(ff init bash)\"\n");

            assert!(shell.add_integration().unwrap());
            assert_eq!(fs::read(&shell.rc).unwrap(), added.as_bytes());

            fs::write(&shell.rc, "alias ll='ls -l'").unwrap();
            assert!(shell.add_integration().unwrap());
            assert!(!shell.add_integration().unwrap());
            assert_eq!(
                fs::read(&shell.rc).unwrap(),
                format!("alias ll='ls -l'\n\n{added}").as_bytes()
            );
        }

        #[test]
        fn runs_ff_init_sees_the_git_bash_line() {
            for it in [
                "eval \"$(ff init bash)\"",
                "eval \"$(ff.exe init bash)\"",
                "eval \"$(/c/tools/ff.exe init bash)\"",
                "eval \"$(C:/tools/ff.exe init bash)\"",
            ] {
                assert!(runs_ff_init(it), "{it:?}");
            }
            for not_it in [
                "# eval \"$(ff.exe init bash)\"",
                "eval \"$(my-ff.exe init bash)\"",
            ] {
                assert!(!runs_ff_init(not_it), "{not_it:?}");
            }
        }
    }
}
