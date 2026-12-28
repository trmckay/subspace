use crate::{
    error::{Error, Result},
    hook::{HookReports, HookRunner, Kind as HookKind, workspace_fields},
    metadata::WorkspaceMeta,
    operation::{MutationProgress, OperationResult, results},
    project::Project,
    revision::{Revision, Sha, StartPoint},
    workspace::{Workspace, plan_insert_parent, validate_name},
    worktree::Worktree,
};

use super::{WorktreeChanges, require_same_project};

/// The new workspace's place in the workspace tree, independent of its Git start point.
#[derive(Debug, Clone, Copy)]
pub enum CreationPlacement<'a> {
    /// Create a root with no parent.
    Root,
    /// Create a child of this workspace.
    ChildOf(&'a Workspace),
    /// Insert the new workspace immediately above this child.
    ParentOf(&'a Workspace),
    /// Copy this workspace's parent and fork point.
    Clone(&'a Workspace),
}

/// The start point of the new worktree.
#[derive(Debug, Clone, Copy)]
pub enum CreationStart<'a> {
    /// Resolve a Git ref in the project, retaining local and remote branch semantics.
    Reference(&'a str),
    /// Start from this workspace's current HEAD, without selecting its branch.
    Workspace(&'a Workspace),
    /// Use the former parent for insertion or the source for cloning, if applicable.
    Default {
        /// The workspace to use if neither of those defaults applies.
        origin: Option<&'a Workspace>,
    },
}

/// Options for creating a workspace.
#[derive(Debug, Clone, Copy)]
pub struct CreationOptions<'a> {
    /// Where to put the new workspace in the tree.
    pub placement: CreationPlacement<'a>,
    /// Which Git revision to check out. Use the default start for parent insertion.
    pub start: CreationStart<'a>,
    /// The local branch to use or create, overriding the default branch selection. Must be absent
    /// for a detached checkout.
    pub branch: Option<&'a str>,
    /// Check out a detached HEAD instead of a branch.
    pub detach: bool,
    /// Changes to copy from the parent or clone source.
    pub changes: WorktreeChanges,
    /// The caller's label to write to the project lock file.
    pub lock_label: &'a str,
}

/// A branch that exists at a commit other than the requested start point.
#[derive(Debug)]
pub struct BranchMismatch<'a> {
    /// The existing branch.
    pub branch: &'a str,
    /// The requested start commit.
    pub requested: Sha,
    /// The existing branch's tip.
    pub existing: Sha,
}

/// Decides whether creation may use an existing branch at a different commit.
pub type ConfirmBranch<'a> = dyn FnMut(BranchMismatch<'_>) -> Result<bool> + 'a;

