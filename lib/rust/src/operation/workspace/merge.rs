use std::process::ExitStatus;

use crate::{
    error::{Error, Result},
    git::GitFileStatus,
    hook::{HookReports, HookRunner, removal_hooks},
    metadata::{IntegrationState, ParentEdge, SquashMode},
    operation::{
        MutationProgress, OperationError,
        integration::{clear_integration, require_no_integration, restore_destination_changes},
        results,
    },
    project::ProjectLock,
    removal::{self, BranchDeletionWarning},
    revision::{Revision, Sha},
    workspace::{Workspace, plan_reparents, require_merge_chains_current},
    worktree::{CapturedGit, GitIo, Worktree},
};

use super::{WorktreeChanges, require_same_project};

/// How to supply a squash commit message.
#[derive(Debug, Clone, Copy)]
pub enum MergeSquash<'a> {
    /// Use this message without invoking an editor.
    Message(&'a str),
    /// Let the caller invoke its editor and create the commit from the prepared index.
    Edit(fn(&Worktree, &ProjectLock) -> Result<ExitStatus>),
}

/// What to do after removing a merged source worktree.
#[derive(Debug, Default, Clone, Copy)]
pub struct MergeRemoval {
    /// Try to delete the source branch. Failure is a warning and leaves the branch in place.
    pub delete_branch: bool,
}

/// Options for merging two workspaces.
#[derive(Debug, Clone, Copy)]
pub struct MergeOptions<'a> {
    /// Select commits since the Git merge base instead of since the source fork point.
    pub all: bool,
    /// Squash into one commit, or replay individual commits when omitted.
    pub squash: Option<MergeSquash<'a>>,
    /// Uncommitted changes to copy from the source.
    pub changes: WorktreeChanges,
    /// Request removal of the source after a successful merge.
    pub removal: Option<MergeRemoval>,
    /// The caller's label to write to the project lock file.
    pub lock_label: &'a str,
}

/// Caller decisions and Git output from a merge. All callbacks run under the project lock.
///
/// The default methods accept the explicitly requested actions and ignore output. Use `()` for
/// those defaults, or implement the callbacks needed by the caller.
pub trait MergeInteraction {
    /// Confirm the merge after commit selection and before touching either workspace.
    fn confirm_merge(
        &mut self,
        _destination: &Workspace,
        _source: &Workspace,
        _commits: &[Sha],
    ) -> Result<bool> {
        Ok(true)
    }

    /// Confirm the requested source removal after the merge has landed.
    fn confirm_removal(&mut self, _source: &Workspace) -> Result<bool> {
        Ok(true)
    }

    /// Choose Git process streams for the operation. Capture both output streams by default.
    fn git_io(&self, _step: MergeGitStep) -> GitIo {
        GitIo::Capture
    }

    /// Receive captured Git stdout.
    fn git_output(&mut self, _stdout: &str) {}

    /// Receive captured Git stderr.
    fn git_diagnostic(&mut self, _stderr: &str) {}

    /// Report that Git kept the branch after removing the source worktree.
    fn branch_deletion_failed(&mut self, _warning: BranchDeletionWarning) {}
}

impl MergeInteraction for () {}

/// Which part of the merge is running a Git command.
#[derive(Debug, Clone, Copy)]
pub enum MergeGitStep {
    /// Replay individual commits without squashing.
    Replay,
    /// Prepare, commit, or restore changes for a squash merge.
    Squash,
}

/// The outcome of a workspace merge that did not fail.
#[derive(Debug)]
pub enum MergeOutcome<'a> {
    /// The caller declined the merge. Neither workspace changed.
    Declined,
    /// There were no selected changes to apply. The source was not removed.
    NothingToMerge(results::MergeResult<'a>),
    /// The destination received the selected changes.
    Merged {
        /// The changes made and hooks that ran.
        report: results::MergeResult<'a>,
        /// The caller was asked to remove the source and declined.
        removal_declined: bool,
    },
}

/// Selects merge commits in replay order and returns the boundary excluded from the range.
pub fn select_merge_commits(
    wt: &Worktree,
    destination: &impl Revision,
    source: &impl Revision,
    source_edge: Option<&ParentEdge>,
    all: bool,
) -> Result<(Vec<Sha>, Sha)> {
    let anchor = if all {
        wt.merge_base(destination, source)?
    } else {
        let edge = source_edge.ok_or(Error::MergeSourceWithoutParent)?;
        if !wt.is_ancestor(&edge.base, source)? {
            return Err(Error::ForkPointOutsideHistory("source".to_string()));
        }
        edge.base
    };
    Ok((wt.list_revisions(&anchor, source)?, anchor))
}

