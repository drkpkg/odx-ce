use crate::odoo_source;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn has_compose_file(dir: &Path) -> bool {
    dir.join("compose.yml").exists() || dir.join("compose.yaml").exists()
}

/// Validate a PostgreSQL/Odoo database name before it is passed to a subprocess.
/// Conservative on purpose: only letters, numbers and underscore (covers `my_db`,
/// `test_odoo_123`, etc.) so obviously wrong names fail fast with a clear message
/// instead of a confusing error from odoo-bin/psql.
pub fn validate_db_name(db: &str) -> Result<(), String> {
    if db.is_empty() {
        return Err("Database name cannot be empty".to_string());
    }
    let ok = db.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return Err(format!(
            "Invalid database name '{}'. Allowed characters: letters, numbers, underscore (_)",
            db
        ));
    }
    Ok(())
}

pub fn find_project_root() -> Result<PathBuf, String> {
    let current =
        std::env::current_dir().map_err(|e| format!("Failed to get current directory: {}", e))?;
    find_project_root_from(&current)
}

/// Pure directory-walking logic behind `find_project_root`, taking the starting
/// directory explicitly instead of reading the real process cwd. Lets tests probe
/// arbitrary directories without mutating global process state.
fn find_project_root_from(start: &Path) -> Result<PathBuf, String> {
    let mut current = start.to_path_buf();

    loop {
        if has_compose_file(&current) {
            return Ok(current);
        }

        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => {
                return Err(
                    "Could not find project root (no compose.yml or compose.yaml in this directory tree)"
                        .to_string(),
                );
            }
        }
    }
}

/// Path to the `odoo-bin` this project runs. The source itself lives in the shared
/// store (see [`crate::odoo_source`]), not inside the project.
pub fn require_odoo_bin(project_root: &Path) -> Result<PathBuf, String> {
    let source = odoo_source::resolve(project_root)?;
    let odoo_bin = source.odoo_bin();
    if odoo_bin.exists() {
        Ok(odoo_bin)
    } else {
        Err(format!(
            "Odoo source incomplete at {} (no odoo-bin). Run 'odx install' to fetch it.",
            source.path.display()
        ))
    }
}

/// The virtualenv this project runs in: its own `.venv`, or the one shared by every
/// project on its Odoo version when `.odx.toml` sets `python.shared_venv`.
pub fn venv_dir(project_root: &Path) -> PathBuf {
    let shared = odoo_source::read_project_config(project_root)
        .ok()
        .flatten()
        .filter(|c| c.python.shared_venv)
        .and_then(|_| odoo_source::project_version(project_root).ok());
    match shared {
        Some(version) => odoo_source::shared_venv_for(&version),
        None => project_root.join(".venv"),
    }
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python3")
    }
}

pub fn find_python_command() -> Result<String, String> {
    let project_root = find_project_root()?;

    let python = venv_python(&venv_dir(&project_root));
    if python.exists() {
        return Ok(python.to_string_lossy().to_string());
    }

    which::which("python3")
        .or_else(|_| which::which("python"))
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|_| {
            "Python not found. Install Python 3.10+ and create the project venv (python3 -m venv .venv), then run 'odx install'."
                .to_string()
        })
}

pub fn ensure_venv() -> Result<(), String> {
    let project_root = find_project_root()?;
    let venv = venv_dir(&project_root);
    if !venv_python(&venv).exists() {
        return Err(format!(
            "Virtual environment not found at {}. Run 'odx install' to create it (or 'python3 -m venv {}').",
            venv.display(),
            venv.display()
        ));
    }

    Ok(())
}

pub fn execute_command(
    program: &str,
    args: &[&str],
    working_dir: Option<&Path>,
) -> Result<(), String> {
    execute_command_with_env(program, args, working_dir, &[])
}

