use serde::Serialize;

use crate::{
    error::Error,
    hook::{HookReports, HookRunner, removal_hooks},
    metadata::ProjectMeta,
    operation::{Failure, OperationError, results::ParentChange},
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
#[derive(Debug, Serialize)]
pub struct RemovedWorkspace {
    /// The workspace name.
    pub workspace: String,
    /// The former worktree path.
    pub path: String,
    /// The checked-out branch, or `None` for a detached worktree.
    pub branch: Option<String>,
    /// The branch actually deleted, if any.
    pub deleted_branch: Option<String>,
}

/// The changes and hooks of a workspace removal.
#[derive(Debug, Serialize)]
pub struct RemovalResult {
    /// The project name.
    pub project: String,
    /// The worktree that Git removed, if it did.
    pub removed: Option<RemovedWorkspace>,
    /// The parent changes written to project metadata.
    pub reparented: Vec<ParentChange>,
    /// The workspace and its edges were removed or updated in project metadata.
    pub metadata_updated: bool,
    /// An existing workspace state directory was deleted.
    pub state_removed: bool,
    /// The pre- and post-hooks the removal attempted.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The result of confirmation or of a completed removal.
#[derive(Debug)]
pub enum RemovalOutcome {
    /// The caller declined. The operation did not run hooks or take a lock.
    Declined,
    /// Git removed the worktree and all required steps succeeded.
    Removed(RemovalResult),
}

/// A confirmation or removal failure.
#[derive(Debug, thiserror::Error)]
pub enum RemovalError<E> {
    /// The caller could not complete confirmation.
    #[error("{0}")]
    Confirmation(E),
    /// The operation failed. The error carries any changes that landed and hooks that ran.
    #[error(transparent)]
    Operation(#[from] OperationError<RemovalResult>),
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
        if meta.default.as_deref() == Some(target.name()) {
            return Err(Error::IsDefaultWorkspace);
        }
        let plan = plan_reparents(std::slice::from_ref(target), meta)?;
        let pending = removal_hooks(target, meta, &plan);
        Ok((plan, pending))
    };
    let mut report = RemovalResult {
        project: project.name().to_string(),
        removed: None,
        reparented: Vec::new(),
        metadata_updated: false,
        state_removed: false,
        hooks: HookReports::default(),
    };
    let run = || {
        let (_, before) = plan_removal(&project.metadata().read()?)?;
        report
            .hooks
            .run_pre(hooks, &before)
            .map_err(Failure::PreHook)?;

        let lock = project.lock(options.lock_label)?;
        let (plan, pending) = plan_removal(&project.metadata().read()?)?;
        if pending != before {
            return Err(Error::RemovalPlanChanged.into());
        }

        let worktree_error = |source| Error::RemoveWorktree {
            workspace: target.full_name(),
            source: Box::new(source),
        };
        let wt = target.worktree().map_err(worktree_error)?;
        let branch = wt.get_branch();
        wt.remove_worktree(&lock, options.force)
            .map_err(worktree_error)?;
        let removed = report.removed.insert(RemovedWorkspace {
            workspace: target.name().to_string(),
            path: target.path().display().to_string(),
            branch,
            deleted_branch: None,
        });

        let cleanup = || {
            project.metadata().update(&lock, |meta| {
                plan.apply(meta);
                meta.workspaces.remove(target.name());
                Ok(())
            })?;
            report.metadata_updated = true;
            report
                .reparented
                .extend(plan.reparented().map(|(child, parent)| ParentChange {
                    workspace: child.to_string(),
                    parent: parent.map(str::to_string),
                }));

            if options.delete_branch
                && let Some(branch) = removed.branch.clone()
            {
                match project.delete_branch(&lock, &branch) {
                    Ok(()) => removed.deleted_branch = Some(branch),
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
                report.state_removed = true;
            }
            Ok(())
        };
        cleanup().map_err(Failure::Cleanup)?;
        drop(lock);
        report
            .hooks
            .run_post(hooks, &pending)
            .map_err(Failure::PostHook)
    };
    match run() {
        Ok(()) => Ok(RemovalOutcome::Removed(report)),
        Err(failure) => {
            let has_result = report.removed.is_some() || !report.hooks.is_empty();
            Err(OperationError::new(failure, has_result.then_some(report)).into())
        }
    }
}
