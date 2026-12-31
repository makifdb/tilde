use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    None,
    Seatbelt,
    Bubblewrap,
    Landlock,
    Windows,
}

impl SandboxKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Seatbelt => "seatbelt",
            Self::Bubblewrap => "bubblewrap",
            Self::Landlock => "landlock",
            Self::Windows => "windows",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SandboxStatus {
    pub kind: SandboxKind,
    pub detail: String,
}

impl SandboxStatus {
    pub fn available(&self) -> bool {
        self.kind != SandboxKind::None
    }

    pub fn label(&self) -> &'static str {
        self.kind.label()
    }
}

/// Probes the host for a working OS sandbox backend.
///
/// The probe runs a real command under the backend instead of trusting a
/// binary lookup: a sandbox claim is only made when confinement starts.
pub fn probe() -> SandboxStatus {
    #[cfg(target_os = "macos")]
    {
        probe_seatbelt()
    }
    #[cfg(target_os = "linux")]
    {
        let bwrap = probe_bwrap();
        if bwrap.available() {
            return bwrap;
        }
        let landlock = probe_landlock();
        if landlock.available() {
            return landlock;
        }
        SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("{}; {}", bwrap.detail, landlock.detail),
        }
    }
    #[cfg(target_os = "windows")]
    {
        probe_windows()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        SandboxStatus {
            kind: SandboxKind::None,
            detail: "no OS sandbox backend for this platform".to_string(),
        }
    }
}

const LANDLOCK_HELPER: &str = "__tcode_landlock__";
const WINDOWS_JOB_HELPER: &str = "__tcode_winjob__";

/// Handles the hidden Windows Job Object launcher mode before CLI parsing.
pub fn windows_job_helper() -> Option<Result<(), String>> {
    let mut args = std::env::args_os();
    let _program = args.next()?;
    let first = args.next()?;
    if first != std::ffi::OsStr::new(WINDOWS_JOB_HELPER) {
        return None;
    }
    let rest: Vec<std::ffi::OsString> = args.collect();
    Some(run_windows_job_helper(&rest))
}

/// Handles the hidden Landlock launcher mode before CLI parsing.
///
/// The main binary re-executes itself as `/proc/self/exe` so the restriction
/// is applied in a fresh single-threaded process before exec'ing the shell.
pub fn landlock_helper() -> Option<Result<(), String>> {
    let mut args = std::env::args_os();
    let _program = args.next()?;
    let first = args.next()?;
    if first != std::ffi::OsStr::new(LANDLOCK_HELPER) {
        return None;
    }
    let rest: Vec<std::ffi::OsString> = args.collect();
    Some(run_landlock_helper(&rest))
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    kind: SandboxKind,
    profile: String,
    writable: Vec<PathBuf>,
    cwd: PathBuf,
    network: bool,
    workspace_under_temp: bool,
    temp_dir: Option<PathBuf>,
    /// Resolved bubblewrap path captured once at construction so a PATH change
    /// after probing cannot swap the sandbox wrapper.
    bwrap_path: PathBuf,
}

/// Lexically normalizes a path without touching the filesystem: collapses `.`
/// and `..` segments so a root that does not exist yet is still a clean path.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if parts.last().is_some_and(|last| last != ".." && last != "/") {
                    parts.pop();
                } else {
                    parts.push(component.as_os_str().to_os_string());
                }
            }
            other => parts.push(other.as_os_str().to_os_string()),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

fn is_under_temp(path: &Path, temp_dir: Option<&Path>) -> bool {
    #[cfg(unix)]
    let slash_tmp = Path::new("/tmp").canonicalize().ok();
    #[cfg(not(unix))]
    let slash_tmp: Option<&Path> = None;
    temp_dir.is_some_and(|temp| path.starts_with(temp))
        || slash_tmp.is_some_and(|slash_tmp| path.starts_with(slash_tmp))
}

