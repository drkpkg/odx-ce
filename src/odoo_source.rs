//! Where Odoo's source lives, and the shared store that holds it.
//!
//! Projects do not carry their own copy of Odoo any more: a checkout is ~1.2 GB and
//! 40k files, so N projects on the same version used to cost N x 1.2 GB and N clones
//! of github.com/odoo/odoo. Instead odx keeps one checkout per version under
//! `~/.cache/odx/odoo/<version>` and points `odoo-bin`, `--addons-path` and friends at
//! it.
//!
//! Resolution is deliberately layered so nothing breaks under people's feet:
//! 1. `ODX_ODOO_PATH` — explicit override (CI, a custom checkout).
//! 2. `path` in the project's `.odx.toml`.
//! 3. `src/odoo` inside the project — projects created before the store still work.
//! 4. the store entry for the project's version.
//!
//! The same idea covers the rest of what a project needs per version: addon repos
//! shared by several projects (OCA, enterprise, ...) live once in
//! `~/.cache/odx/repos/<version>/<name>`, and projects can opt into one virtualenv per
//! version in `~/.cache/odx/venvs/<version>` instead of a private `.venv`.

use crate::ui::Ui;
use crate::utils::execute_command;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Project metadata file, committed with the project.
pub const PROJECT_CONFIG: &str = ".odx.toml";
const STORE_ENV: &str = "ODX_ODOO_STORE";
const REPOS_ENV: &str = "ODX_REPOS_STORE";
const VENVS_ENV: &str = "ODX_VENV_STORE";
const PATH_ENV: &str = "ODX_ODOO_PATH";
const ODOO_REPO: &str = "https://github.com/odoo/odoo.git";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `ODX_ODOO_PATH`, or `path` pinned in `.odx.toml`.
    Override,
    /// A pre-store project that still has its own `src/odoo` checkout.
    InProject,
    /// The shared store.
    Store,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Override => "override",
            Origin::InProject => "in-project (legacy)",
            Origin::Store => "shared store",
        }
    }
}

#[derive(Debug, Clone)]
pub struct OdooSource {
    pub path: PathBuf,
    pub version: String,
    pub origin: Origin,
}

impl OdooSource {
    pub fn odoo_bin(&self) -> PathBuf {
        self.path.join("odoo-bin")
    }

    pub fn addons_dir(&self) -> PathBuf {
        self.path.join("addons")
    }