/// Merges the selected source changes into the destination and optionally removes the source.
///
/// The project stays locked from selection through source cleanup. Removal pre-hooks run after
/// confirmation and before source changes are discarded. The operation releases the lock and
/// waits for removal post-hooks before returning. A failed merge can leave recovery state or
/// applied commits. A failed or declined removal does not undo the merge.
pub fn merge<'a>(
    dest_ws: &'a Workspace,
    source_ws: &'a Workspace,
    options: MergeOptions<'_>,
    hooks: &HookRunner,
    interaction: &mut impl MergeInteraction,
) -> std::result::Result<MergeOutcome<'a>, OperationError<results::MergeResult<'a>>> {
    let MergeOptions {
        all,
        squash,
        changes,
        removal,
        lock_label,
    } = options;
    let WorktreeChanges {
        staged,
        unstaged,
        untracked,
    } = changes;
    let project = dest_ws.project();
    require_same_project(project, source_ws)?;
    let lock = project.lock(lock_label)?;

    let dest_wt = dest_ws.worktree()?;

    if source_ws.path() == dest_ws.path() {
        return Err(Error::MergeSameWorkspace.into());
    }

    let meta = project.metadata().read()?;
    require_no_integration(&meta, dest_ws)?;
    let original_base = dest_ws.parent_edge(&meta);
    require_merge_chains_current(dest_ws, source_ws, &meta)?;

    let base_head = dest_wt.head()?;
    let source_wt = source_ws.worktree()?;
    let source_head = source_wt.head()?;
    let source_status = source_wt.status()?;
    let staged_dirty = !source_status.index.is_empty();
    let unstaged_dirty = source_status
        .worktree
        .iter()
        .any(|(_, kind)| *kind != GitFileStatus::Untracked);
    let untracked_dirty = source_status
        .worktree
        .iter()
        .any(|(_, kind)| *kind == GitFileStatus::Untracked);
    if removal.is_some()
        && ((staged_dirty && !staged)
            || (unstaged_dirty && !unstaged)
            || (untracked_dirty && !untracked))
    {
        return Err(Error::MergeRemovalUnselectedChanges.into());
    }
    if squash.is_none() && (staged || unstaged) && !dest_wt.status()?.index.is_empty() {
        return Err(Error::MergeDestinationStaged.into());
    }

    let (commits, _) = select_merge_commits(
        &dest_wt,
        &base_head,
        &source_head,
        source_ws.parent_edge(&meta).as_ref(),
        all,
    )?;

    let no_changes =
        !(staged && staged_dirty || unstaged && unstaged_dirty || untracked && untracked_dirty);
    let mut report = results::MergeResult {
        project: project.name(),
        workspace: dest_ws.name(),
        source: source_ws.name(),
        squash: squash.is_some(),
        staged,
        unstaged,
        untracked,
        commits: Vec::new(),
        removed: None,
        merged: false,
        head: None,
        hooks: HookReports::default(),
    };
    if commits.is_empty() && no_changes {
        return Ok(MergeOutcome::NothingToMerge(report));
    }
    if !interaction.confirm_merge(dest_ws, source_ws, &commits)? {
        return Ok(MergeOutcome::Declined);
    }

    let mut removal_declined = false;
    let mut progress = MutationProgress::default();
    let mut recovery_saved = false;
    let outcome: Result<()> = (|| {
        let squash_io = interaction.git_io(MergeGitStep::Squash);
        let destination_stash = if squash.is_some() {
            dest_wt.stash_destination(&lock, squash_io, |stderr| {
                interaction.git_diagnostic(stderr)
            })?
        } else {
            None
        };
        if destination_stash.is_some() {
            progress.observed();
        }
        project.metadata().update(&lock, |metadata| {
            metadata
                .workspaces
                .entry(dest_ws.name().to_string())
                .or_default()
                .integration = Some(IntegrationState {
                original_base,
                target: squash.as_ref().map(|_| ParentEdge {
                    name: dest_ws.name().to_string(),
                    base: base_head.commit(),
                }),
                mode: destination_stash
                    .as_ref()
                    .map_or_else(|| "merge".to_string(), |sha| format!("merge:stash:{sha}")),
                squash: squash.as_ref().map(|mode| match mode {
                    MergeSquash::Edit(_) => SquashMode::Edit,
                    MergeSquash::Message(message) => SquashMode::Message(message.to_string()),
                }),
            });
            Ok(())
        })?;
        recovery_saved = true;

        match squash.as_ref() {
            None => {
                if !commits.is_empty() {
                    let pick = dest_wt
                        .pick_commits(&lock, &commits, interaction.git_io(MergeGitStep::Replay))
                        .and_then(|run| report_git(run, interaction, true));
                    if let Err(error) = pick {
                        if let Ok(head) = dest_wt.head()
                            && let Ok(applied) = dest_wt.list_revisions(&base_head, &head)
                        {
                            report
                                .commits
                                .extend(commits.iter().take(applied.len()).cloned());
                        }
                        if dest_wt.operation_in_progress().is_none() {
                            clear_integration(project, &lock, dest_ws.name())?;
                            recovery_saved = false;
                        }
                        return Err(error);
                    }
                    report.commits.clone_from(&commits);
                    progress.applied();
                }
                clear_integration(project, &lock, dest_ws.name())?;
                recovery_saved = false;
                if staged || unstaged || untracked {
                    source_wt.merge_working_tree(&lock, &dest_wt, staged, unstaged, untracked)?;
                    if staged || unstaged {
                        dest_wt.unstage_all(&lock)?;
                    }
                }
            }
            Some(message) => {
                if !commits.is_empty() {
                    report_git(
                        dest_wt.stage_commits(&lock, &commits, squash_io)?,
                        interaction,
                        true,
                    )?;
                }
                if staged || unstaged || untracked {
                    source_wt.merge_working_tree(&lock, &dest_wt, staged, unstaged, untracked)?;
                    report_git(dest_wt.stage_all(&lock, squash_io)?, interaction, false)?;
                }
                if dest_wt.status()?.index.is_empty() && commits.is_empty() {
                    let restored = destination_stash
                        .as_ref()
                        .map(|sha| {
                            restore_destination_changes(&dest_wt, &lock, sha, squash_io, |stderr| {
                                interaction.git_diagnostic(stderr)
                            })
                        })
                        .transpose();
                    clear_integration(project, &lock, dest_ws.name())?;
                    restored?;
                    recovery_saved = false;
                    return Ok(());
                }
                match message {
                    MergeSquash::Edit(edit) => {
                        let status = edit(&dest_wt, &lock)?;
                        if !status.success() {
                            return Err(Error::MergeGitExit {
                                status,
                                stderr: String::new(),
                            });
                        }
                    }
                    MergeSquash::Message(message) => {
                        report_git(
                            dest_wt.commit_allow_empty(&lock, message, squash_io)?,
                            interaction,
                            true,
                        )?;
                    }
                }
            }
        }

        report.commits = commits;
        report.merged = true;
        progress.applied();

        let restored = destination_stash
            .as_ref()
            .map(|sha| {
                restore_destination_changes(&dest_wt, &lock, sha, squash_io, |stderr| {
                    interaction.git_diagnostic(stderr)
                })
            })
            .transpose();
        if recovery_saved {
            clear_integration(project, &lock, dest_ws.name())?;
            recovery_saved = false;
        }
        restored?;

        let removal = match removal {
            Some(removal) if interaction.confirm_removal(source_ws)? => Some(removal),
            Some(_) => {
                removal_declined = true;
                None
            }
            None => None,
        };
        let pending_hooks = if let Some(removal) = removal {
            // The removal is decided after the merge, so the pre hooks run here, before the removal
            // and after the merge, rather than before the lock.
            let meta = project.metadata().read()?;
            let plan = plan_reparents(std::slice::from_ref(source_ws), &meta)?;
            let pending = removal_hooks(source_ws, &meta, &plan);
            progress.pre(hooks, &pending, &mut report.hooks)?;
            if staged || unstaged || untracked {
                source_wt.discard_working_tree(&lock, staged, unstaged, untracked)?;
            }
            if project.metadata().read()?.default.as_deref() == Some(source_ws.name()) {
                return Err(Error::IsDefaultWorkspace);
            }
            let removed = removal::remove_worktree(source_ws, &lock, false)?;
            let record = report.removed.insert(results::MergeSourceRemoval {
                workspace: removed.workspace,
                path: removed.path,
                branch: removed.branch,
                deleted_branch: None,
                reparented: Vec::new(),
            });
            record.reparented = removal::remove_metadata(source_ws, &lock, plan)?;
            removal::remove_state(source_ws)?;
            if removal.delete_branch {
                record.deleted_branch =
                    removal::delete_branch(source_ws, &lock, record.branch.as_deref(), |warning| {
                        interaction.branch_deletion_failed(warning)
                    });
            }
            pending
        } else {
            Vec::new()
        };

        drop(lock);
        progress.post(hooks, &pending_hooks, &mut report.hooks)?;
        Ok(())
    })();
    if outcome.is_err() {
        if let Ok(head) = dest_wt.head() {
            if head.sha() != base_head.sha() {
                progress.observed();
            }
            report.head = Some(head.sha());
        }
        if recovery_saved || dest_wt.operation_in_progress().is_some() {
            progress.observed();
        }
    }
    let report = progress.finish(report, outcome)?;
    if report.merged {
        Ok(MergeOutcome::Merged {
            report,
            removal_declined,
        })
    } else {
        Ok(MergeOutcome::NothingToMerge(report))
    }
}

fn report_git(
    run: CapturedGit,
    interaction: &mut impl MergeInteraction,
    stdout: bool,
) -> Result<()> {
    if stdout {
        interaction.git_output(&run.stdout);
    }
    interaction.git_diagnostic(&run.stderr);
    if !run.status.success() {
        return Err(Error::MergeGitExit {
            status: run.status,
            stderr: run.stderr,
        });
    }
    Ok(())
}
