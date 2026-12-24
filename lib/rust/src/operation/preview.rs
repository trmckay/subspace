use std::path::PathBuf;

use serde::Serialize;

use super::results::ParentChange;

/// One preview effect the preview describes.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewEffect {
    /// Changes a stored setting.
    Setting(SettingEffect),
    /// Changes a project's registration or location.
    Project {
        /// The proposed project operation.
        project: ProjectEffect,
    },
    /// Changes a workspace or its metadata.
    Workspace(WorkspaceEffect),
    /// Creates or restores a snapshot.
    Snapshot(SnapshotEffect),
    /// Integrates changes between workspaces.
    Integration(IntegrationEffect),
}

/// One project effect the preview describes.
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ProjectEffect {
    /// Removes a resource.
    Remove(ProjectRemovalEffect),
    /// Renames a resource.
    Rename(ProjectRenameEffect),
    /// Moves a project.
    Move(ProjectMoveEffect),
    /// Copies an existing resource.
    Clone(ProjectCloneEffect),
    /// Initializes a new project.
    Init(ProjectInitEffect),
}

/// One workspace effect the preview describes.
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum WorkspaceEffect {
    /// Creates a workspace.
    Add(WorkspaceCreationEffect),
    /// Copies an existing resource.
    Clone(WorkspaceCreationEffect),
    /// Removes a resource.
    Remove(WorkspaceRemovalEffect),
    /// Renames a resource.
    Rename(WorkspaceRenameEffect),
    /// Repairs workspace metadata.
    Repair(WorkspaceRepairEffect),
}

/// One snapshot effect the preview describes.
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum SnapshotEffect {
    /// Creates an archive.
    Create(SnapshotCreationEffect),
    /// Restores a workspace from an archive.
    Restore(SnapshotRestoreEffect),
}

/// One integration effect the preview describes.
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum IntegrationEffect {
    /// Merges source changes into the destination.
    Merge(MergeEffect),
    /// Replays or reanchors a workspace onto a base.
    Rebase(RebaseEffect),
}

/// The details of a planned setting.
#[derive(Serialize)]
pub struct SettingEffect {
    /// The setting to change.
    pub setting: &'static str,
    /// The project affected by the operation.
    pub project: String,
    /// The workspace affected by the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The current value or name.
    pub from: Option<String>,
    /// The proposed value or name.
    pub to: Option<String>,
}

/// The details of a planned project removal.
#[derive(Serialize)]
pub struct ProjectRemovalEffect {
    /// The resource name.
    pub name: String,
    /// The filesystem path.
    pub path: PathBuf,
    /// Whether to delete project directories.
    pub remove_directory: bool,
    /// The configuration directory.
    pub config: PathBuf,
    /// The state directory.
    pub state: PathBuf,
}

/// The details of a planned project rename.
#[derive(Serialize)]
pub struct ProjectRenameEffect {
    /// The current value or name.
    pub from: String,
    /// The proposed value or name.
    pub to: String,
    /// The current directory.
    pub old_path: PathBuf,
    /// The proposed directory.
    pub new_path: PathBuf,
    /// Whether to move the project directory.
    #[serde(rename = "move")]
    pub moves: bool,
}

/// The details of a planned project move.
#[derive(Serialize)]
pub struct ProjectMoveEffect {
    /// The resource name.
    pub name: String,
    /// The current directory.
    pub old_path: PathBuf,
    /// The proposed directory.
    pub new_path: PathBuf,
}

/// The details of a planned project clone.
#[derive(Serialize)]
pub struct ProjectCloneEffect {
    /// The remote source.
    pub remote: String,
    /// The resource name.
    pub name: String,
    /// The filesystem path.
    pub path: PathBuf,
}

/// The details of a planned project init.
#[derive(Serialize)]
pub struct ProjectInitEffect {
    /// The resource name.
    pub name: String,
    /// The filesystem path.
    pub path: PathBuf,
}

/// The details of a planned workspace creation.
#[derive(Serialize)]
pub struct WorkspaceCreationEffect {
    /// The project affected by the operation.
    pub project: String,
    /// The resource name.
    pub name: String,
    /// The filesystem path.
    pub path: PathBuf,
    /// The parent workspace, if known.
    pub parent: Option<String>,
    /// The child that will move onto the new workspace.
    pub parent_of: Option<String>,
    /// The Git ref.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// The branch, if known.
    pub branch: Option<String>,
    /// Whether to check out a detached HEAD.
    pub detach: bool,
    /// Whether to include staged changes.
    pub staged: bool,
    /// Whether to include unstaged changes.
    pub unstaged: bool,
    /// Whether to include untracked changes.
    pub untracked: bool,
}

