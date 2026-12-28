//! Serializable results for workspace and project operations.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

use serde::Serialize;

use super::preview::PreviewEffect;
use crate::{
    git::GitFileStatus,
    hook::HookReports,
    metadata::ProjectMeta,
    project::Project,
    revision::{Revision, Sha},
    snapshot::Snapshot,
    workspace::{RelinkPlan, RepairPlan, Unrepairable, WorkspaceInfo, WorkspaceTree},
    worktree::InProgressOperation,
};

/// The machine result of a command that names one workspace: `root` and `parent`.
#[derive(Serialize)]
pub struct WorkspaceNameResult {
    /// The workspace name.
    pub name: String,
}

/// The machine result of `current`: the project and the bare workspace name.
#[derive(Serialize)]
pub struct CurrentWorkspaceResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The name.
    pub name: &'a str,
}

/// The machine result of `path`: the directory of the scope, and which kind of scope it is.
#[derive(Serialize)]
pub struct PathResult<'a> {
    /// The filesystem path.
    pub path: String,
    /// The kind of scope.
    pub scope: &'a str,
}

/// The machine result of a project setting read or write: `default` and `branch-prefix`. The value
/// is the setting after the command, and null when the project has none.
#[derive(Serialize)]
pub struct ProjectSettingResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The setting name.
    pub setting: &'a str,
    /// The setting value, if set.
    pub value: Option<String>,
}

/// The machine result of the branch recorded for one workspace.
#[derive(Serialize)]
pub struct WorkspaceSettingResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The workspace name.
    pub workspace: &'a str,
    /// The setting name.
    pub setting: &'a str,
    /// The setting value, if set.
    pub value: Option<String>,
}

/// The machine result of a pass-through git command: `diff` and `log`. The range is the resolved
/// revision range, or null when the command names none. The arguments are the ones that git
/// receives after the range. The output is the normal git stdout.
#[derive(Serialize)]
pub struct GitQueryResult<'a> {
    /// The Git command name.
    pub command: &'a str,
    /// The resolved Git revision range, if supplied.
    pub range: Option<&'a str>,
    /// The arguments passed to Git.
    pub args: &'a [String],
    /// The command's standard output.
    pub stdout: &'a str,
}

/// The machine result of `project current`: the project and its directory.
#[derive(Serialize)]
pub struct CurrentProjectResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The filesystem path.
    pub path: String,
}

/// The machine result of `project remove`: the project, its directory, and every resource that the
/// command deleted. The list is empty when the command only deregistered the project.
#[derive(Serialize)]
pub struct ProjectRemovalResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The filesystem path.
    pub path: String,
    /// What the operation removed.
    pub removed: Vec<String>,
    /// Whether the project registration was removed.
    pub deregistered: bool,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The machine result of `project rename`: the new name, the old name, the directory of the project
/// after the rename, and the directory before the rename.
#[derive(Serialize)]
pub struct ProjectRenameResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The former name.
    pub previous: &'a str,
    /// The filesystem path.
    pub path: String,
    /// The former filesystem path.
    pub previous_path: String,
    /// Which relocation steps landed.
    #[serde(flatten)]
    pub changes: RelocationChanges,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The machine result of `project move`: the project, its new directory, and its old directory.
#[derive(Serialize)]
pub struct ProjectMoveResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The filesystem path.
    pub path: String,
    /// The former filesystem path.
    pub previous_path: String,
    /// Which relocation steps landed.
    #[serde(flatten)]
    pub changes: RelocationChanges,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// Facts about a project relocation, including any move that could not be rolled back.
#[derive(Debug, Default, Serialize)]
pub struct RelocationChanges {
    /// Whether the registry points at the new name or location.
    pub relocated: bool,
    /// Whether the project directory moved and was not moved back.
    pub directory_moved: bool,
}