pub fn execute_command_with_env(
    program: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    envs: &[(&str, &str)],
) -> Result<(), String> {
    let mut cmd = Command::new(program);

    cmd.args(args);

    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    for (k, v) in envs {
        cmd.env(k, v);
    }

    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to execute {}: {}", program, e))?;

    if !status.success() {
        return Err(format!(
            "Command failed with exit code: {:?}",
            status.code()
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSource {
    Stdout,
    Stderr,
    /// Lines read from Odoo's --logfile (main source during odx test).
    LogFile,
}

/// Read appended bytes from `path` since `offset` and return complete new lines.
pub fn read_new_log_lines(path: &Path, offset: &mut u64) -> Result<Vec<String>, String> {
    let len = fs::metadata(path)
        .map_err(|e| format!("Failed to stat log file {}: {}", path.display(), e))?
        .len();
    if len <= *offset {
        return Ok(Vec::new());
    }
    let mut file = fs::File::open(path)
        .map_err(|e| format!("Failed to open log file {}: {}", path.display(), e))?;
    file.seek(SeekFrom::Start(*offset))
        .map_err(|e| format!("Failed to seek log file {}: {}", path.display(), e))?;
    let reader = BufReader::new(file);
    let mut lines = Vec::new();
    for line in reader.lines() {
        lines.push(line.map_err(|e| format!("Failed to read log file {}: {}", path.display(), e))?);
    }
    *offset = len;
    Ok(lines)
}

/// Execute a command with stdout/stderr streamed line-by-line.
/// - `on_line` is called for each output line (stdout or stderr).
/// - If `log_file` is provided, all output lines are appended to it.
/// - If `heartbeat` is provided, a heartbeat line is emitted when no output is seen within that duration.
pub fn execute_command_streaming<F>(
    program: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    on_line: F,
    log_file: Option<&Path>,
    heartbeat: Option<Duration>,
    heartbeat_message: &str,
) -> Result<i32, String>
where
    F: FnMut(StreamSource, &str),
{
    execute_command_streaming_with_env(
        program,
        args,
        working_dir,
        &[],
        on_line,
        log_file,
        None,
        heartbeat,
        heartbeat_message,
    )
}

/// Stream a child process line by line, failing on a non-zero exit.
///
/// Callers that need to tell "exited non-zero" apart from "terminated by a signal"
/// (Ctrl+C is a normal way to stop a long-running server) should use
/// [`execute_command_streaming_status`] instead.
#[allow(clippy::too_many_arguments)]
pub fn execute_command_streaming_with_env<F>(
    program: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    envs: &[(&str, &str)],
    on_line: F,
    log_file: Option<&Path>,
    odoo_log_file: Option<&Path>,
    heartbeat: Option<Duration>,
    heartbeat_message: &str,
) -> Result<i32, String>
where
    F: FnMut(StreamSource, &str),
{
    match execute_command_streaming_status(
        program,
        args,
        working_dir,
        envs,
        on_line,
        log_file,
        odoo_log_file,
        heartbeat,
        heartbeat_message,
    )? {
        Some(0) => Ok(0),
        Some(code) => Err(format!("Command failed with exit code: {}", code)),
        None => Err(format!("{} was terminated by a signal", program)),
    }
}

/// Same as [`execute_command_streaming_with_env`], but reports how the child ended
/// instead of deciding for the caller: `Some(code)` for a normal exit, `None` when the
/// process was terminated by a signal.
#[allow(clippy::too_many_arguments)]
pub fn execute_command_streaming_status<F>(
    program: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    envs: &[(&str, &str)],
    mut on_line: F,
    log_file: Option<&Path>,
    odoo_log_file: Option<&Path>,
    heartbeat: Option<Duration>,
    heartbeat_message: &str,
) -> Result<Option<i32>, String>
where
    F: FnMut(StreamSource, &str),
{
    if let Some(path) = odoo_log_file {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create Odoo log directory {}: {}",
                    parent.display(),
                    e
                )
            })?;
        }
        fs::write(path, b"").map_err(|e| {
            format!(
                "Failed to initialize Odoo log file {}: {}",
                path.display(),
                e
            )
        })?;
    }

    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }

    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn {}: {}", program, e))?;

    let stdout = child.stdout.take().ok_or("Failed to capture stdout")?;
    let stderr = child.stderr.take().ok_or("Failed to capture stderr")?;

    let log_handle: Option<Arc<Mutex<fs::File>>> = if let Some(path) = log_file {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Failed to create log directory {}: {}", parent.display(), e)
            })?;
        }
        let f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("Failed to open log file {}: {}", path.display(), e))?;
        Some(Arc::new(Mutex::new(f)))
    } else {
        None
    };

    let mirror_line = |log: &Option<Arc<Mutex<fs::File>>>, line: &str| {
        if let Some(l) = log {
            if let Ok(mut f) = l.lock() {
                let _ = writeln!(f, "{}", line);
            }
        }
    };

    let (tx, rx) = mpsc::channel::<(StreamSource, String)>();

    {
        let tx = tx.clone();
        let log = log_handle.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                mirror_line(&log, &line);
                let _ = tx.send((StreamSource::Stdout, line));
            }
        });
    }

    {
        let tx = tx;
        let log = log_handle.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                mirror_line(&log, &line);
                let _ = tx.send((StreamSource::Stderr, line));
            }
        });
    }

    let mut last_output = Instant::now();
    let mut odoo_log_offset: u64 = 0;
    let poll = Duration::from_millis(200);

    let drain_odoo_log = |offset: &mut u64, on_line: &mut F| -> bool {
        let Some(path) = odoo_log_file else {
            return false;
        };
        if !path.exists() {
            return false;
        }
        match read_new_log_lines(path, offset) {
            Ok(lines) => {
                if lines.is_empty() {
                    return false;
                }
                for line in lines {
                    mirror_line(&log_handle, &line);
                    on_line(StreamSource::LogFile, &line);
                }
                true
            }
            Err(e) => {
                on_line(StreamSource::Stderr, &format!("Warning: {}", e));
                true
            }
        }
    };

    loop {
        if drain_odoo_log(&mut odoo_log_offset, &mut on_line) {
            last_output = Instant::now();
        }

        while let Ok((src, line)) = rx.try_recv() {
            last_output = Instant::now();
            on_line(src, &line);
        }

        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => return Err(format!("Failed to poll {}: {}", program, e)),
        }

        if let Some(hb) = heartbeat {
            if last_output.elapsed() >= hb {
                last_output = Instant::now();
                on_line(StreamSource::Stdout, heartbeat_message);
            }
        }

        thread::sleep(poll);
    }

    drain_odoo_log(&mut odoo_log_offset, &mut on_line);
    while let Ok((src, line)) = rx.try_recv() {
        on_line(src, &line);
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed to wait for {}: {}", program, e))?;

    Ok(status.code())
}