/// The details of a planned workspace removal.
#[derive(Serialize)]
pub struct WorkspaceRemovalEffect {
    /// The project affected by the operation.
    pub project: String,
    /// The workspace to remove.
    pub target: WorkspaceRemovalTarget,
    /// Whether to request branch deletion.
    pub delete_branch: bool,
    /// Whether to force removal.
    pub force: bool,
    /// The planned parent changes.
    pub reparented: Vec<ParentChange>,
}

/// The details of a planned workspace removal target.
#[derive(Serialize)]
pub struct WorkspaceRemovalTarget {
    /// The resource name.
    pub name: String,
    /// The filesystem path.
    pub path: PathBuf,
    /// The branch, if known.
    pub branch: Option<String>,
}

/// The details of a planned workspace rename.
#[derive(Serialize)]
pub struct WorkspaceRenameEffect {
    /// The project affected by the operation.
    pub project: String,
    /// The current value or name.
    pub from: String,
    /// The proposed value or name.
    pub to: String,
    /// The current directory.
    pub old_path: PathBuf,
    /// The proposed directory.
    pub new_path: PathBuf,
    /// The branch, if known.
    pub branch: Option<String>,
    /// The parent workspace, if known.
    pub parent: Option<String>,
}

/// The details of a planned workspace repair.
#[derive(Serialize)]
pub struct WorkspaceRepairEffect {
    /// The project affected by the operation.
    pub project: String,
    /// Whether this is the repair dry-run form.
    pub dry_run: bool,
    /// The metadata entries selected for pruning.
    pub pruned: Vec<String>,
    /// The planned parent changes.
    pub reparented: Vec<(String, Option<String>)>,
}

/// The details of a planned snapshot creation.
#[derive(Serialize)]
pub struct SnapshotCreationEffect {
    /// The workspace affected by the operation.
    pub workspace: String,
    /// The Git ref.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit that the ref resolves to.
    pub resolved: String,
    /// The filesystem path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// The details of a planned snapshot restore.
#[derive(Serialize)]
pub struct SnapshotRestoreEffect {
    /// The archive file.
    pub file: String,
    /// The resource name.
    pub name: String,
    /// The Git ref.
    #[serde(rename = "ref")]
    pub reference: String,
}

/// The details of a planned merge.
#[derive(Serialize)]
pub struct MergeEffect {
    /// Whether to select all eligible commits.
    pub all: bool,
    /// The source workspace.
    pub source: String,
    /// The destination workspace.
    pub destination: String,
    /// The source directory.
    pub source_path: PathBuf,
    /// The destination directory.
    pub destination_path: PathBuf,
    /// Whether to squash the changes.
    pub squash: bool,
    /// Whether to include staged changes.
    pub staged: bool,
    /// Whether to include unstaged changes.
    pub unstaged: bool,
    /// Whether to include untracked changes.
    pub untracked: bool,
    /// Whether to remove the source after merging.
    pub remove: bool,
    /// Whether to request branch deletion.
    pub delete_branch: bool,
    /// Commits selected to replay.
    pub applied_commits: Vec<String>,
    /// Commits selected to drop.
    pub dropped_commits: Vec<String>,
    /// Paths touched by the selected changes.
    pub changed_paths: Vec<String>,
    /// Paths that both sides changed.
    pub overlap_paths: Vec<String>,
    /// Staged paths selected for the merge.
    pub requested_staged_paths: Vec<String>,
    /// Unstaged paths selected for the merge.
    pub requested_unstaged_paths: Vec<String>,
    /// Untracked paths selected for the merge.
    pub requested_untracked_paths: Vec<String>,
    /// Untracked paths that would collide.
    pub untracked_collisions: Vec<String>,
}

/// The details of a planned rebase.
#[derive(Serialize)]
pub struct RebaseEffect {
    /// The action name.
    pub action: &'static str,
    /// The workspace affected by the operation.
    pub workspace: String,
    /// The filesystem path.
    pub path: PathBuf,
    /// The requested base workspace, if supplied.
    pub base: Option<String>,
    /// Whether to select all eligible commits.
    pub all: bool,
    /// Whether to autosquash commits.
    pub autosquash: bool,
    /// Whether a rebase is already stopped.
    pub stopped: bool,
    /// Commits selected to replay.
    pub applied_commits: Vec<String>,
    /// Commits selected to drop.
    pub dropped_commits: Vec<String>,
    /// Paths touched by the selected changes.
    pub changed_paths: Vec<String>,
    /// Paths that both sides changed.
    pub overlap_paths: Vec<String>,
    /// The Git revisions used as anchors.
    pub anchors: Vec<String>,
}
