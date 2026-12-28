use crate::{
    error::{Error, Result},
    metadata::{IntegrationState, ProjectMeta},
    project::{Project, ProjectLock},
    workspace::Workspace,
    worktree::{GitIo, Worktree},
};

/// Refuses to replace recovery state from an unfinished integration.
pub fn require_no_integration(meta: &ProjectMeta, workspace: &Workspace) -> Result<()> {
    if let Some(integration) = meta
        .workspaces
        .get(workspace.name())
        .and_then(|entry| entry.integration.as_ref())
    {
        return Err(Error::UnfinishedIntegration {
            operation: recovery_operation(integration)?,
            workspace: workspace.name().to_string(),
        });
    }
    Ok(())
}

/// Restores a destination stash without leaving its changes staged.
pub fn restore_destination_changes(
    worktree: &Worktree,
    lock: &ProjectLock,
    sha: &str,
    io: GitIo,
    diagnostic: impl FnOnce(&str),
) -> Result<()> {
    let result = worktree.apply_destination_stash(lock, sha, io)?;
    diagnostic(&result.stderr);
    if !result.status.success() {
        worktree.unstage_all(lock)?;
        return Err(Error::DestinationStashRestore(sha.to_string()));
    }
    worktree.unstage_all(lock)?;
    worktree.drop_destination_stash(lock, sha)?;
    Ok(())
}

/// Clears the workspace's recorded recovery state.
pub fn clear_integration(project: &Project, lock: &ProjectLock, workspace: &str) -> Result<()> {
    project.metadata().update(lock, |metadata| {
        remove_integration(metadata, workspace);
        Ok(())
    })
}

/// Clears the workspace's recorded recovery state in an open metadata update.
pub fn remove_integration(metadata: &mut ProjectMeta, workspace: &str) {
    if let Some(entry) = metadata.workspaces.get_mut(workspace) {
        entry.integration = None;
    }
}

/// Returns the command name for a stored integration's recovery operation.
pub fn recovery_operation(integration: &IntegrationState) -> Result<&'static str> {
    match integration.mode.as_str() {
        "merge" => Ok("merge"),
        mode if mode.starts_with("merge:stash:") => Ok("merge"),
        mode if mode.starts_with("rebase:") => Ok("rebase"),
        _ => Err(Error::InvalidIntegrationMode),
    }
}