/// The machine result of a project creation: `project clone` and `project init`.
/// The workspace is the root workspace that the new project starts with.
#[derive(Serialize)]
pub struct ProjectCreationResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The filesystem path.
    pub path: String,
    /// The workspace name.
    pub workspace: Option<String>,
    /// Whether the project was registered.
    pub registered: bool,
    /// Paths that rollback could not remove.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cleanup_failed_paths: Vec<String>,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The machine result of `add` and `branch`. The branch is null for a detached checkout. The parent
/// is null for a root workspace. The reparented list holds the child that `--parent-of` moves onto
/// the new workspace, and is empty otherwise.
#[derive(Debug, Serialize)]
pub struct WorkspaceCreationResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The workspace name.
    pub workspace: &'a str,
    /// The filesystem path.
    pub path: String,
    /// The Git branch, if one exists.
    pub branch: Option<String>,
    /// The parent, if one exists.
    pub parent: Option<String>,
    /// The parent changes.
    pub reparented: Vec<ParentChange>,
    /// Whether the new worktree was created.
    pub worktree_created: bool,
    /// Whether the workspace metadata was written.
    pub metadata_updated: bool,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// One worktree link that a repair rebuilt, or will rebuild in a dry run.
#[derive(Serialize)]
pub struct RebuiltLink {
    /// The workspace name.
    pub workspace: String,
    /// The Git branch, if one exists.
    pub branch: String,
}

/// One broken worktree link that a repair cannot rebuild, with the reason as one stable code and
/// one message.
#[derive(Serialize)]
pub struct UnrepairableLink {
    /// The workspace name.
    pub workspace: String,
    /// The stable reason code.
    pub reason: &'static str,
    /// The reason in human-readable form.
    pub message: String,
    /// The Git branch, if one exists.
    pub branch: Option<String>,
    /// The workspace that holds the branch, if known.
    pub holder: Option<String>,
}

/// The machine result of both repair modes. `dry_run` says which mode ran, and `links_checked` says
/// whether the worktree-link half ran at all. A dry run reports what it would change, and a real
/// run reports what it changed.
#[derive(Serialize)]
pub struct RepairResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// Whether this is a preview.
    pub dry_run: bool,
    /// Whether the worktree links were checked.
    pub links_checked: bool,
    /// The links repaired or selected for repair.
    pub relinked: Vec<RebuiltLink>,
    /// The links repair could not rebuild.
    pub unrepairable: Vec<UnrepairableLink>,
    /// The metadata entries removed or selected for removal.
    pub pruned: Vec<String>,
    /// The parent changes.
    pub reparented: Vec<ParentChange>,
    /// The default selected for clearing, if any.
    pub cleared_default: Option<String>,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// A change to a workspace's parent. No parent means it became a root.
#[derive(Debug, Serialize)]
pub struct ParentChange {
    /// The workspace name.
    pub workspace: String,
    /// The parent, if one exists.
    pub parent: Option<String>,
}

/// The removal of a merge source. The branch is the checked-out branch of the source, and is null
/// for a detached worktree. The deleted_branch is the branch that the removal deleted, and is null
/// when it deleted none. The reparented list holds each child that moved onto the parent of the
/// source.
#[derive(Debug, Serialize)]
pub struct MergeSourceRemoval {
    /// The workspace name.
    pub workspace: String,
    /// The filesystem path.
    pub path: String,
    /// The Git branch, if one exists.
    pub branch: Option<String>,
    /// The branch deleted, if any.
    pub deleted_branch: Option<String>,
    /// The parent changes.
    pub reparented: Vec<ParentChange>,
}

/// The machine result of `merge`. The commits are the revisions that the merge replayed, in replay
/// order, and the list is empty when the source carries none. The removed field holds the removal
/// of the source workspace, and is null when the merge kept it.
#[derive(Debug, Serialize)]
pub struct MergeResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The workspace name.
    pub workspace: &'a str,
    /// The source workspace.
    pub source: &'a str,
    /// Whether the merge squashes its changes.
    pub squash: bool,
    /// Whether to include staged changes.
    pub staged: bool,
    /// Whether to include unstaged changes.
    pub unstaged: bool,
    /// Whether to include untracked changes.
    pub untracked: bool,
    /// The commits selected and applied by the operation.
    pub commits: Vec<Sha>,
    /// What the operation removed.
    pub removed: Option<MergeSourceRemoval>,
    /// Whether the merge applied its selected changes before source cleanup.
    pub merged: bool,
    /// The last known destination HEAD after attempting to apply the merge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The integration plan returned by a merge or rebase preview.