    pub fn requirements(&self) -> PathBuf {
        self.path.join("requirements.txt")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub odoo: OdooConfig,
    #[serde(default, skip_serializing_if = "PythonConfig::is_default")]
    pub python: PythonConfig,
    /// Addon repos this project uses besides its own `custom_addons`/`external_addons`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<RepoConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PythonConfig {
    /// Use the virtualenv shared by every project on this Odoo version instead of `.venv`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_venv: bool,
}

impl PythonConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    /// Directory name in the repo store, e.g. "web" or "enterprise".
    pub name: String,
    /// Where to clone it from when it is missing. Without it the checkout has to be put
    /// in place by hand (enterprise without access to the repo, a zip, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Branch to clone; defaults to the project's Odoo version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Explicit location (relative to the project root) instead of the repo store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OdooConfig {
    /// Odoo series this project targets, e.g. "18.0".
    #[serde(default)]
    pub version: String,
    /// Absolute path to a specific checkout, instead of the shared store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Root of the shared store. `ODX_ODOO_STORE` overrides it (used by the integration
/// tests so they never touch a developer's real store).
pub fn store_root() -> PathBuf {
    if let Ok(p) = std::env::var(STORE_ENV) {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("odx")
        .join("odoo")
}

pub fn store_path_for(version: &str) -> PathBuf {
    store_root().join(version)
}

fn cache_root(env: &str, leaf: &str) -> PathBuf {
    if let Ok(p) = std::env::var(env) {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("odx")
        .join(leaf)
}

/// Root of the shared addon repos (`ODX_REPOS_STORE` overrides it).
pub fn repos_root() -> PathBuf {
    cache_root(REPOS_ENV, "repos")
}

/// Root of the per-version virtualenvs (`ODX_VENV_STORE` overrides it).
pub fn venvs_root() -> PathBuf {
    cache_root(VENVS_ENV, "venvs")
}

pub fn shared_venv_for(version: &str) -> PathBuf {
    venvs_root().join(version)
}

const AGENT_SETTINGS: &str = ".claude/settings.json";

fn agent_dirs(settings: &serde_json::Value) -> Vec<String> {
    settings
        .pointer("/permissions/additionalDirectories")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `.claude/settings.json` lets agents read `dir`. The store sits outside the
/// project, and agent tools refuse paths outside the working directory unless declared.
pub fn agent_access_granted(project_root: &Path, dir: &Path) -> bool {
    fs::read_to_string(project_root.join(AGENT_SETTINGS))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .map(|v| agent_dirs(&v).iter().any(|d| Path::new(d) == dir))
        .unwrap_or(false)
}

/// Add `dirs` to `permissions.additionalDirectories` in `.claude/settings.json`, creating
/// the file when missing and keeping whatever else it holds. Returns whether it changed.
pub fn grant_agent_access(project_root: &Path, dirs: &[PathBuf]) -> Result<bool, String> {
    let path = project_root.join(AGENT_SETTINGS);
    let mut settings: serde_json::Value = match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))?,
        Err(_) => serde_json::json!({}),
    };
    let existing = agent_dirs(&settings);
    let missing: Vec<String> = dirs
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .filter(|d| !existing.iter().any(|e| Path::new(e) == Path::new(d)))
        .collect();
    if missing.is_empty() {
        return Ok(false);
    }

    let root = settings
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let perms = root
        .entry("permissions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("{}: 'permissions' is not an object", path.display()))?;
    let list = perms
        .entry("additionalDirectories")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(|| {
            format!(
                "{}: 'permissions.additionalDirectories' is not a list",
                path.display()
            )
        })?;
    list.extend(missing.into_iter().map(serde_json::Value::String));

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    let body = serde_json::to_string_pretty(&settings)
        .map_err(|e| format!("Failed to serialize {}: {}", path.display(), e))?;
    fs::write(&path, body + "\n")
        .map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
    Ok(true)
}

/// Where a repo of this project lives: its pinned `path`, or the repo store entry for
/// the project's version.
pub fn repo_path(project_root: &Path, version: &str, repo: &RepoConfig) -> PathBuf {
    match &repo.path {
        Some(p) => project_root.join(p),
        None => repos_root().join(version).join(&repo.name),
    }
}

/// A repo name becomes a directory under the repo store, so it must be one plain path
/// component: anything else could escape the store or alias the whole version directory.
pub fn validate_repo_name(name: &str) -> Result<(), String> {
    let plain = !name.trim().is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && name.trim() == name;
    if plain {
        Ok(())
    } else {
        Err(format!(
            "Invalid repo name '{}': use a single directory name such as 'web' or 'server-tools'",
            name
        ))
    }
}

/// The project's repos with their resolved locations.
pub fn project_repos(project_root: &Path) -> Result<Vec<(RepoConfig, PathBuf)>, String> {
    let Some(cfg) = read_project_config(project_root)? else {
        return Ok(Vec::new());
    };
    if cfg.repos.is_empty() {
        return Ok(Vec::new());
    }
    for repo in &cfg.repos {
        validate_repo_name(&repo.name).map_err(|e| format!("{} (in {})", e, PROJECT_CONFIG))?;
    }
    let version = project_version(project_root)?;
    Ok(cfg
        .repos
        .into_iter()
        .map(|r| {
            let path = repo_path(project_root, &version, &r);
            (r, path)
        })
        .collect())
}

/// A repo counts as present when its directory has something in it; an empty directory
/// (an uninitialized submodule, a placeholder) is treated as missing.
pub fn repo_present(path: &Path) -> bool {
    fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// Clone a repo into its location unless it is already there. A store checkout that
/// already exists is shared with other projects, so it must come from the same url.
pub fn ensure_repo(ui: &Ui, version: &str, repo: &RepoConfig, path: &Path) -> Result<(), String> {
    if repo_present(path) {
        if repo.path.is_none() {
            check_shared_checkout(ui, version, repo, path)?;
        }
        return Ok(());
    }
    let Some(url) = repo.url.as_deref() else {
        return Err(format!(
            "Repo '{}' is missing at {} and has no url to clone it from; put the checkout there by hand.",
            repo.name,
            path.display()
        ));
    };
    let branch = repo.branch.as_deref().unwrap_or(version);
    clone_atomic(
        ui,
        url,
        branch,
        path,
        &format!("{} ({})", repo.name, branch),
        repo_present,
    )
}

fn git_output(path: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `https://github.com/OCA/web.git`, `git@github.com:OCA/web` and
/// `ssh://git@github.com/OCA/web/` all name the same repo.
fn normalize_git_url(url: &str) -> String {
    let mut s = url.trim().to_ascii_lowercase();
    if let Some(i) = s.find("://") {
        s = s[i + 3..].to_string();
    }
    if let Some(i) = s.find('@') {
        if !s[..i].contains('/') {
            s = s[i + 1..].to_string();
        }
    }
    s = s.replacen(':', "/", 1);
    let s = s.trim_end_matches('/');
    s.strip_suffix(".git").unwrap_or(s).to_string()
}

/// Two projects may list the same repo name with different sources. The store keeps one
/// checkout per name, so refuse to reuse a checkout from another url instead of silently
/// running the wrong code, and point out a branch that differs from the configured one.
fn check_shared_checkout(
    ui: &Ui,
    version: &str,
    repo: &RepoConfig,
    path: &Path,
) -> Result<(), String> {
    if let Some(url) = repo.url.as_deref() {
        if let Some(origin) = git_output(path, &["remote", "get-url", "origin"]) {
            if normalize_git_url(&origin) != normalize_git_url(url) {
                return Err(format!(
                    "The shared checkout {} comes from {}, but this project wants '{}' from {}. \
                     Give it a different name (odx repo add <other-name> --url ...) or pin a \
                     project-relative path.",
                    path.display(),
                    origin,
                    repo.name,
                    url
                ));
            }
        }
    }
    let wanted = repo.branch.as_deref().unwrap_or(version);
    if let Some(head) = git_output(path, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        if head != "HEAD" && head != wanted {
            ui.warn(format!(
                "Shared checkout {} is on branch '{}', this project expects '{}'.",
                path.display(),
                head,
                wanted
            ));
        }
    }
    Ok(())
}

/// `git clone --depth 1` into a scratch directory next to `target`, then rename it into
/// place, so an interrupted or failed clone (GitHub hangs up more often than you would
/// like) can never leave a half-populated tree that later runs would treat as usable.
fn clone_atomic(
    ui: &Ui,
    url: &str,
    branch: &str,
    target: &Path,
    label: &str,
    is_valid: fn(&Path) -> bool,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("Invalid clone target {}", target.display()))?;
    // An empty directory is just in the way; anything else that is not a valid checkout
    // is someone's data, so stop rather than clone over or around it.
    if target.exists() && fs::remove_dir(target).is_err() {
        return Err(format!(
            "{} exists but is not a usable {} checkout; remove it and retry.",
            target.display(),
            label
        ));
    }
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    let leaf = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staging = parent.join(format!(".incoming-{}-{}", leaf, std::process::id()));
    let _ = fs::remove_dir_all(&staging);

    let sp = ui.spinner(format!("Fetching {} into the shared store...", label));
    let result = execute_command(
        "git",
        &[
            "clone",
            "--branch",
            branch,
            "--depth",
            "1",
            url,
            staging.to_string_lossy().as_ref(),
        ],
        Some(parent),
    );
    sp.finish_and_clear();

    if let Err(e) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("Failed to fetch {}: {}", label, e));
    }

    match fs::rename(&staging, target) {
        Ok(()) => {}
        Err(_) if is_valid(target) => {
            // Another odx populated it while we were cloning; theirs is as good as ours.
            let _ = fs::remove_dir_all(&staging);
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "Failed to move the fetched {} into {}: {}",
                label,
                target.display(),
                e
            ));
        }
    }

    ui.info(format!("{} is in the store: {}", label, target.display()));
    Ok(())
}

