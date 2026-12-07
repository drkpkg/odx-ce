use crate::odoo_source::{self, RepoConfig};
use crate::ui::Ui;
use crate::utils::{
    create_venv, ensure_venv, execute_command, find_project_root, find_python_command,
    require_odoo_bin, resolve_python, venv_dir,
};
use std::fs;
use std::path::{Path, PathBuf};

pub fn execute(ui: &Ui, python_version: &str) -> Result<(), String> {
    let project_root = find_project_root()?;

    // This is what makes a freshly cloned project repo usable: it carries no Odoo
    // source, so fetch the version it pins into the shared store (a no-op when another
    // project already did).
    let version = odoo_source::project_version(&project_root)?;
    let odoo_path = odoo_source::ensure_in_store(ui, &version)?;

    let repos = odoo_source::project_repos(&project_root)?;
    for (repo, path) in &repos {
        odoo_source::ensure_repo(ui, &version, repo, path)?;
    }

    // A shared venv usually does not exist yet on a fresh machine, and a cloned project
    // never carries its .venv: create whichever this project uses.
    let venv = venv_dir(&project_root);
    if ensure_venv().is_err() {
        let python = resolve_python(python_version)?;
        create_venv(&venv, &python)?;
        ui.info(format!("Virtual environment created: {}", venv.display()));
    }
    ensure_venv()?;

    require_odoo_bin(&project_root)?;

    let python = find_python_command()?;

    let source = odoo_source::resolve(&project_root)?;
    ui.info(format!(
        "Odoo {} from {} ({})",
        source.version,
        source.path.display(),
        source.origin.label()
    ));
    let _ = odoo_path;

    let requirements = source.requirements();
    if !requirements.exists() {
        return Err(format!(
            "Requirements file not found: {}",
            requirements.display()
        ));
    }

    // Addon repos (OCA, client repos) declare their external Python dependencies in a
    // top-level requirements.txt; installing them in the same pip run lets the resolver
    // see Odoo's pins and theirs together.
    let addon_reqs = addon_requirements(&project_root, &repos);
    let shared_venv = odoo_source::read_project_config(&project_root)?
        .map(|c| c.python.shared_venv)
        .unwrap_or(false);
    let mut req_args = vec!["-m".to_string(), "pip".to_string(), "install".to_string()];
    // In a venv shared across projects, --upgrade would let this project's requirements
    // move packages under every other project on the version; only fill in what is missing.
    if shared_venv {
        if !addon_reqs.is_empty() {
            ui.warn(format!(
                "Installing this project's addon requirements into the shared virtualenv {}; \
                 they apply to every project on Odoo {}.",
                venv.display(),
                version
            ));
        }
    } else {
        req_args.push("--upgrade".to_string());
    }
    req_args.push("-r".to_string());
    req_args.push(requirements.to_string_lossy().into_owned());
    for req in addon_reqs {
        req_args.push("-r".to_string());
        req_args.push(req.to_string_lossy().into_owned());
    }
    let req_refs: Vec<&str> = req_args.iter().map(String::as_str).collect();
    let _sp = ui.spinner("Installing Python dependencies (pip)...");
    execute_command(&python, &req_refs, Some(&project_root))?;

    // odx always starts Odoo with a DAP listener, so debugpy belongs in the venv next
    // to Odoo's own requirements. A failure here is not fatal: the project is usable,
    // just not debuggable until it is installed.
    let _sp = ui.spinner("Installing debugger (debugpy)...");
    match execute_command(
        &python,
        &["-m", "pip", "install", "--upgrade", "debugpy"],
        Some(&project_root),
    ) {
        Ok(()) => {
            drop(_sp);
            ui.success("Python dependencies installed/updated (including debugpy)");
        }
        Err(e) => {
            drop(_sp);
            ui.warn(format!(
                "Could not install debugpy ({e}). Odoo will start without a debugger; retry with: {} -m pip install debugpy",
                python
            ));
            ui.success("Python dependencies installed/updated");
        }
    }

    Ok(())
}

/// `requirements.txt` at the top of each repo in `.odx.toml` and of each repo checked out
/// directly under `custom_addons/` or `external_addons/`.
fn addon_requirements(project_root: &Path, repos: &[(RepoConfig, PathBuf)]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = repos.iter().map(|(_, p)| p.clone()).collect();
    for dir in ["custom_addons", "external_addons"] {
        let Ok(entries) = fs::read_dir(project_root.join(dir)) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        children.sort();
        roots.extend(children);
    }
    roots
        .into_iter()
        .map(|r| r.join("requirements.txt"))
        .filter(|r| r.is_file())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_come_from_repos_and_checked_out_addon_repos() {
        let tmp = std::env::temp_dir().join(format!("odx_install_reqs_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for dir in [
            "custom_addons/client",
            "custom_addons/plain",
            "external_addons/oca",
            "shared/web",
        ] {
            fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        for dir in ["custom_addons/client", "external_addons/oca", "shared/web"] {
            fs::write(tmp.join(dir).join("requirements.txt"), "x\n").unwrap();
        }
        let repo = RepoConfig {
            name: "web".to_string(),
            url: None,
            branch: None,
            path: None,
        };

        let found = addon_requirements(&tmp, &[(repo, tmp.join("shared/web"))]);

        assert_eq!(
            found,
            vec![
                tmp.join("shared/web/requirements.txt"),
                tmp.join("custom_addons/client/requirements.txt"),
                tmp.join("external_addons/oca/requirements.txt"),
            ]
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