#[derive(Serialize)]
pub struct IntegrationPlan {
    /// The changes the preview describes.
    pub effects: PreviewEffect,
    /// Warnings raised during preparation.
    pub warnings: Vec<String>,
    /// The confirmation prompt.
    pub confirmation: String,
    /// The commits the integration would apply.
    pub applied_commits: Vec<String>,
    /// The commits the integration would drop.
    pub dropped_commits: Vec<String>,
    /// The integration anchors.
    pub anchors: Vec<String>,
    /// The paths with changes.
    pub changed_paths: Vec<String>,
    /// Paths both sides changed.
    pub overlap_paths: Vec<String>,
    /// The requested staged paths.
    pub requested_staged_paths: Vec<String>,
    /// The requested unstaged paths.
    pub requested_unstaged_paths: Vec<String>,
    /// The requested untracked paths.
    pub requested_untracked_paths: Vec<String>,
    /// The untracked paths that would collide.
    pub untracked_collisions: Vec<String>,
    /// Whether the integration would stop.
    pub stopped: bool,
}

/// The machine result of an integration preview.
#[derive(Serialize)]
pub struct IntegrationPreview {
    /// The proposed changes.
    pub plan: IntegrationPlan,
}

/// The machine result of merge or rebase recovery.
#[derive(Debug, Serialize)]
pub struct IntegrationRecoveryResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The workspace name.
    pub workspace: &'a str,
    /// The in-progress or recovered Git operation.
    pub operation: &'a str,
    /// The result of the operation.
    pub outcome: &'a str,
    /// The workspace's HEAD commit, if it can be read.
    pub head: Option<String>,
    /// Whether the operation cleared the saved recovery state.
    pub metadata_cleared: bool,
    /// The parent change applied by a successful rebase continuation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reparented: Option<ParentChange>,
    /// The hooks attempted during recovery.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The machine result of `rebase`.
#[derive(Serialize)]
pub struct RebaseResult<'a> {
    /// The project name.
    pub project: &'a str,
    /// The workspace name.
    pub workspace: &'a str,
    /// The base workspace.
    pub base: &'a str,
    /// The base workspace's HEAD commit.
    pub base_head: String,
    /// The original HEAD commit.
    pub previous_head: String,
    /// Whether the operation selected all eligible commits.
    pub all: bool,
    /// The result of the operation.
    pub outcome: &'static str,
    /// The workspace's last known HEAD after a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The operation's pre- and post-hook reports.
    #[serde(flatten)]
    pub hooks: HookReports,
}

/// The machine result of one snapshot: `snapshot`, `snapshot create`, and each entry of
/// `snapshot list`.
#[derive(Debug, Serialize)]
pub struct SnapshotResult {
    /// The archive's identity and path.
    #[serde(flatten)]
    pub snapshot: Snapshot,
    /// The archive size in bytes.
    pub bytes: u64,
}

/// The machine record of one unrepairable worktree link.
pub fn unrepairable_link(name: &str, why: &Unrepairable) -> UnrepairableLink {
    match why {
        Unrepairable::NotAWorktree => UnrepairableLink {
            workspace: name.to_string(),
            reason: "not_a_worktree",
            message: "not a worktree".to_string(),
            branch: None,
            holder: None,
        },
        Unrepairable::NoBranch => UnrepairableLink {
            workspace: name.to_string(),
            reason: "no_branch",
            message: "no recorded branch".to_string(),
            branch: None,
            holder: None,
        },
        Unrepairable::MissingBranch(branch) => UnrepairableLink {
            workspace: name.to_string(),
            reason: "missing_branch",
            message: format!("recorded branch {branch} does not exist"),
            branch: Some(branch.clone()),
            holder: None,
        },
        Unrepairable::BranchInUse { branch, holder } => UnrepairableLink {
            workspace: name.to_string(),
            reason: "branch_in_use",
            message: format!("branch {branch} is checked out in {holder}"),
            branch: Some(branch.clone()),
            holder: Some(holder.clone()),
        },
        Unrepairable::RebuildFailed(error) => UnrepairableLink {
            workspace: name.to_string(),
            reason: "rebuild_failed",
            message: format!("rebuild failed: {error}"),
            branch: None,
            holder: None,
        },
    }
}

