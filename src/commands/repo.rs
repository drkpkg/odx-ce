//! `odx repo` — the addon repos a project uses besides its own code.
//!
//! They are listed in `.odx.toml` and, unless pinned to a `path`, live once per Odoo
//! version in the repo store, so ten projects using OCA/web share one checkout.

use crate::odoo_source::{self, RepoConfig};
use crate::ui::Ui;
use crate::utils::find_project_root;
use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum RepoCommands {
    /// List this project's repos and where they resolve to
    Ls,
    /// Add a repo to this project (and fetch it when it is not in the store yet)
    Add {
        /// Name in the store, e.g. web, server-tools, enterprise
        name: String,
        /// Git URL to clone it from when missing
        #[arg(long)]
        url: Option<String>,
        /// Branch to clone (default: the project's Odoo version)
        #[arg(long)]
        branch: Option<String>,
        /// Use this directory (relative to the project) instead of the shared store
        #[arg(long)]
        path: Option<String>,
    },
    /// Remove a repo from this project (the shared checkout is kept)
    Rm {
        /// Repo name
        name: String,
    },
}

pub fn execute(ui: &Ui, cmd: RepoCommands) -> Result<(), String> {
    let project_root = find_project_root()?;
    match cmd {
        RepoCommands::Ls => {
            let repos = odoo_source::project_repos(&project_root)?;
            if repos.is_empty() {
                ui.info("No repos in .odx.toml");
            }
            for (repo, path) in repos {
                let state = if odoo_source::repo_present(&path) {
                    ""
                } else {
                    "  (missing)"
                };
                ui.info(format!("  {:<28} {}{}", repo.name, path.display(), state));
            }
            Ok(())
        }
        RepoCommands::Add {
            name,
            url,
            branch,
            path,
        } => {
            odoo_source::validate_repo_name(&name)?;
            let mut cfg = odoo_source::read_project_config(&project_root)?
                .ok_or_else(|| format!("No {} in this project", odoo_source::PROJECT_CONFIG))?;
            if cfg.repos.iter().any(|r| r.name == name) {
                return Err(format!("Repo '{}' is already in this project", name));
            }
            let repo = RepoConfig {
                name,
                url,
                branch,
                path,
            };
            let version = odoo_source::project_version(&project_root)?;
            let location = odoo_source::repo_path(&project_root, &version, &repo);
            if repo.url.is_some() {
                odoo_source::ensure_repo(ui, &version, &repo, &location)?;
            } else if !odoo_source::repo_present(&location) {
                ui.warn(format!(
                    "{} does not exist yet; put the checkout there before 'odx run'.",
                    location.display()
                ));
            }
            let name = repo.name.clone();
            let store_backed = repo.path.is_none();
            cfg.repos.push(repo);
            odoo_source::save_project_config(&project_root, &cfg)?;
            if store_backed
                && odoo_source::grant_agent_access(
                    &project_root,
                    &[odoo_source::repos_root().join(&version)],
                )?
            {
                ui.info("Granted agents read access to the repo store in .claude/settings.json");
            }
            ui.success(format!("Added '{}' ({})", name, location.display()));
            Ok(())
        }
        RepoCommands::Rm { name } => {
            let mut cfg = odoo_source::read_project_config(&project_root)?
                .ok_or_else(|| format!("No {} in this project", odoo_source::PROJECT_CONFIG))?;
            let before = cfg.repos.len();
            cfg.repos.retain(|r| r.name != name);
            if cfg.repos.len() == before {
                return Err(format!("Repo '{}' is not in this project", name));
            }
            odoo_source::save_project_config(&project_root, &cfg)?;
            ui.success(format!("Removed '{}' from this project", name));
            Ok(())
        }
    }
}