fn docker_compose_plugin_available() -> bool {
    Command::new("docker")
        .args(["compose", "version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn find_docker_compose_command() -> Result<String, String> {
    which::which("docker").map_err(|_| "Docker not found. Please install Docker".to_string())?;

    if docker_compose_plugin_available() {
        Ok("docker compose".to_string())
    } else if which::which("docker-compose").is_ok() {
        Ok("docker-compose".to_string())
    } else {
        Err(
            "Docker Compose not found. Install the Docker Compose v2 plugin (docker compose) or docker-compose"
                .to_string(),
        )
    }
}

/// Detect the operating system
pub fn detect_os() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "unknown"
    }
}

/// Check if a command exists and return its path
pub fn check_command_exists(cmd: &str) -> Result<String, String> {
    which::which(cmd)
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|_| format!("Command '{}' not found", cmd))
}

/// Resolve Python interpreter for a given version (e.g. "3.11", "3.12").
/// Tries: pyenv which <version>, then python<version> (e.g. python3.11), then python3/python with version check.
pub fn resolve_python(version: &str) -> Result<String, String> {
    let version = version.trim();
    let (want_major, want_minor) = parse_major_minor(version)?;

    // 1. Try pyenv: resolve the newest installed patch release of the series to its
    // interpreter directly. Its shims are no use here: `python3.10` refuses to run unless
    // a .python-version (or PYENV_VERSION) happens to select 3.10.
    if which::which("pyenv").is_ok() {
        let pyenv = |args: &[&str]| -> Option<String> {
            let o = Command::new("pyenv").args(args).output().ok()?;
            o.status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let found = pyenv(&["latest", version]).and_then(|full| pyenv(&["prefix", &full]));
        if let Some(prefix) = found {
            for bin in ["bin/python3", "bin/python"] {
                let path = Path::new(&prefix).join(bin).to_string_lossy().to_string();
                if check_python_version_matches(&path, want_major, want_minor) {
                    return Ok(path);
                }
            }
        }
    }

    // 2. Try python<version> (e.g. python3.11)
    let name = if version.starts_with("python") {
        version.to_string()
    } else {
        format!("python{}", version)
    };
    if let Ok(cmd) = which::which(&name) {
        let path = cmd.to_string_lossy().to_string();
        if check_python_version_matches(&path, want_major, want_minor) {
            return Ok(path);
        }
    }

    // 3. Try python3 / python and check version
    let candidates = ["python3", "python"];
    for name in candidates {
        if let Ok(cmd) = which::which(name) {
            let path = cmd.to_string_lossy().to_string();
            if check_python_version_matches(&path, want_major, want_minor) {
                return Ok(path);
            }
        }
    }

    Err(format!(
        "Python {} not found. Install it or use pyenv (e.g. pyenv install 3.11 && pyenv local 3.11).",
        version
    ))
}

fn parse_major_minor(version: &str) -> Result<(u32, u32), String> {
    let v = version.trim_start_matches("python");
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() < 2 {
        return Err(format!(
            "Invalid Python version '{}'. Use e.g. 3.11 or 3.12",
            version
        ));
    }
    let major = parts[0]
        .parse::<u32>()
        .map_err(|_| format!("Invalid major version: {}", parts[0]))?;
    let minor = parts[1]
        .parse::<u32>()
        .map_err(|_| format!("Invalid minor version: {}", parts[1]))?;
    Ok((major, minor))
}

fn check_python_version_matches(python_path: &str, want_major: u32, want_minor: u32) -> bool {
    let output = Command::new(python_path).arg("--version").output().ok();
    let output = match output {
        // A failing pyenv shim still names the versions it knows on stderr ("exists in
        // these Python versions: 3.10.18"), which must not count as a match.
        Some(o) if o.status.success() => o,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let text_stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{} {}", text, text_stderr);
    let re = Regex::new(r"(\d+)\.(\d+)").unwrap();
    if let Some(caps) = re.captures(&combined) {
        if let (Ok(maj), Ok(min)) = (
            caps.get(1).unwrap().as_str().parse::<u32>(),
            caps.get(2).unwrap().as_str().parse::<u32>(),
        ) {
            return maj == want_major && min == want_minor;
        }
    }
    false
}

/// Check Python version and return (version_string, path)
pub fn check_python_version(min_version: &str) -> Result<(String, String), String> {
    // Try python3 first, then python
    let python_cmd = which::which("python3")
        .or_else(|_| which::which("python"))
        .map_err(|_| "Python not found. Please install Python 3.10 or higher".to_string())?;

    let python_path = python_cmd.to_string_lossy().to_string();

    // Get Python version
    let output = Command::new(&python_path)
        .arg("--version")
        .output()
        .map_err(|e| format!("Failed to execute Python: {}", e))?;

    if !output.status.success() {
        return Err("Failed to get Python version".to_string());
    }

    let version_output = String::from_utf8_lossy(&output.stdout);

    // Extract version number (e.g., "Python 3.10.12" -> "3.10.12")
    let re = Regex::new(r"(\d+)\.(\d+)\.(\d+)").unwrap();
    let version_str = if let Some(caps) = re.captures(&version_output) {
        format!("{}.{}.{}", &caps[1], &caps[2], &caps[3])
    } else {
        return Err(format!(
            "Could not parse Python version: {}",
            version_output
        ));
    };

    // Parse minimum version requirement
    let min_parts: Vec<&str> = min_version.split('.').collect();
    let version_parts: Vec<&str> = version_str.split('.').collect();

    if min_parts.len() < 2 || version_parts.len() < 2 {
        return Err("Invalid version format".to_string());
    }

    let min_major: u32 = min_parts[0].parse().unwrap_or(0);
    let min_minor: u32 = min_parts[1].parse().unwrap_or(0);
    let ver_major: u32 = version_parts[0].parse().unwrap_or(0);
    let ver_minor: u32 = version_parts[1].parse().unwrap_or(0);

    if ver_major > min_major || (ver_major == min_major && ver_minor >= min_minor) {
        Ok((version_str, python_path))
    } else {
        Err(format!(
            "Python version {} is required, but found {}. Please install Python {} or higher",
            min_version, version_str, min_version
        ))
    }
}

/// Create project directory structure
pub fn create_project_structure(root: &Path) -> Result<(), String> {
    // No `src/`: Odoo's source lives in the shared store, not in the project.
    let dirs = vec![
        "custom_addons",
        "docs",
        "external_addons",
        "scripts",
        ".testing",
    ];

    for dir in dirs {
        let dir_path = root.join(dir);
        fs::create_dir_all(&dir_path)
            .map_err(|e| format!("Failed to create directory {}: {}", dir, e))?;
    }

    Ok(())
}

/// Generate file content from template with variable substitution
pub fn generate_from_template(template: &str, vars: &HashMap<String, String>) -> String {
    let mut result = template.to_string();

    for (key, value) in vars {
        let placeholder = format!("{{{{{}}}}}", key);
        result = result.replace(&placeholder, value);
    }

    result
}

/// Get command version (if available)
pub fn get_command_version(cmd: &str) -> Result<String, String> {
    let output = Command::new(cmd)
        .arg("--version")
        .output()
        .map_err(|e| format!("Failed to execute {}: {}", cmd, e))?;

    if !output.status.success() {
        return Err(format!("Failed to get {} version", cmd));
    }

    let version = String::from_utf8_lossy(&output.stdout);
    Ok(version.trim().to_string())
}

/// Check if a system package is installed (Linux only)
pub fn check_system_package(package: &str) -> bool {
    if detect_os() != "linux" {
        return false;
    }

    // Try different package managers
    let package_managers = vec![
        ("dpkg", vec!["-l", package]),
        ("rpm", vec!["-q", package]),
        ("pacman", vec!["-Q", package]),
    ];

    for (pm, args) in package_managers {
        if which::which(pm).is_ok() {
            let output = Command::new(pm).args(&args).output();

            if let Ok(output) = output {
                if output.status.success() {
                    return true;
                }
            }
        }
    }

    false
}

/// Initialize Git repository
pub fn init_git_repo(path: &Path) -> Result<(), String> {
    let status = Command::new("git")
        .arg("init")
        .current_dir(path)
        .status()
        .map_err(|e| format!("Failed to initialize Git repository: {}", e))?;

    if !status.success() {
        return Err("Git init failed".to_string());
    }

    Ok(())
}

/// Create a Python virtual environment at `venv_path` (no-op when it exists).
pub fn create_venv(venv_path: &Path, python: &str) -> Result<(), String> {
    if venv_python(venv_path).exists() {
        return Ok(());
    }
    if venv_path.exists() {
        return Err(format!(
            "{} exists but has no Python interpreter (a broken or foreign virtualenv); remove it and retry",
            venv_path.display()
        ));
    }
    if let Some(parent) = venv_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }

    let status = Command::new(python)
        .arg("-m")
        .arg("venv")
        .arg(venv_path)
        .status()
        .map_err(|e| format!("Failed to create virtual environment: {}", e))?;

    if !status.success() {
        return Err("Failed to create virtual environment".to_string());
    }

    Ok(())
}

/// Extract Odoo from ZIP file
pub fn extract_odoo_from_zip(zip_path: &Path, target_path: &Path) -> Result<(), String> {
    if !zip_path.exists() {
        return Err(format!("ZIP file not found: {}", zip_path.display()));
    }

    // Validate ZIP before attempting extraction
    if !validate_zip_file(zip_path)? {
        return Err(format!(
            "ZIP file is invalid or corrupted: {}",
            zip_path.display()
        ));
    }

    // Create target directory
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create target directory: {}", e))?;
    }

    // Extract using unzip command (more reliable than Rust zip crate)
    let extract_dir = target_path.parent().ok_or("Invalid target path")?;

    let output = Command::new("unzip")
        .arg("-q") // Quiet mode
        .arg("-o") // Overwrite files
        .arg(zip_path)
        .arg("-d")
        .arg(extract_dir)
        .output()
        .map_err(|e| format!("Failed to extract ZIP (unzip not found?): {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to extract ZIP file: {}", stderr.trim()));
    }

    // The extracted directory will be odoo-{version}, we need to rename it
    let extracted_dir = extract_dir.join(format!(
        "odoo-{}",
        zip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .replace("odoo-", "")
    ));

    if extracted_dir.exists() && extracted_dir != target_path {
        // Move/rename to target path
        if target_path.exists() {
            fs::remove_dir_all(target_path)
                .map_err(|e| format!("Failed to remove existing target: {}", e))?;
        }
        fs::rename(&extracted_dir, target_path)
            .map_err(|e| format!("Failed to rename extracted directory: {}", e))?;
    }

    Ok(())
}