/// Builds the `list` machine entries for `names`, from the parent edges that `meta` gives.
pub fn workspace_list<'a>(
    names: &[&'a str],
    edges: &'a HashMap<String, String>,
) -> Vec<WorkspaceListEntry<'a>> {
    names
        .iter()
        .map(|&name| WorkspaceListEntry {
            name,
            parent: edges.get(name).map(String::as_str),
        })
        .collect()
}

/// Commit counts relative to the upstream branch.
#[derive(Serialize)]
pub struct RemoteStatus {
    /// The number of local commits not on the other branch.
    pub ahead: usize,
    /// The number of commits not yet present locally.
    pub behind: usize,
}

/// The workspace's relationship to its parent.
#[derive(Serialize)]
pub struct ParentStatus {
    /// The name.
    pub name: String,
    /// The number of commits behind the parent.
    pub commits_behind: Option<usize>,
    /// The number of commits ahead of the parent.
    pub commits_ahead: Option<usize>,
    /// Whether the parent rewrote its history.
    pub rewritten: bool,
    /// The common replay base, if known.
    pub replay_base: Option<String>,
}

/// The kind and progress of an unfinished Git operation.
#[derive(Serialize)]
pub struct InProgress {
    /// The kind of Git operation.
    pub kind: &'static str,
    /// The current step, if Git reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done: Option<usize>,
    /// The number of steps, if Git reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
}

/// Describes a Git operation that has not finished.
pub fn in_progress(op: InProgressOperation) -> InProgress {
    match op {
        InProgressOperation::Rebase { steps } => InProgress {
            kind: "rebase",
            done: steps.map(|s| s.done),
            total: steps.map(|s| s.total),
        },
        InProgressOperation::Merge => InProgress {
            kind: "merge",
            done: None,
            total: None,
        },
        InProgressOperation::CherryPick => InProgress {
            kind: "cherry_pick",
            done: None,
            total: None,
        },
        InProgressOperation::Revert => InProgress {
            kind: "revert",
            done: None,
            total: None,
        },
    }
}

/// A change at one repository-relative path.
#[derive(Serialize)]
pub struct ChangedFile {
    /// The filesystem path.
    pub path: String,
    /// The status when known.
    pub status: &'static str,
}

/// Worktree and index changes, grouped by status and by path.
#[derive(Serialize)]
pub struct FileChanges {
    /// The number of added paths.
    pub added: usize,
    /// The number of modified paths.
    pub modified: usize,
    /// The number of renamed paths.
    pub renamed: usize,
    /// The number of deleted paths.
    pub deleted: usize,
    /// The number of untracked paths.
    pub untracked: usize,
    /// The number of paths with conflicts.
    pub unmerged: usize,
    /// The selected index changes.
    pub staged: Vec<ChangedFile>,
    /// The selected unstaged changes.
    pub unstaged: Vec<ChangedFile>,
}

/// One entry of the `list` machine result. The parent is `null` for a root workspace.
#[derive(Serialize)]
pub struct WorkspaceListEntry<'a> {
    /// The name.
    pub name: &'a str,
    /// The parent, if one exists.
    pub parent: Option<&'a str>,
}

/// One entry of project-scope `show`'s machine result. `status` is `null` when the status of that
/// workspace does not read.
#[derive(Serialize)]
pub struct WorkspaceStatusEntry<'a> {
    /// The name.
    pub name: &'a str,
    /// The status when known.
    pub status: Option<WorkspaceStatus<'a>>,
}