impl Sandbox {
    /// Builds a workspace-write sandbox rooted at `cwd` plus the extra roots.
    pub fn new(kind: SandboxKind, cwd: &Path, roots: &[PathBuf]) -> Self {
        let mut writable = Vec::new();
        for path in std::iter::once(cwd).chain(roots.iter().map(PathBuf::as_path)) {
            // Resolve symlinks when the root exists; fall back to lexical
            // normalization so a non-existent root is still a normalized path
            // instead of being added verbatim.
            let path = path
                .canonicalize()
                .unwrap_or_else(|_| lexical_normalize(path));
            if !writable.iter().any(|existing| existing == &path) {
                writable.push(path);
            }
        }
        let workspace = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let temp_dir = std::env::temp_dir().canonicalize().ok();
        let workspace_under_temp = is_under_temp(&workspace, temp_dir.as_deref());
        if !workspace_under_temp {
            if let Some(temp) = temp_dir.as_ref() {
                if !writable.iter().any(|existing| existing == temp) {
                    writable.push(temp.clone());
                }
            }
        }
        for device in ["/dev/null", "/dev/zero", "/dev/tty"] {
            let path = PathBuf::from(device);
            if path.exists() && !writable.iter().any(|existing| existing == &path) {
                writable.push(path);
            }
        }
        let profile = seatbelt_profile(&writable, false);
        let bwrap_path = resolve_bwrap_path();
        Self {
            kind,
            profile,
            writable,
            cwd: cwd.to_path_buf(),
            network: false,
            workspace_under_temp,
            temp_dir,
            bwrap_path,
        }
    }

    /// Allows (or continues denying) network access inside the sandbox.
    /// Seatbelt and bubblewrap enforce this; Landlock only restricts writes.
    pub fn with_network(mut self, enabled: bool) -> Self {
        self.network = enabled;
        self.profile = seatbelt_profile(&self.writable, enabled);
        self
    }

    pub fn network_enabled(&self) -> bool {
        self.network
    }

    pub fn kind(&self) -> SandboxKind {
        self.kind
    }

    pub fn writable_roots(&self) -> &[PathBuf] {
        &self.writable
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// Returns the program and arguments that run `shell_args` under the
    /// sandbox. The caller sets the working directory and pipes.
    pub fn wrap(&self, shell: &Path, shell_args: &[String]) -> (PathBuf, Vec<String>) {
        match self.kind {
            SandboxKind::Seatbelt => {
                let mut args = vec![
                    "-p".to_string(),
                    self.profile.clone(),
                    shell.to_string_lossy().into_owned(),
                ];
                args.extend(shell_args.iter().cloned());
                (PathBuf::from("/usr/bin/sandbox-exec"), args)
            }
            SandboxKind::Bubblewrap => {
                let mut args = vec![
                    "--die-with-parent".to_string(),
                    "--unshare-all".to_string(),
                    "--ro-bind".to_string(),
                    "/".to_string(),
                    "/".to_string(),
                    "--dev".to_string(),
                    "/dev".to_string(),
                    "--proc".to_string(),
                    "/proc".to_string(),
                ];
                // A workspace under /tmp must stay visible: mounting a fresh
                // tmpfs over /tmp would hide it. Only use the tmpfs shortcut
                // when the workspace lives outside the shared temp root.
                if !self.workspace_under_temp {
                    args.push("--tmpfs".to_string());
                    args.push("/tmp".to_string());
                }
                for path in &self.writable {
                    if path == Path::new("/") {
                        continue;
                    }
                    if !self.workspace_under_temp
                        && (path == Path::new("/tmp") || self.temp_dir.as_ref() == Some(path))
                    {
                        continue;
                    }
                    let path = path.to_string_lossy().into_owned();
                    args.push("--bind".to_string());
                    args.push(path.clone());
                    args.push(path);
                }
                if self.network {
                    args.push("--share-net".to_string());
                }
                args.push("--chdir".to_string());
                args.push(self.cwd.to_string_lossy().into_owned());
                args.push(shell.to_string_lossy().into_owned());
                args.extend(shell_args.iter().cloned());
                (self.bwrap_path.clone(), args)
            }
            SandboxKind::Landlock => {
                let exe =
                    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/proc/self/exe"));
                let mut args = vec![LANDLOCK_HELPER.to_string()];
                for path in &self.writable {
                    args.push(path.to_string_lossy().into_owned());
                }
                args.push("--".to_string());
                args.push(shell.to_string_lossy().into_owned());
                args.extend(shell_args.iter().cloned());
                (exe, args)
            }
            SandboxKind::Windows => {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tcode.exe"));
                let mut args = vec![WINDOWS_JOB_HELPER.to_string(), "--".to_string()];
                args.push(shell.to_string_lossy().into_owned());
                args.extend(shell_args.iter().cloned());
                (exe, args)
            }
            SandboxKind::None => (shell.to_path_buf(), shell_args.to_vec()),
        }
    }
}

#[cfg(target_os = "windows")]
fn probe_windows() -> SandboxStatus {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            return SandboxStatus {
                kind: SandboxKind::None,
                detail: format!("cannot resolve current executable for Windows probe: {error}"),
            };
        }
    };
    let output = Command::new(exe)
        .args([WINDOWS_JOB_HELPER, "--", "cmd.exe", "/C", "echo sandbox-ok"])
        .output();
    match output {
        Ok(output)
            if output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("sandbox-ok") =>
        {
            SandboxStatus {
                kind: SandboxKind::Windows,
                detail: "windows job object available (process containment; file writes rely on tool path jail and --sandbox network policy is not enforced)".to_string(),
            }
        }
        Ok(output) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!(
                "windows job object probe failed: {} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        },
        Err(error) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("windows job object probe failed: {error}"),
        },
    }
}