/// Validate ZIP file by checking signature and size
pub fn validate_zip_file(zip_path: &Path) -> Result<bool, String> {
    use std::io::Read;

    // Check file size (should be at least 1MB)
    let metadata =
        fs::metadata(zip_path).map_err(|e| format!("Failed to read ZIP metadata: {}", e))?;
    if metadata.len() < 1_000_000 {
        return Ok(false);
    }

    // Check ZIP signature
    let mut file =
        fs::File::open(zip_path).map_err(|e| format!("Failed to open ZIP file: {}", e))?;
    let mut buffer = [0u8; 4];
    if file.read_exact(&mut buffer).is_err() {
        return Ok(false);
    }

    // Verify ZIP signature (PK\x03\x04 or PK\x05\x06)
    let is_valid = buffer.starts_with(b"PK\x03\x04") || buffer.starts_with(b"PK\x05\x06");
    Ok(is_valid)
}

/// Get Odoo ZIP file path for a version
pub fn get_odoo_zip_path(version: &str) -> PathBuf {
    let mut zip_path = PathBuf::from(".testing/odoo-zips");
    zip_path.push(format!("odoo-{}.zip", version));
    zip_path
}

/// Collect all directories under `root` that have at least one direct child with __manifest__.py.
/// This allows nested layouts (e.g. custom_addons/company/team/module_x) to be found by Odoo.
fn addon_root_dirs_under(root: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    if !root.exists() || !root.is_dir() {
        return result;
    }
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return result,
    };
    let has_direct_addon = entries
        .filter_map(|e| e.ok())
        .any(|e| e.path().is_dir() && e.path().join("__manifest__.py").exists());
    if has_direct_addon {
        result.push(root.to_path_buf());
    }
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return result,
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        // Dot-directories hold tooling state (.git, pre-commit's .cache with its own
        // test addons), never addons Odoo should load.
        if p.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            result.extend(addon_root_dirs_under(&p));
        }
    }
    result
}