fn is_checkout(path: &Path) -> bool {
    path.join("odoo-bin").exists()
}

pub fn read_project_config(project_root: &Path) -> Result<Option<ProjectConfig>, String> {
    let path = project_root.join(PROJECT_CONFIG);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    toml::from_str(&raw)
        .map(Some)
        .map_err(|e| format!("Failed to parse {}: {}", path.display(), e))
}

pub fn write_project_config(project_root: &Path, version: &str) -> Result<(), String> {
    let cfg = ProjectConfig {
        odoo: OdooConfig {
            version: version.to_string(),
            path: None,
        },
        ..Default::default()
    };
    save_project_config(project_root, &cfg)
}

pub fn save_project_config(project_root: &Path, cfg: &ProjectConfig) -> Result<(), String> {
    let body = toml::to_string_pretty(cfg)
        .map_err(|e| format!("Failed to serialize {}: {}", PROJECT_CONFIG, e))?;
    let contents = format!(
        "# odx project metadata. The Odoo source itself is not stored in this project:\n\
         # odx keeps one checkout per version in a shared store (see 'odx store path').\n\
         # Set odoo.path to use a specific checkout instead.\n\n{}",
        body
    );
    let path = project_root.join(PROJECT_CONFIG);
    fs::write(&path, contents).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

/// Which Odoo series this project targets, without needing the source to be present.
pub fn project_version(project_root: &Path) -> Result<String, String> {
    if let Some(cfg) = read_project_config(project_root)? {
        if !cfg.odoo.version.trim().is_empty() {
            return Ok(cfg.odoo.version);
        }
    }
    // Pre-store project: the version can still be read from its own checkout.
    let legacy = project_root.join("src/odoo");
    if is_checkout(&legacy) {
        if let Some(v) = version_from_checkout(&legacy) {
            return Ok(v);
        }
    }
    Err(format!(
        "Odoo version unknown for this project: set it in {} (e.g. [odoo] version = \"18.0\"), \
         then run 'odx install' to fetch it into the store.",
        PROJECT_CONFIG
    ))
}

/// Resolve the Odoo source for a project. See the module docs for the order.
pub fn resolve(project_root: &Path) -> Result<OdooSource, String> {
    if let Ok(p) = std::env::var(PATH_ENV) {
        if !p.trim().is_empty() {
            let path = PathBuf::from(p);
            if !is_checkout(&path) {
                return Err(format!(
                    "{} points at {}, which is not an Odoo checkout (no odoo-bin)",
                    PATH_ENV,
                    path.display()
                ));
            }
            let version = version_from_checkout(&path).unwrap_or_else(|| "unknown".to_string());
            return Ok(OdooSource {
                path,
                version,
                origin: Origin::Override,
            });
        }
    }

    let cfg = read_project_config(project_root)?;

    if let Some(pinned) = cfg.as_ref().and_then(|c| c.odoo.path.clone()) {
        let path = PathBuf::from(pinned);
        if !is_checkout(&path) {
            return Err(format!(
                "{} pins odoo.path = {}, which is not an Odoo checkout (no odoo-bin)",
                PROJECT_CONFIG,
                path.display()
            ));
        }
        let version = version_from_checkout(&path)
            .or_else(|| cfg.as_ref().map(|c| c.odoo.version.clone()))
            .unwrap_or_else(|| "unknown".to_string());
        return Ok(OdooSource {
            path,
            version,
            origin: Origin::Override,
        });
    }

    let legacy = project_root.join("src/odoo");
    if is_checkout(&legacy) {
        let version = version_from_checkout(&legacy)
            .or_else(|| cfg.as_ref().map(|c| c.odoo.version.clone()))
            .unwrap_or_else(|| "unknown".to_string());
        return Ok(OdooSource {
            path: legacy,
            version,
            origin: Origin::InProject,
        });
    }

    let version = project_version(project_root)?;
    let path = store_path_for(&version);
    if !is_checkout(&path) {
        return Err(format!(
            "Odoo {} is not in the store yet ({}). Run 'odx install' to fetch it.",
            version,
            path.display()
        ));
    }
    Ok(OdooSource {
        path,
        version,
        origin: Origin::Store,
    })
}

/// Make sure the store holds this version, cloning it once if not. Returns its path.
pub fn ensure_in_store(ui: &Ui, version: &str) -> Result<PathBuf, String> {
    let target = store_path_for(version);
    if is_checkout(&target) {
        return Ok(target);
    }

    clone_atomic(
        ui,
        ODOO_REPO,
        version,
        &target,
        &format!("Odoo {}", version),
        is_checkout,
    )?;
    Ok(target)
}

/// Versions currently in the store, sorted.
pub fn list_store() -> Vec<(String, PathBuf)> {
    let root = store_root();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, path)| !name.starts_with('.') && is_checkout(path))
        .collect();
    out.sort();
    out
}