/// One node of the `tree` machine result. `status` is the same object that `show` returns, and it
/// is `null` when the status of that workspace does not read.
#[derive(Serialize)]
pub struct WorkspaceTreeNode<'a> {
    /// The name.
    pub name: &'a str,
    /// Whether the node is the current workspace.
    pub current: bool,
    /// The status when known.
    pub status: Option<WorkspaceStatus<'a>>,
    /// The direct children.
    pub children: Vec<WorkspaceTreeNode<'a>>,
}

/// The identity, hierarchy, and status of one workspace.
#[derive(Serialize)]
pub struct WorkspaceInspection {
    /// The project name.
    pub project: String,
    /// The name.
    pub name: String,
    /// The filesystem path.
    pub path: String,
    /// The Git branch, if one exists.
    pub branch: Option<String>,
    /// The workspace's HEAD commit.
    pub head: String,
    /// The parent, if one exists.
    pub parent: Option<String>,
    /// The root workspace.
    pub root: String,
    /// The direct children.
    pub children: Vec<String>,
    /// The path to the operation's state directory.
    pub state_path: String,
    /// The status when known.
    pub status: InspectedWorkspaceStatus,
}

/// The status dimensions returned by workspace inspection.
#[derive(Serialize)]
pub struct InspectedWorkspaceStatus {
    /// The Git branch, if one exists.
    pub branch: Option<String>,
    /// The parent, if one exists.
    pub parent: Option<ParentStatus>,
    /// The status of the upstream branch, if configured.
    pub remote: Option<RemoteStatus>,
    /// The in-progress or recovered Git operation.
    pub operation: Option<InProgress>,
    /// Worktree and index changes.
    pub files: FileChanges,
}

/// The configuration, workspaces, and repair state of one project.
#[derive(Serialize)]
pub struct ProjectInspection {
    /// The project name.
    pub project: String,
    /// The filesystem path.
    pub path: String,
    /// The project configuration directory.
    pub config_path: String,
    /// The path to the operation's state directory.
    pub state_path: String,
    /// The path to the authored metadata.
    pub metadata_config_path: String,
    /// The path to the derived metadata.
    pub metadata_state_path: String,
    /// The default workspace, if configured.
    pub default: Option<String>,
    /// The configured branch prefix, if any.
    pub branch_prefix: Option<String>,
    /// The project's workspaces.
    pub workspaces: Vec<ListEntryOwned>,
    /// Whether configuration and state exist.
    pub configuration: ConfigurationState,
    /// The project's repair state.
    pub repair: RepairState,
}

/// A workspace and its parent in a project inspection.
#[derive(Serialize)]
pub struct ListEntryOwned {
    /// The name.
    pub name: String,
    /// The parent, if one exists.
    pub parent: Option<String>,
}

/// Which project configuration and state locations exist.
#[derive(Serialize)]
pub struct ConfigurationState {
    /// Whether the configuration directory exists.
    pub config_exists: bool,
    /// Whether the state directory exists.
    pub state_exists: bool,
}

/// The metadata changes that repair would make.
#[derive(Serialize)]
pub struct RepairState {
    /// Whether repair has metadata changes to apply.
    pub needed: bool,
    /// The metadata entries removed or selected for removal.
    pub pruned: Vec<String>,
    /// The parent changes.
    pub reparented: Vec<ParentChange>,
}

/// The current status of one workspace.
#[derive(Serialize)]
pub struct WorkspaceStatus<'a> {
    /// The name.
    pub name: &'a str,
    /// The Git branch, if one exists.
    pub branch: Option<&'a str>,
    /// The parent, if one exists.
    pub parent: Option<ParentStatus>,
    /// The status of the upstream branch, if configured.
    pub remote: Option<RemoteStatus>,
    /// The in-progress or recovered Git operation.
    pub operation: Option<InProgress>,
    /// Worktree and index changes.
    pub files: FileChanges,
}

