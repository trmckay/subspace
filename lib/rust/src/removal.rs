use std::path::PathBuf;

use crate::{
    error::Error,
    hook::{HookRunner, Phase, removal_hooks, run_post_hooks},
    metadata::ProjectMeta,
    workspace::{Workspace, plan_reparents},
};

/// Options for standalone workspace removal.
#[derive(Debug, Clone, Copy)]
pub struct RemovalOptions<'a> {
    /// Allow Git to remove a dirty or locked worktree.
    pub force: bool,
    /// Try to delete the worktree's fully merged branch.
    pub delete_branch: bool,
    /// The caller's label to write to the project lock file.
    pub lock_label: &'a str,
}

/// A branch that could not be deleted after its worktree was removed.
#[derive(Debug)]
pub struct BranchDeletionWarning {
    /// The workspace whose branch was kept.
    pub workspace: Workspace,
    /// The branch Git did not delete.
    pub branch: String,
    /// The reason branch deletion failed.
    pub error: Error,
}

/// A worktree that Git removed, even if its later cleanup failed.
#[derive(Debug)]
pub struct RemovedWorkspace {
    /// The workspace name.
    pub workspace: String,
    /// The former worktree path.
    pub path: PathBuf,
    /// The checked-out branch, or `None` for a detached worktree.
    pub branch: Option<String>,
    /// The branch actually deleted, if any.
    pub deleted_branch: Option<String>,
}

/// A change to a surviving workspace's parent.
#[derive(Debug)]
pub struct ReparentedWorkspace {
    /// The workspace that moved.
    pub workspace: String,
    /// Its new parent, or `None` if it became a root.
    pub parent: Option<String>,
}

/// Changes and failures after Git removed the worktree.
#[derive(Debug)]
pub struct RemovalReport {
    /// The worktree that Git removed.
    pub removed: RemovedWorkspace,
    /// The parent changes written to project metadata.
    pub reparented: Vec<ReparentedWorkspace>,
    /// The cleanup or post-hook error, if any. A cleanup error skips the post hooks. Neither
    /// error undoes changes that already landed.
    pub completion_error: Option<Error>,
}

/// The result of confirmation or of a removal that reached Git and removed the worktree.
#[derive(Debug)]
pub enum RemovalOutcome {
    /// The caller declined. The operation did not run hooks or take a lock.
    Declined,
    /// Git removed the worktree. Inspect the report to see whether later steps failed.
    Removed(RemovalReport),
}

/// A failure before Git removed the worktree.
#[derive(Debug, thiserror::Error)]
pub enum RemovalError<E> {
    /// The caller could not complete confirmation.
    #[error("{0}")]
    Confirmation(E),
    /// Planning, validation, a pre hook, or the project lock failed.
    #[error(transparent)]
    Preparation(#[from] Error),
    /// Git did not remove the worktree. The operation did not change project metadata or state.
    #[error("{0}")]
    Worktree(#[source] Error),
}

/// Removes one resolved workspace, keeping its descendants and reparenting its direct children.
///
/// `confirm` runs before default validation, hooks, or locking. Return `Ok(false)` to decline.
/// Pre hooks run without the lock. The operation then locks the project and rechecks the hook
/// fields. It calls `warn` if branch deletion fails while still holding the lock. It releases
/// the lock before running the post hooks.
pub fn remove_workspace<E>(
    target: &Workspace,
    options: RemovalOptions<'_>,
    hooks: &HookRunner,
    confirm: impl FnOnce(&Workspace) -> std::result::Result<bool, E>,
    warn: impl FnOnce(BranchDeletionWarning),
) -> std::result::Result<RemovalOutcome, RemovalError<E>> {
    if !confirm(target).map_err(RemovalError::Confirmation)? {
        return Ok(RemovalOutcome::Declined);
    }

    let project = target.project();
    let plan_removal = |meta: &ProjectMeta| {
        if !meta.workspaces.contains_key(target.name()) {
            return Err(Error::WorkspaceNotFound(target.full_name()));
        }
        if meta.default.as_deref() == Some(target.name()) {
            return Err(Error::IsDefaultWorkspace);
        }
        let plan = plan_reparents(std::slice::from_ref(target), meta)?;
        let pending = removal_hooks(target, meta, &plan);
        Ok((plan, pending))
    };
    let (_, before) = plan_removal(&project.metadata().read()?)?;
    for (kind, fields) in &before {
        hooks.run(*kind, Phase::Pre, fields)?;
    }

    let lock = project.lock(options.lock_label)?;
    let meta = project.metadata().read()?;
    let (plan, pending) = plan_removal(&meta)?;
    if pending != before {
        return Err(Error::RemovalPlanChanged.into());
    }

    let wt = target
        .verified_worktree(&meta)
        .map_err(RemovalError::Worktree)?;
    let branch = wt.get_branch();
    wt.remove_worktree(&lock, options.force)
        .map_err(RemovalError::Worktree)?;
    let mut report = RemovalReport {
        removed: RemovedWorkspace {
            workspace: target.name().to_string(),
            path: target.path(),
            branch,
            deleted_branch: None,
        },
        reparented: Vec::new(),
        completion_error: None,
    };

    let cleanup = || {
        project.metadata().update(&lock, |meta| {
            plan.apply(meta);
            meta.workspaces.remove(target.name());
            Ok(())
        })?;
        report.reparented.extend(
            plan.reparented()
                .map(|(child, parent)| ReparentedWorkspace {
                    workspace: child.to_string(),
                    parent: parent.map(str::to_string),
                }),
        );

        if options.delete_branch
            && let Some(branch) = report.removed.branch.clone()
        {
            match project.delete_branch(&lock, &branch) {
                Ok(()) => report.removed.deleted_branch = Some(branch),
                Err(error) => warn(BranchDeletionWarning {
                    workspace: target.clone(),
                    branch,
                    error,
                }),
            }
        }
        let state = target.state_path();
        if state.exists() {
            std::fs::remove_dir_all(&state)?;
        }
        Ok(())
    };
    let result = cleanup();
    drop(lock);
    report.completion_error = result.and_then(|()| run_post_hooks(hooks, &pending)).err();
    Ok(RemovalOutcome::Removed(report))
}