/// Creates a workspace, writes its parent and branch metadata, and waits for its post-hooks.
///
/// With no confirmation callback, a branch at a different commit is an error. A matching branch
/// is reused without asking. Pre-hooks run before taking the project lock, and post-hooks run
/// after releasing it. An error can report a worktree or metadata that creation already wrote.
pub fn create<'a>(
    project: &'a Project,
    name: &'a str,
    options: CreationOptions<'_>,
    hooks: &HookRunner,
    confirm_branch: Option<&mut ConfirmBranch<'_>>,
) -> OperationResult<results::WorkspaceCreationResult<'a>> {
    let CreationOptions {
        placement,
        start,
        branch,
        detach,
        changes,
        lock_label,
    } = options;
    validate_name(name)?;
    if matches!(placement, CreationPlacement::ParentOf(_))
        && !matches!(start, CreationStart::Default { .. })
    {
        return Err(Error::CreationExplicitStartForParentInsertion.into());
    }
    if detach && branch.is_some() {
        return Err(Error::CreationBranchWithDetach.into());
    }
    let new_ws = Workspace::new(project.clone(), name.to_string());
    // Check again under the lock because the pre-hooks run without it.
    if new_ws.path().exists() {
        return Err(Error::WorkspaceExists(name.to_string()).into());
    }

    // For `--parent-of`, put the new workspace between the child and its former parent. The new
    // workspace takes that former parent, and the child anchors onto the new workspace later. See
    // `plan_insert_parent`, which runs once the new workspace exists.
    let source = match placement {
        CreationPlacement::Clone(source) => {
            require_same_project(project, source)?;
            Some(source)
        }
        _ => None,
    };
    let source_edge = if let Some(source) = source {
        source.parent_edge(&project.metadata().read()?)
    } else {
        None
    };
    let (parent_ws, reparent_child, former_parent_edge) = match placement {
        CreationPlacement::ParentOf(child) => {
            require_same_project(project, child)?;
            let meta = project.metadata().read()?;
            (
                child.parent_workspace(&meta),
                Some(child),
                child.parent_edge(&meta),
            )
        }
        CreationPlacement::ChildOf(parent) => {
            require_same_project(project, parent)?;
            (Some(parent.clone()), None, None)
        }
        CreationPlacement::Clone(_) => {
            let parent = source_edge
                .as_ref()
                .map(|edge| {
                    Workspace::get(project, &edge.name)
                        .ok_or_else(|| Error::WorkspaceNotFound(edge.name.clone()))
                })
                .transpose()?;
            (parent, None, None)
        }
        CreationPlacement::Root => (None, None, None),
    };
    let WorktreeChanges {
        staged,
        unstaged,
        untracked,
    } = changes;
    if changes.any() && parent_ws.is_none() && source.is_none() {
        return Err(Error::CreationChangesWithoutSource.into());
    }

    let anchor = project.anchor_worktree()?;
    let mut start = match start {
        CreationStart::Reference(reference) => anchor.resolve_start(reference)?,
        CreationStart::Workspace(workspace) => {
            require_same_project(project, workspace)?;
            workspace_start(workspace)?
        }
        CreationStart::Default { origin } => {
            let workspace = match placement {
                CreationPlacement::ParentOf(_) => parent_ws.as_ref(),
                CreationPlacement::Clone(source) => Some(source),
                _ => None,
            };
            let workspace = if let Some(workspace) = workspace {
                workspace
            } else {
                let origin = origin.ok_or(Error::NoCreationStart)?;
                if origin.project() != project {
                    return Err(Error::CrossProjectOrigin {
                        scope: project.name().to_string(),
                        origin: origin.project().name().to_string(),
                    }
                    .into());
                }
                origin
            };
            workspace_start(workspace)?
        }
    };
    let existing_branch =
        select_branch(&new_ws, &anchor, &mut start, branch, detach, confirm_branch)?;

    if let Some(edge) = &source_edge
        && !anchor.is_ancestor(&edge.base, &start)?
    {
        return Err(Error::CloneStartBeforeFork.into());
    }

    // Both phases run the same fields, so they are built here, from the tree as it stands before
    // the change: the planned path of the new workspace, and the parent each edge moves from.
    let mut add_fields = workspace_fields(&new_ws);
    if let Some(parent_ws) = &parent_ws {
        add_fields = add_fields.parent(parent_ws.name());
    }
    let reparent_fields = reparent_child.as_ref().map(|child| {
        let mut fields = workspace_fields(child).parent(new_ws.name());
        if let Some(former_parent_edge) = &former_parent_edge {
            fields = fields.previous(former_parent_edge.name.clone());
        }
        fields
    });
    let mut pending = vec![(HookKind::WorkspaceAdd, add_fields)];
    if let Some(fields) = reparent_fields {
        pending.push((HookKind::WorkspaceReparent, fields));
    }
    let mut report = results::WorkspaceCreationResult {
        project: project.name(),
        workspace: name,
        path: new_ws.path().display().to_string(),
        branch: None,
        parent: None,
        reparented: Vec::new(),
        worktree_created: false,
        metadata_updated: false,
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        progress.pre(hooks, &pending, &mut report.hooks)?;
        let lock = project.lock(lock_label)?;

        // `former_parent_edge` and `parent_ws` were read before the lock, and `plan_insert_parent`
        // below feeds `former_parent_edge` into the new metadata. Re-read here and bail if the child's
        // edge moved, or its former parent is gone, since the plan captured above is now stale.
        if let Some(source) = source
            && source.parent_edge(&project.metadata().read()?) != source_edge
        {
            return Err(Error::CreationCloneChanged);
        }
        if let Some(child) = &reparent_child {
            let meta = project.metadata().read()?;
            let parent_gone = parent_ws
                .as_ref()
                .is_some_and(|ws| Workspace::get(project, ws.name()).is_none());
            if child.parent_edge(&meta) != former_parent_edge || parent_gone {
                return Err(Error::CreationParentChanged);
            }
        }

        if let Some(name) = &existing_branch
            && (!anchor.has_branch(name) || anchor.resolve_start(name)?.sha() != start.sha())
        {
            return Err(Error::CreationBranchChanged(name.clone()));
        }

        // Resolve the parent edge before anything lands on disk, so a failure here cannot leave half a
        // workspace behind. For `--parent-of`, `plan_insert_parent` plans the edge after creation
        // instead, because `start` is the tip of the former parent and cannot fail there.
        let parent_edge = if reparent_child.is_some() {
            None
        } else {
            match &parent_ws {
                Some(_) if source.is_some() => source_edge.clone(),
                Some(parent_ws) => match parent_ws.edge_for_child(&start) {
                    Ok(edge) => Some(edge),
                    Err(Error::NoCommonAncestor { .. }) => {
                        return Err(Error::CreationUnrelatedStart {
                            start: start.to_string(),
                            parent: parent_ws.name().to_string(),
                        });
                    }
                    Err(error) => return Err(error),
                },
                None => None,
            }
        };

        if new_ws.path().exists() {
            return Err(Error::WorkspaceExists(name.to_string()));
        }

        let creation = if detach {
            new_ws.checkout_detached(&lock, &anchor, &start)
        } else if let Some(existing) = &existing_branch {
            new_ws.checkout_branch(&lock, &anchor, existing)
        } else {
            match &start {
                StartPoint::Branch(existing) if branch.is_none() => {
                    new_ws.checkout_branch(&lock, &anchor, existing.name())
                }
                StartPoint::RemoteBranch(remote) => {
                    new_ws.create_tracking_branch(&lock, &anchor, branch, remote.name())
                }
                _ => new_ws.create_branch(&lock, &anchor, branch, &start),
            }
        };
        let worktree = new_ws.worktree();
        let actual_branch = worktree.as_ref().ok().and_then(Worktree::get_branch);
        if creation.is_ok() || worktree.is_ok() {
            report.worktree_created = true;
            report.branch = actual_branch.clone();
            progress.applied();
        }
        creation?;
        worktree?;

        // The edge of the child onto the new workspace is a new branch base off the current tip of the
        // child, not the old base into its former parent. The history of the new workspace can diverge
        // from the history of that former parent before it reaches the first anchor of the child.
        let (parent_edge, reparent_child_edge) = match &reparent_child {
            Some(child) => {
                let (new_ws_edge, child_edge) =
                    plan_insert_parent(child, former_parent_edge.as_ref(), &new_ws)?;
                (new_ws_edge, Some(child_edge))
            }
            None => (parent_edge, None),
        };

        if parent_edge.is_some() || actual_branch.is_some() || reparent_child.is_some() {
            project.metadata().update(&lock, |meta| {
                let ws_meta = meta
                    .workspaces
                    .entry(name.to_string())
                    .or_insert_with(WorkspaceMeta::default);
                if let Some(branch) = &actual_branch {
                    ws_meta.branch = Some(branch.clone());
                }
                if let Some(parent_edge) = &parent_edge {
                    ws_meta.parent = Some(parent_edge.clone());
                }
                if let (Some(child), Some(edge)) = (&reparent_child, &reparent_child_edge) {
                    meta.workspaces
                        .entry(child.name().to_string())
                        .or_default()
                        .parent = Some(edge.clone());
                }
                Ok(())
            })?;
            report.metadata_updated = true;
            report.parent = parent_edge.as_ref().map(|edge| edge.name.clone());
            if let (Some(child), Some(edge)) = (&reparent_child, &reparent_child_edge) {
                report.reparented.push(results::ParentChange {
                    workspace: child.name().to_string(),
                    parent: Some(edge.name.clone()),
                });
            }
        }

        if changes.any() {
            let from_ws = source
                .or(parent_ws.as_ref())
                .expect("checked working-tree source");
            let new_wt = new_ws.worktree()?;
            from_ws
                .worktree()?
                .merge_working_tree(&lock, &new_wt, staged, unstaged, untracked)?;
            if staged || unstaged {
                new_wt.unstage_all(&lock)?;
            }
        }

        drop(lock);
        progress.post(hooks, &pending, &mut report.hooks)?;
        Ok(())
    })();
    progress.finish(report, outcome)
}

fn workspace_start(workspace: &Workspace) -> Result<StartPoint> {
    Ok(StartPoint::Commit(
        workspace.worktree()?.resolve_ref("HEAD")?,
    ))
}

fn select_branch(
    workspace: &Workspace,
    anchor: &Worktree,
    start: &mut StartPoint,
    branch: Option<&str>,
    detach: bool,
    confirm_branch: Option<&mut ConfirmBranch<'_>>,
) -> Result<Option<String>> {
    if detach || (matches!(start, StartPoint::Branch(_)) && branch.is_none()) {
        return Ok(None);
    }
    let name = workspace.derived_branch(branch)?;
    if !anchor.has_branch(&name) {
        return Ok(None);
    }
    let existing = anchor.resolve_start(&name)?;
    if start.sha() != existing.sha() {
        let confirm = confirm_branch.ok_or_else(|| Error::CreationBranchMismatch(name.clone()))?;
        if !confirm(BranchMismatch {
            branch: &name,
            requested: start.commit(),
            existing: existing.commit(),
        })? {
            return Err(Error::CreationBranchDeclined(name));
        }
    }
    *start = existing;
    Ok(Some(name))
}