fn changed_file(path: &Path, status: GitFileStatus) -> ChangedFile {
    let status = match status {
        GitFileStatus::Added => "added",
        GitFileStatus::Modified => "modified",
        GitFileStatus::Deleted => "deleted",
        GitFileStatus::Untracked => "untracked",
        GitFileStatus::Renamed => "renamed",
        GitFileStatus::Unmerged => "unmerged",
    };
    ChangedFile {
        path: path.display().to_string(),
        status,
    }
}

/// Reports a workspace's status using the supplied project metadata.
pub fn workspace_status<'a>(
    info: &'a WorkspaceInfo,
    meta: &'a ProjectMeta,
    name: &'a str,
) -> WorkspaceStatus<'a> {
    let counts = info.git_status.all_counts();
    let count = |status| counts.get(&status).copied().unwrap_or(0);
    WorkspaceStatus {
        name,
        branch: meta
            .workspaces
            .get(name)
            .and_then(|ws| ws.branch.as_deref()),
        parent: info.parent.as_ref().map(|p| ParentStatus {
            name: p.name.clone(),
            commits_behind: p.relation.behind.as_ref().map(Vec::len),
            commits_ahead: p.relation.ahead.as_ref().map(Vec::len),
            rewritten: p.rewritten,
            replay_base: p.replay_base.as_ref().map(|sha| sha.sha()),
        }),
        remote: info.remote.map(|r| RemoteStatus {
            ahead: r.ahead,
            behind: r.behind,
        }),
        operation: info.operation.map(in_progress),
        files: FileChanges {
            added: count(GitFileStatus::Added),
            modified: count(GitFileStatus::Modified),
            renamed: count(GitFileStatus::Renamed),
            deleted: count(GitFileStatus::Deleted),
            untracked: count(GitFileStatus::Untracked),
            unmerged: count(GitFileStatus::Unmerged),
            staged: info
                .git_status
                .index
                .iter()
                .map(|(path, status)| changed_file(path, *status))
                .collect(),
            unstaged: info
                .git_status
                .worktree
                .iter()
                .map(|(path, status)| changed_file(path, *status))
                .collect(),
        },
    }
}

/// Builds one node of the `tree` machine result, and its subtree. Children sort by name, so the
/// machine result keeps the order that the text tree renders.
pub fn workspace_tree_node<'a>(
    name: &'a str,
    children_of: &HashMap<&'a str, Vec<&'a str>>,
    info_map: &'a HashMap<String, WorkspaceInfo>,
    meta: &'a ProjectMeta,
    current: Option<&str>,
) -> WorkspaceTreeNode<'a> {
    let mut children: Vec<&str> = children_of.get(name).cloned().unwrap_or_default();
    children.sort_unstable();
    WorkspaceTreeNode {
        name,
        current: current == Some(name),
        status: info_map
            .get(name)
            .map(|info| workspace_status(info, meta, name)),
        children: children
            .into_iter()
            .map(|child| workspace_tree_node(child, children_of, info_map, meta, current))
            .collect(),
    }
}

/// Builds the `tree` machine nodes for every root of `trees`, and the roots and children that each
/// root derives from its own [`WorkspaceTree`].
pub fn workspace_tree<'a>(
    trees: &'a [WorkspaceTree],
    info_map: &'a HashMap<String, WorkspaceInfo>,
    meta: &'a ProjectMeta,
    mark: Option<&str>,
) -> Vec<WorkspaceTreeNode<'a>> {
    let mut children_of: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for tree in trees {
        for node in tree.nodes() {
            match tree.parent_name(node) {
                Some(parent) => children_of.entry(parent).or_default().push(node.name()),
                None => roots.push(node.name()),
            }
        }
    }
    roots
        .into_iter()
        .map(|root| workspace_tree_node(root, &children_of, info_map, meta, mark))
        .collect()
}

/// Reports the repair's planned or applied changes.
pub fn repair_result<'a>(
    project: &'a Project,
    plan: &RepairPlan,
    relinks: &RelinkPlan,
    dry_run: bool,
    links_checked: bool,
) -> RepairResult<'a> {
    let mut report = RepairResult::new(project, dry_run);
    report.record_links(relinks, links_checked);
    report.record_metadata(plan);
    report
}