/// Direct children of external_addons that contain at least one addon (parent folders only).
/// Odoo will scan each of these and find addons inside (e.g. external_addons/dms, external_addons/knowledge).
pub fn external_addons_dirs_with_manifest(project_root: &Path) -> Result<Vec<PathBuf>, String> {
    let external = project_root.join("external_addons");
    if !external.exists() {
        return Ok(Vec::new());
    }
    let mut dirs = addon_root_dirs_under(&external);
    dirs.sort();
    Ok(dirs)
}

/// Recursively collect addon directories (those that contain `__manifest__.py`).
/// Does not descend into a directory that is itself an addon.
fn collect_addon_modules_under(
    root: &Path,
    acc: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    if !root.exists() || !root.is_dir() {
        return Ok(());
    }
    if root.join("__manifest__.py").exists() {
        let name = root
            .file_name()
            .ok_or_else(|| format!("Invalid module path: {}", root.display()))?
            .to_string_lossy()
            .into_owned();
        acc.push((name, root.to_path_buf()));
        return Ok(());
    }
    let entries =
        fs::read_dir(root).map_err(|e| format!("Failed to read directory {:?}: {}", root, e))?;
    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            collect_addon_modules_under(&p, acc)?;
        }
    }
    Ok(())
}

/// All addons under `custom_addons`.
/// Sorted by technical name. Errors if two different paths share the same addon name.
pub fn project_addon_modules(project_root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let root = project_root
        .canonicalize()
        .map_err(|e| format!("Failed to canonicalize project root: {}", e))?;
    let mut raw: Vec<(String, PathBuf)> = Vec::new();
    let custom = root.join("custom_addons");
    if custom.exists() {
        collect_addon_modules_under(&custom, &mut raw)?;
    }
    let mut by_name: HashMap<String, PathBuf> = HashMap::new();
    for (name, path) in raw {
        if let Some(existing) = by_name.get(&name) {
            return Err(format!(
                "Duplicate addon technical name {:?}: {} and {}",
                name,
                existing.display(),
                path.display()
            ));
        }
        by_name.insert(name, path);
    }
    let mut pairs: Vec<_> = by_name.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(pairs)
}

