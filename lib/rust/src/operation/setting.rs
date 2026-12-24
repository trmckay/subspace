use crate::{
    error::{Error, Result},
    project::Project,
    workspace::Workspace,
};

use super::results::{ProjectSettingResult, WorkspaceSettingResult};

/// Whether to read a setting or write a new value, including clearing it.
pub enum SettingChange<'a> {
    /// Read the stored value.
    Read,
    /// Set the value, or clear it when given `None`.
    Write(Option<&'a str>),
}

/// Reads or sets the default workspace.
pub fn default_workspace<'a>(
    project: &'a Project,
    workspace: Option<&str>,
    lock_holder: &str,
) -> Result<ProjectSettingResult<'a>> {
    let value = match workspace {
        Some(name) => {
            let lock = project.lock(lock_holder)?;
            if Workspace::get(project, name).is_none() {
                return Err(Error::WorkspaceNotFound(name.to_string()));
            }
            project.metadata().update(&lock, |meta| {
                meta.default = Some(name.to_string());
                Ok(())
            })?;
            name.to_string()
        }
        None => project
            .default_workspace()?
            .ok_or_else(|| Error::NoDefaultWorkspace(project.name().to_string()))?
            .name()
            .to_string(),
    };
    Ok(ProjectSettingResult {
        project: project.name(),
        setting: "default",
        value: Some(value),
    })
}

/// Reads, sets, or clears the project branch prefix.
pub fn branch_prefix<'a>(
    project: &'a Project,
    change: SettingChange<'_>,
    lock_holder: &str,
) -> Result<ProjectSettingResult<'a>> {
    let value = match change {
        SettingChange::Read => project.branch_prefix()?,
        SettingChange::Write(value) => {
            let lock = project.lock(lock_holder)?;
            project.metadata().update(&lock, |meta| {
                meta.branch_prefix = value.map(str::to_string);
                Ok(())
            })?;
            value.map(str::to_string)
        }
    };
    Ok(ProjectSettingResult {
        project: project.name(),
        setting: "branch_prefix",
        value,
    })
}

/// Reads, sets, or clears the recorded branch of a workspace.
pub fn workspace_branch<'a>(
    workspace: &'a Workspace,
    change: SettingChange<'_>,
    lock_holder: &str,
) -> Result<WorkspaceSettingResult<'a>> {
    let project = workspace.project();
    let value = match change {
        SettingChange::Read => project
            .metadata()
            .read()?
            .workspaces
            .get(workspace.name())
            .and_then(|entry| entry.branch.clone()),
        SettingChange::Write(value) => {
            let lock = project.lock(lock_holder)?;
            project.metadata().update(&lock, |meta| {
                if let Some(branch) = value {
                    meta.workspaces
                        .entry(workspace.name().to_string())
                        .or_default()
                        .branch = Some(branch.to_string());
                } else if let Some(entry) = meta.workspaces.get_mut(workspace.name()) {
                    entry.branch = None;
                }
                Ok(())
            })?;
            value.map(str::to_string)
        }
    };
    Ok(WorkspaceSettingResult {
        project: project.name(),
        workspace: workspace.name(),
        setting: "workspace_branch",
        value,
    })
}