impl<'a> RepairResult<'a> {
    /// Starts a repair result before any work has been done.
    pub fn new(project: &'a Project, dry_run: bool) -> Self {
        Self {
            project: project.name(),
            dry_run,
            links_checked: false,
            relinked: Vec::new(),
            unrepairable: Vec::new(),
            pruned: Vec::new(),
            reparented: Vec::new(),
            cleared_default: None,
            hooks: HookReports::default(),
        }
    }

    /// Records links selected by a dry run or rebuilt by a real repair.
    pub fn record_links(&mut self, relinks: &RelinkPlan, links_checked: bool) {
        self.links_checked = links_checked;
        self.relinked = relinks
            .relinks()
            .iter()
            .map(|link| RebuiltLink {
                workspace: link.workspace.clone(),
                branch: link.branch.clone(),
            })
            .collect();
        self.unrepairable = relinks
            .unrepairable()
            .iter()
            .map(|(name, why)| unrepairable_link(name, why))
            .collect();
    }

    /// Records metadata changes selected by a dry run or written by a real repair.
    pub fn record_metadata(&mut self, plan: &RepairPlan) {
        self.pruned = plan.pruned().to_vec();
        self.reparented = plan
            .reparented()
            .map(|(workspace, parent)| ParentChange {
                workspace: workspace.to_string(),
                parent: parent.map(str::to_string),
            })
            .collect();
        self.cleared_default = plan.stale_default().map(str::to_string);
    }
}

/// Direct children or siblings of a workspace, in name order.
#[derive(Serialize)]
#[serde(transparent)]
pub struct WorkspaceNames(pub Vec<String>);

/// Registered projects keyed by name.
#[derive(Serialize)]
#[serde(transparent)]
pub struct RegisteredProjects(pub BTreeMap<String, String>);

/// Entries in a workspace list.
#[derive(Serialize)]
#[serde(transparent)]
pub struct WorkspaceList<'a>(pub Vec<WorkspaceListEntry<'a>>);

/// Roots of the workspace forest.
#[derive(Serialize)]
#[serde(transparent)]
pub struct WorkspaceForest<'a>(pub Vec<WorkspaceTreeNode<'a>>);

/// Status for each workspace in a project.
#[derive(Serialize)]
#[serde(transparent)]
pub struct ProjectStatus<'a>(pub Vec<WorkspaceStatusEntry<'a>>);

/// Snapshot archives in a project.
#[derive(Serialize)]
#[serde(transparent)]
pub struct SnapshotList(pub Vec<SnapshotResult>);

/// The machine protocol identity and supported actions.
#[derive(Serialize)]
pub struct Capabilities {
    /// The protocol identifier.
    pub protocol: &'static str,
    /// The protocol version.
    pub version: u32,
    /// The protocol features this server supports.
    pub features: &'static [&'static str],
    /// Actions grouped by purpose.
    pub groups: ActionGroups,
    /// The contract of each named action.
    pub actions: BTreeMap<&'static str, ActionCapability>,
}

/// The protocol action groups.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionGroups {
    /// Workspace and project reads.
    pub reads: &'static [&'static str],
    /// Workspace and project changes.
    pub managed_writes: &'static [&'static str],
    /// Actions that integrate changes or handle snapshots.
    pub integrations: &'static [&'static str],
    /// Other commands.
    pub commands: &'static [&'static str],
}

/// The input and result contract of one machine action.
#[derive(Serialize)]
pub struct ActionCapability {
    /// What the action does.
    pub description: String,
    /// The action group.
    pub group: &'static str,
    /// Whether the action is read-only, writes, or depends on its input.
    pub effect: &'static str,
    /// Accepted input fields.
    pub fields: &'static [&'static str],
    /// Required input fields.
    pub required: &'static [&'static str],
    /// Named input constraints.
    pub constraints: &'static [&'static str],
    /// The command arguments for the action.
    pub arguments: [&'static str; 1],
    /// The result's top-level JSON shape.
    pub result: &'static str,
}