/// Build addons_path: only directories that exist (Odoo rejects non-existent paths).
/// Includes custom_addons (and subdirs with modules), external_addons (and subdirs),
/// the repos listed in `.odx.toml`, and the `addons` directory of the resolved Odoo source (shared store by default).
pub fn build_addons_path(project_root: &Path) -> Result<String, String> {
    let external_dirs = external_addons_dirs_with_manifest(project_root)?;

    let root = project_root
        .canonicalize()
        .map_err(|e| format!("Failed to canonicalize project root: {}", e))?;

    let mut parts = Vec::new();

    let custom = root.join("custom_addons");
    let mut custom_dirs = addon_root_dirs_under(&custom);
    custom_dirs.sort();
    for d in &custom_dirs {
        let abs = d
            .canonicalize()
            .map_err(|e| format!("Failed to canonicalize {:?}: {}", d, e))?;
        parts.push(abs.to_string_lossy().into_owned());
    }

    for d in &external_dirs {
        let abs = d
            .canonicalize()
            .map_err(|e| format!("Failed to canonicalize {:?}: {}", d, e))?;
        parts.push(abs.to_string_lossy().into_owned());
    }

    for (repo, path) in odoo_source::project_repos(project_root)? {
        if !path.is_dir() {
            return Err(format!(
                "Repo '{}' not found at {}. Run 'odx install' to fetch it.",
                repo.name,
                path.display()
            ));
        }
        let mut dirs = addon_root_dirs_under(&path);
        dirs.sort();
        for d in &dirs {
            let abs = d
                .canonicalize()
                .map_err(|e| format!("Failed to canonicalize {:?}: {}", d, e))?;
            parts.push(abs.to_string_lossy().into_owned());
        }
    }

    // Odoo core's addons come from wherever the source was resolved to. A project
    // without a resolvable source can still build an addons path for its own modules;
    // a missing store is reported by `require_odoo_bin`, not here.
    if let Ok(source) = odoo_source::resolve(project_root) {
        let odoo_addons = source.addons_dir();
        if odoo_addons.exists() {
            let abs = odoo_addons
                .canonicalize()
                .map_err(|e| format!("Failed to canonicalize {:?}: {}", odoo_addons, e))?;
            parts.push(abs.to_string_lossy().into_owned());
        }
    }

    if parts.is_empty() {
        return Err("No valid addons directories found (custom_addons, external_addons subdirs, or the Odoo source addons directory)".to_string());
    }

    Ok(parts.join(","))
}