pub fn remove_from_store(version: &str) -> Result<PathBuf, String> {
    let path = store_path_for(version);
    if !path.exists() {
        return Err(format!("Odoo {} is not in the store", version));
    }
    fs::remove_dir_all(&path).map_err(|e| format!("Failed to remove {}: {}", path.display(), e))?;
    Ok(path)
}

/// Read the series from a checkout (release.py, then the package __init__).
pub fn version_from_checkout(path: &Path) -> Option<String> {
    let release_py = path.join("odoo/release.py");
    if let Ok(content) = fs::read_to_string(&release_py) {
        if let Some(v) = parse_version(&content) {
            return Some(v);
        }
    }
    let init_py = path.join("odoo/__init__.py");
    if let Ok(content) = fs::read_to_string(&init_py) {
        if let Some(v) = parse_version(&content) {
            return Some(v);
        }
    }
    None
}

fn parse_version(content: &str) -> Option<String> {
    let re = regex::Regex::new(r"version_info\s*=\s*\((\d+),\s*(\d+)").ok()?;
    if let Some(caps) = re.captures(content) {
        return Some(format!("{}.{}", &caps[1], &caps[2]));
    }
    let re2 = regex::Regex::new(r#"version\s*=\s*['"](\d+)\.(\d+)"#).ok()?;
    let caps = re2.captures(content)?;
    Some(format!("{}.{}", &caps[1], &caps[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "odx-source-{}-{}-{:?}",
            label,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Minimal thing that passes for an Odoo checkout.
    fn fake_checkout(path: &Path, version: &str) {
        fs::create_dir_all(path.join("odoo")).unwrap();
        fs::create_dir_all(path.join("addons")).unwrap();
        fs::write(path.join("odoo-bin"), "#!/usr/bin/env python3\n").unwrap();
        let (major, minor) = version.split_once('.').unwrap();
        fs::write(
            path.join("odoo/release.py"),
            format!("version_info = ({}, {}, 0, 'final', 0, '')\n", major, minor),
        )
        .unwrap();
    }

    #[test]
    fn project_config_round_trips() {
        let root = temp_root("config");

        write_project_config(&root, "18.0").unwrap();
        let cfg = read_project_config(&root).unwrap().unwrap();

        assert_eq!(cfg.odoo.version, "18.0");
        assert!(cfg.odoo.path.is_none());
        assert_eq!(project_version(&root).unwrap(), "18.0");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pinned_path_wins_over_the_store() {
        let root = temp_root("pinned");
        let elsewhere = root.join("custom-odoo");
        fake_checkout(&elsewhere, "17.0");

        fs::write(
            root.join(PROJECT_CONFIG),
            format!(
                "[odoo]\nversion = \"18.0\"\npath = \"{}\"\n",
                elsewhere.display()
            ),
        )
        .unwrap();

        let source = resolve(&root).unwrap();

        assert_eq!(source.origin, Origin::Override);
        assert_eq!(source.path, elsewhere);
        assert_eq!(source.version, "17.0", "version comes from the checkout");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_with_its_own_checkout_still_works() {
        // Projects created before the store keep a src/odoo; they must not break.
        let root = temp_root("legacy");
        let legacy = root.join("src/odoo");
        fake_checkout(&legacy, "17.0");

        let source = resolve(&root).unwrap();

        assert_eq!(source.origin, Origin::InProject);
        assert_eq!(source.path, legacy);
        assert_eq!(source.version, "17.0");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_store_entry_says_how_to_fix_it() {
        let root = temp_root("missing");
        // A version no real store holds: this test reads the developer's actual store.
        write_project_config(&root, "99.0").unwrap();

        let err = resolve(&root).unwrap_err();

        assert!(err.contains("99.0"), "err was: {err}");
        assert!(err.contains("odx install"), "err was: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn version_is_read_from_a_checkout() {
        let root = temp_root("version");
        let checkout = root.join("odoo");
        fake_checkout(&checkout, "18.0");

        assert_eq!(version_from_checkout(&checkout).as_deref(), Some("18.0"));
        assert_eq!(version_from_checkout(&root), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repos_and_shared_venv_round_trip() {
        let root = temp_root("repos");
        fs::write(
            root.join(PROJECT_CONFIG),
            "[odoo]\nversion = \"17.0\"\n\n[python]\nshared_venv = true\n\n\
             [[repos]]\nname = \"web\"\nurl = \"https://github.com/OCA/web.git\"\n\n\
             [[repos]]\nname = \"mine\"\npath = \"vendor/mine\"\n",
        )
        .unwrap();

        let cfg = read_project_config(&root).unwrap().unwrap();
        assert!(cfg.python.shared_venv);
        assert_eq!(cfg.repos.len(), 2);

        let repos = project_repos(&root).unwrap();
        assert_eq!(repos[0].1, repos_root().join("17.0").join("web"));
        assert_eq!(repos[1].1, root.join("vendor/mine"));

        save_project_config(&root, &cfg).unwrap();
        let again = read_project_config(&root).unwrap().unwrap();
        assert_eq!(again.repos, cfg.repos);
        assert!(again.python.shared_venv);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plain_config_does_not_grow_empty_sections() {
        let root = temp_root("plain");
        write_project_config(&root, "18.0").unwrap();

        let raw = fs::read_to_string(root.join(PROJECT_CONFIG)).unwrap();
        assert!(!raw.contains("[python]") && !raw.contains("repos"), "{raw}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_repo_without_url_says_where_to_put_it() {
        let root = temp_root("nourl");
        let repo = RepoConfig {
            name: "enterprise".to_string(),
            url: None,
            branch: None,
            path: None,
        };
        let target = root.join("enterprise");

        let err = ensure_repo(&Ui::new(Default::default()), "17.0", &repo, &target).unwrap_err();

        assert!(
            err.contains(&target.display().to_string()),
            "err was: {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repo_names_must_be_one_plain_directory() {
        for ok in ["web", "server-tools", "enterprise_17"] {
            assert!(validate_repo_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", " ", "..", ".hidden", "../x", "a/b", "a\\b", "c:", " web",
        ] {
            assert!(validate_repo_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_empty_repo_directory_counts_as_missing() {
        let root = temp_root("emptyrepo");
        let dir = root.join("web");
        fs::create_dir_all(&dir).unwrap();
        assert!(!repo_present(&dir));
        fs::write(dir.join("README.md"), "x").unwrap();
        assert!(repo_present(&dir));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_repo_matches_across_url_spellings() {
        let canonical = normalize_git_url("https://github.com/OCA/web.git");
        for same in [
            "https://github.com/OCA/web",
            "git@github.com:OCA/web.git",
            "ssh://git@github.com/OCA/web/",
        ] {
            assert_eq!(normalize_git_url(same), canonical, "{same}");
        }
        assert_ne!(
            normalize_git_url("git@github.com:client/web.git"),
            canonical
        );
    }

    #[test]
    fn a_non_checkout_in_the_store_is_not_cloned_around() {
        let root = temp_root("blocked");
        let target = root.join("18.0");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("leftover"), "x").unwrap();

        let err = clone_atomic(
            &Ui::new(Default::default()),
            "https://invalid.invalid/odoo.git",
            "18.0",
            &target,
            "Odoo 18.0",
            is_checkout,
        )
        .unwrap_err();

        assert!(err.contains("remove it"), "err was: {err}");
        assert!(target.join("leftover").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_access_is_merged_into_existing_settings() {
        let root = temp_root("agentgrant");
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(
            root.join(AGENT_SETTINGS),
            r#"{"model": "x", "permissions": {"allow": ["Bash(ls)"], "additionalDirectories": ["/a"]}}"#,
        )
        .unwrap();
        let b = PathBuf::from("/b");

        assert!(!agent_access_granted(&root, &b));
        assert!(grant_agent_access(&root, &[PathBuf::from("/a"), b.clone()]).unwrap());
        assert!(!grant_agent_access(&root, std::slice::from_ref(&b)).unwrap());
        assert!(agent_access_granted(&root, &b));

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(AGENT_SETTINGS)).unwrap()).unwrap();
        assert_eq!(v["model"], "x");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        assert_eq!(agent_dirs(&v), vec!["/a".to_string(), "/b".to_string()]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn store_layout_is_one_directory_per_version() {
        let root = store_path_for("18.0");
        assert!(root.ends_with("18.0"));
        assert_eq!(root.parent().unwrap(), store_root());
    }
}