#[cfg(target_os = "macos")]
fn probe_seatbelt() -> SandboxStatus {
    let program = Path::new("/usr/bin/sandbox-exec");
    if !program.exists() {
        return SandboxStatus {
            kind: SandboxKind::None,
            detail: "/usr/bin/sandbox-exec is missing".to_string(),
        };
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!(
        "tcode-seatbelt-probe-{}-{stamp}",
        std::process::id()
    ));
    if let Err(error) = std::fs::create_dir_all(&workspace) {
        return SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("cannot create seatbelt probe workspace: {error}"),
        };
    }
    let sandbox = Sandbox::new(SandboxKind::Seatbelt, &workspace, &[]);
    let (program, args) = sandbox.wrap(
        Path::new("/bin/sh"),
        &[
            "-c".to_string(),
            "printf inside > inside.txt; printf sandbox-ok".to_string(),
        ],
    );
    let output = Command::new(program)
        .args(args)
        .current_dir(&workspace)
        .output();
    let inside_ok = workspace.join("inside.txt").exists();
    let _ = std::fs::remove_dir_all(&workspace);
    match output {
        Ok(output)
            if output.status.success()
                && inside_ok
                && String::from_utf8_lossy(&output.stdout).contains("sandbox-ok") =>
        {
            SandboxStatus {
                kind: SandboxKind::Seatbelt,
                detail: "seatbelt (sandbox-exec) available".to_string(),
            }
        }
        Ok(output) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!(
                "sandbox-exec probe failed: {} inside={} {}",
                output.status,
                inside_ok,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        },
        Err(error) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("sandbox-exec probe failed: {error}"),
        },
    }
}

#[cfg(target_os = "linux")]
fn probe_bwrap() -> SandboxStatus {
    let Some(_program) = find_in_path("bwrap") else {
        return SandboxStatus {
            kind: SandboxKind::None,
            detail: "bubblewrap (bwrap) is not installed".to_string(),
        };
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let workspace =
        std::env::temp_dir().join(format!("tcode-bwrap-probe-{}-{stamp}", std::process::id()));
    if let Err(error) = std::fs::create_dir_all(&workspace) {
        return SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("cannot create bubblewrap probe workspace: {error}"),
        };
    }
    let sandbox = Sandbox::new(SandboxKind::Bubblewrap, &workspace, &[]);
    let (program, args) = sandbox.wrap(
        Path::new("/bin/sh"),
        &["-c".to_string(), "printf inside > inside.txt".to_string()],
    );
    let output = Command::new(program)
        .args(args)
        .current_dir(&workspace)
        .output();
    let inside_ok = workspace.join("inside.txt").exists();
    let _ = std::fs::remove_dir_all(&workspace);
    match output {
        Ok(output) if output.status.success() && inside_ok => SandboxStatus {
            kind: SandboxKind::Bubblewrap,
            detail: "bubblewrap available".to_string(),
        },
        Ok(output) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!(
                "bubblewrap probe failed: status={} inside={} stderr={}",
                output.status,
                inside_ok,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        },
        Err(error) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("bubblewrap probe failed: {error}"),
        },
    }
}