/// Ensure odoo.conf.local exists (create from odoo.conf if not) and refresh addons_path
/// with external_addons subdirs that have __manifest__.py.
/// Make sure `odoo.conf.local` exists and its `addons_path` matches the project's
/// current addon layout. Returns the `addons_path` that was written so callers can
/// pass it on the command line without rebuilding it (a directory scan plus a
/// `canonicalize()` per addon root).
pub fn ensure_odoo_conf_local(project_root: &Path) -> Result<String, String> {
    let local_path = project_root.join("odoo.conf.local");
    let base_path = project_root.join("odoo.conf");

    if !base_path.exists() {
        return Err("odoo.conf not found. Run from project root.".to_string());
    }

    if !local_path.exists() {
        fs::copy(&base_path, &local_path)
            .map_err(|e| format!("Failed to create odoo.conf.local: {}", e))?;
    }

    let addons_path = build_addons_path(project_root)?;
    let content = fs::read_to_string(&local_path)
        .map_err(|e| format!("Failed to read odoo.conf.local: {}", e))?;

    let addons_re = Regex::new(r"^(\s*addons_path\s*=\s*).*").unwrap();
    let mut updated = false;
    let new_content: String = content
        .lines()
        .map(|line| {
            if let Some(cap) = addons_re.captures(line) {
                updated = true;
                format!("{}{}", &cap[1], addons_path)
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    if !updated {
        return Err("addons_path line not found in odoo.conf.local".to_string());
    }

    let out = if new_content.ends_with('\n') {
        new_content
    } else {
        format!("{}\n", new_content)
    };
    fs::write(&local_path, out).map_err(|e| format!("Failed to write odoo.conf.local: {}", e))?;

    Ok(addons_path)
}

/// Detect the Odoo version this project runs: read it from the resolved source when
/// available, otherwise fall back to what the project pinned in `.odx.toml`.
pub fn detect_odoo_version(project_root: &Path) -> Result<String, String> {
    if let Ok(source) = odoo_source::resolve(project_root) {
        if let Some(version) = odoo_source::version_from_checkout(&source.path) {
            return Ok(version);
        }
    }
    odoo_source::project_version(project_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_addon_modules_finds_nested_custom_addons() {
        let tmp =
            std::env::temp_dir().join(format!("odx-project-addon-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("custom_addons/org/my_module")).unwrap();
        fs::write(
            tmp.join("custom_addons/org/my_module/__manifest__.py"),
            "{}",
        )
        .unwrap();

        let pairs = project_addon_modules(&tmp).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0, "my_module");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn addons_path_includes_repos_and_skips_dot_dirs() {
        let tmp = std::env::temp_dir().join(format!("odx_repos_path_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let repo = tmp.join("vendor/web");
        fs::create_dir_all(repo.join("web_widget")).unwrap();
        fs::write(repo.join("web_widget/__manifest__.py"), "{}").unwrap();
        // pre-commit leaves addon-shaped test fixtures under .cache
        fs::create_dir_all(repo.join(".cache/pre-commit/test_repo/fake")).unwrap();
        fs::write(
            repo.join(".cache/pre-commit/test_repo/fake/__manifest__.py"),
            "{}",
        )
        .unwrap();
        fs::write(
            tmp.join(".odx.toml"),
            // A version no store holds, so the real store's core addons stay out of it.
            "[odoo]\nversion = \"99.0\"\n\n[[repos]]\nname = \"web\"\npath = \"vendor/web\"\n",
        )
        .unwrap();

        let path = build_addons_path(&tmp).unwrap();

        let repo_abs = repo.canonicalize().unwrap();
        assert_eq!(path, repo_abs.to_string_lossy());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn addons_path_reports_a_missing_repo() {
        let tmp = std::env::temp_dir().join(format!("odx_repos_missing_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join(".odx.toml"),
            "[odoo]\nversion = \"17.0\"\n\n[[repos]]\nname = \"web\"\npath = \"vendor/web\"\n",
        )
        .unwrap();

        let err = build_addons_path(&tmp).unwrap_err();

        assert!(err.contains("odx install"), "err was: {err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn venv_dir_follows_shared_venv_setting() {
        let tmp = std::env::temp_dir().join(format!("odx_venv_dir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        fs::write(tmp.join(".odx.toml"), "[odoo]\nversion = \"18.0\"\n").unwrap();
        assert_eq!(venv_dir(&tmp), tmp.join(".venv"));

        fs::write(
            tmp.join(".odx.toml"),
            "[odoo]\nversion = \"18.0\"\n\n[python]\nshared_venv = true\n",
        )
        .unwrap();
        assert_eq!(venv_dir(&tmp), odoo_source::shared_venv_for("18.0"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn project_addon_modules_duplicate_name_errors() {
        let tmp = std::env::temp_dir().join(format!("odx-dup-addon-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("custom_addons/org_a/a_dup")).unwrap();
        fs::write(tmp.join("custom_addons/org_a/a_dup/__manifest__.py"), "{}").unwrap();
        fs::create_dir_all(tmp.join("custom_addons/org_b/a_dup")).unwrap();
        fs::write(tmp.join("custom_addons/org_b/a_dup/__manifest__.py"), "{}").unwrap();

        let err = project_addon_modules(&tmp).unwrap_err();
        assert!(
            err.contains("Duplicate addon technical name"),
            "unexpected error: {}",
            err
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_project_root_succeeds_with_compose_only() {
        let tmp = std::env::temp_dir().join(format!("odx-root-compose-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("compose.yml"), "services: {}\n").unwrap();

        let root = find_project_root_from(&tmp);

        assert_eq!(root.unwrap(), tmp);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_project_root_succeeds_with_compose_yaml() {
        let tmp = std::env::temp_dir().join(format!("odx-root-yaml-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("compose.yaml"), "services: {}\n").unwrap();

        let root = find_project_root_from(&tmp);

        assert_eq!(root.unwrap(), tmp);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_project_root_fails_without_compose() {
        let tmp = std::env::temp_dir().join(format!("odx-root-none-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let err = find_project_root_from(&tmp).unwrap_err();

        assert!(err.contains("compose.yml") || err.contains("compose.yaml"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn validate_db_name_accepts_alnum_and_underscore() {
        assert!(validate_db_name("my_db").is_ok());
        assert!(validate_db_name("test_odoo_123").is_ok());
    }

    #[test]
    fn validate_db_name_rejects_empty_and_special_chars() {
        assert!(validate_db_name("").is_err());
        assert!(validate_db_name("my-db").is_err());
        assert!(validate_db_name("my db; drop table").is_err());
    }

    #[test]
    fn require_odoo_bin_errors_when_missing() {
        let tmp = std::env::temp_dir().join(format!("odx-odoo-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let err = require_odoo_bin(&tmp).unwrap_err();
        assert!(err.contains("odx install"), "err was: {err}");
        assert!(err.contains(".odx.toml"), "err was: {err}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_new_log_lines_returns_appended_content() {
        let tmp = std::env::temp_dir().join(format!("odx-log-tail-{}", std::process::id()));
        fs::write(&tmp, b"line1\n").unwrap();
        let mut offset = 0;
        let lines = read_new_log_lines(&tmp, &mut offset).unwrap();
        assert_eq!(lines, vec!["line1".to_string()]);
        fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        fs::write(&tmp, b"line1\nline2\n").unwrap();
        // rewrite full file for simple test
        fs::write(&tmp, b"line1\nline2\n").unwrap();
        offset = 0;
        let all = read_new_log_lines(&tmp, &mut offset).unwrap();
        assert_eq!(all, vec!["line1", "line2"]);
        offset = 0;
        fs::write(&tmp, b"line1\nline2\nline3\n").unwrap();
        let _ = read_new_log_lines(&tmp, &mut offset).unwrap();
        let more = read_new_log_lines(&tmp, &mut offset).unwrap();
        assert!(more.is_empty());
        let _ = fs::remove_file(&tmp);
    }
}