#[cfg(target_os = "linux")]
fn find_in_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(metadata) = std::fs::metadata(&candidate) {
            if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolves the bubblewrap binary once. On Linux the probe result is reused so
/// the wrapper cannot be swapped by a PATH change between probing and spawn
/// (codex resolves its bundled bwrap the same way).
fn resolve_bwrap_path() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if let Some(program) = find_in_path("bwrap") {
            if let Ok(canonical) = program.canonicalize() {
                return canonical;
            }
            return program;
        }
    }
    PathBuf::from("bwrap")
}

#[cfg(target_os = "linux")]
fn probe_landlock() -> SandboxStatus {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            return SandboxStatus {
                kind: SandboxKind::None,
                detail: format!("cannot resolve current executable for Landlock probe: {error}"),
            };
        }
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("tcode-landlock-{}-{stamp}", std::process::id()));
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    if let Err(error) =
        std::fs::create_dir_all(&workspace).and_then(|_| std::fs::create_dir_all(&outside))
    {
        let _ = std::fs::remove_dir_all(&root);
        return SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("cannot create Landlock probe directories: {error}"),
        };
    }
    let escape = outside.join("escape.txt");
    let script = "printf ok > inside.txt; if printf bad > \"$1\" 2>/dev/null; then exit 9; fi";
    let output = Command::new(&exe)
        .arg(LANDLOCK_HELPER)
        .arg(&workspace)
        .arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&escape)
        .current_dir(&workspace)
        .output();
    let inside_ok = workspace.join("inside.txt").exists();
    let escaped = escape.exists();
    let _ = std::fs::remove_dir_all(&root);
    match output {
        Ok(output) if output.status.success() && inside_ok && !escaped => SandboxStatus {
            kind: SandboxKind::Landlock,
            detail: "landlock (ABI v3+) available".to_string(),
        },
        Ok(output) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!(
                "landlock probe failed: status={} inside={} escaped={} stderr={}",
                output.status,
                inside_ok,
                escaped,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        },
        Err(error) => SandboxStatus {
            kind: SandboxKind::None,
            detail: format!("landlock probe failed: {error}"),
        },
    }
}

#[cfg(target_os = "linux")]
fn run_landlock_helper(args: &[std::ffi::OsString]) -> Result<(), String> {
    use std::os::unix::process::CommandExt;

    let separator = args
        .iter()
        .position(|arg| arg == std::ffi::OsStr::new("--"))
        .ok_or_else(|| "landlock helper: missing -- separator".to_string())?;
    let roots: Vec<PathBuf> = args[..separator].iter().map(PathBuf::from).collect();
    let command = &args[separator + 1..];
    if command.is_empty() {
        return Err("landlock helper: missing command".to_string());
    }
    apply_landlock(&roots)?;
    let mut child = std::process::Command::new(&command[0]);
    child.args(&command[1..]);
    let error = child.exec();
    Err(format!("landlock helper: cannot exec command: {error}"))
}

#[cfg(not(target_os = "linux"))]
fn run_landlock_helper(_args: &[std::ffi::OsString]) -> Result<(), String> {
    Err("landlock is only available on Linux".to_string())
}

#[cfg(target_os = "windows")]
fn quote_windows_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                if backslashes > 0 {
                    out.extend(std::iter::repeat_n('\\', backslashes));
                    backslashes = 0;
                }
                out.push(other);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(target_os = "windows")]
fn run_windows_job_helper(args: &[std::ffi::OsString]) -> Result<(), String> {
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject,
        CREATE_SUSPENDED, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    };

    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| "windows job helper: missing -- separator".to_string())?;
    let command_args = &args[separator + 1..];
    if command_args.is_empty() {
        return Err("windows job helper: missing command".to_string());
    }
    let command_line = command_args
        .iter()
        .map(|arg| quote_windows_arg(&arg.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");
    let mut command_line_wide: Vec<u16> = command_line.encode_utf16().collect();
    command_line_wide.push(0);

    let job: HANDLE = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err("windows job helper: CreateJobObjectW failed".to_string());
    }
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    let set_ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if set_ok == 0 {
        unsafe { CloseHandle(job) };
        return Err("windows job helper: SetInformationJobObject failed".to_string());
    }

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    unsafe {
        startup.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
        startup.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
        startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    }
    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let created = unsafe {
        CreateProcessW(
            null(),
            command_line_wide.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED,
            null(),
            null(),
            &startup,
            &mut process_info,
        )
    };
    if created == 0 {
        unsafe { CloseHandle(job) };
        return Err("windows job helper: CreateProcessW failed".to_string());
    }
    let assigned = unsafe { AssignProcessToJobObject(job, process_info.hProcess) };
    if assigned == 0 {
        unsafe {
            TerminateProcess(process_info.hProcess, 1);
            CloseHandle(process_info.hThread);
            CloseHandle(process_info.hProcess);
            CloseHandle(job);
        }
        return Err("windows job helper: AssignProcessToJobObject failed".to_string());
    }
    unsafe {
        ResumeThread(process_info.hThread);
        WaitForSingleObject(process_info.hProcess, u32::MAX);
    }
    let mut exit_code: u32 = 0;
    unsafe {
        GetExitCodeProcess(process_info.hProcess, &mut exit_code);
        CloseHandle(process_info.hThread);
        CloseHandle(process_info.hProcess);
        CloseHandle(job);
    }
    std::process::exit(exit_code as i32);
}

#[cfg(not(target_os = "windows"))]
fn run_windows_job_helper(_args: &[std::ffi::OsString]) -> Result<(), String> {
    Err("windows job objects are only available on Windows".to_string())
}

#[cfg(target_os = "linux")]
fn apply_landlock(roots: &[PathBuf]) -> Result<(), String> {
    use landlock::{
        path_beneath_rules, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, ABI,
    };

    let abi = ABI::V3;
    let access = AccessFs::from_write(abi);
    let status = Ruleset::default()
        .handle_access(access)
        .map_err(|error| format!("landlock handle_access: {error}"))?
        .create()
        .map_err(|error| format!("landlock create: {error}"))?
        .add_rules(path_beneath_rules(roots, access))
        .map_err(|error| format!("landlock add_rules: {error}"))?
        .restrict_self()
        .map_err(|error| format!("landlock restrict_self: {error}"))?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        return Err(format!(
            "landlock only partially enforced: {:?}",
            status.ruleset
        ));
    }
    Ok(())
}

fn seatbelt_profile(writable: &[PathBuf], network: bool) -> String {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow signal)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow file-read*)\n\
         (allow file-write*",
    );
    for path in writable {
        let filter = if path.is_file() { "literal" } else { "subpath" };
        profile.push_str(&format!(
            " ({filter} {})",
            sbpl_string(&path.to_string_lossy())
        ));
    }
    for path in [
        "/dev/null",
        "/dev/zero",
        "/dev/tty",
        "/dev/stdout",
        "/dev/stderr",
        "/dev/fd",
    ] {
        profile.push_str(&format!(" (literal {})", sbpl_string(path)));
    }
    profile.push_str(")\n");
    if network {
        profile.push_str("(allow network*)\n");
    }
    profile
}

fn sbpl_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_denies_by_default_and_scopes_writes() {
        let sandbox = Sandbox::new(
            SandboxKind::Seatbelt,
            Path::new("/tmp/workspace"),
            &[PathBuf::from("/tmp/extra")],
        );
        let profile = sandbox.profile();
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(allow file-read*)"));
        assert!(profile.contains("(subpath \"/tmp/workspace\")"));
        assert!(profile.contains("(subpath \"/tmp/extra\")"));
        assert!(!profile.contains("(allow default)"));
        assert!(!profile.contains("(allow network*)"));
        let networked = sandbox.with_network(true);
        assert!(networked.network_enabled());
        assert!(networked.profile().contains("(allow network*)"));
    }

    #[test]
    fn sbpl_escapes_quotes() {
        assert_eq!(sbpl_string("/tmp/a\"b"), "\"/tmp/a\\\"b\"");
    }

    #[test]
    fn none_wrap_is_transparent() {
        let sandbox = Sandbox::new(SandboxKind::None, Path::new("/tmp"), &[]);
        let (program, args) = sandbox.wrap(
            Path::new("/bin/bash"),
            &["-lc".to_string(), "echo hi".to_string()],
        );
        assert_eq!(program, Path::new("/bin/bash"));
        assert_eq!(args, ["-lc", "echo hi"]);
    }

    #[test]
    fn landlock_wrap_uses_self_helper() {
        let sandbox = Sandbox::new(SandboxKind::Landlock, Path::new("/tmp/workspace"), &[]);
        let (program, args) = sandbox.wrap(
            Path::new("/bin/bash"),
            &["-lc".to_string(), "echo hi".to_string()],
        );
        assert_eq!(program, std::env::current_exe().unwrap());
        assert_eq!(args[0], LANDLOCK_HELPER);
        assert!(args.contains(&"--".to_string()));
        assert_eq!(args.last().unwrap(), "echo hi");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_blocks_writes_outside_workspace() {
        let status = probe();
        if !status.available() {
            eprintln!("skipping Seatbelt test: {}", status.detail);
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let outside = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(format!(".tcode-sandbox-deny-{}", std::process::id()));
        let _ = std::fs::remove_file(&outside);

        let sandbox = Sandbox::new(SandboxKind::Seatbelt, workspace.path(), &[]);
        let command = format!(
            "printf inside > inside.txt; printf outside > {}",
            outside.display()
        );
        let (program, args) = sandbox.wrap(Path::new("/bin/bash"), &["-lc".to_string(), command]);
        let output = Command::new(program)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .unwrap();
        assert!(
            workspace.path().join("inside.txt").exists(),
            "inside write was blocked: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!outside.exists(), "outside write escaped the sandbox");
        assert!(!output.status.success(), "outside write should fail");
        let _ = std::fs::remove_file(&outside);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_allows_workspace_under_tmp() {
        let status = probe();
        if !status.available() {
            eprintln!("skipping Seatbelt test: {}", status.detail);
            return;
        }
        let workspace = match tempfile::Builder::new()
            .prefix("tcode-sandbox-tmp-")
            .tempdir_in("/tmp")
        {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("skipping /tmp workspace test: {error}");
                return;
            }
        };
        let sandbox = Sandbox::new(SandboxKind::Seatbelt, workspace.path(), &[]);
        let temp_root = std::env::temp_dir().canonicalize().ok();
        assert!(
            !sandbox
                .writable_roots()
                .iter()
                .any(|root| Some(root) == temp_root.as_ref()),
            "shared temp root should not be granted when workspace is under /tmp"
        );
        let (program, args) = sandbox.wrap(
            Path::new("/bin/bash"),
            &["-lc".to_string(), "printf inside > inside.txt".to_string()],
        );
        let output = Command::new(program)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .unwrap();
        assert!(
            workspace.path().join("inside.txt").exists(),
            "workspace under /tmp write was blocked: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_allows_reads() {
        let status = probe();
        if !status.available() {
            eprintln!("skipping Seatbelt test: {}", status.detail);
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(SandboxKind::Seatbelt, workspace.path(), &[]);
        let (program, args) = sandbox.wrap(
            Path::new("/bin/bash"),
            &["-lc".to_string(), "cat /etc/hosts >/dev/null".to_string()],
        );
        let output = Command::new(program)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "read was blocked: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
