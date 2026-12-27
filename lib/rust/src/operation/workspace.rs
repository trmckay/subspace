use crate::{
    error::{Error, Result},
    project::Project,
    workspace::Workspace,
};

mod create;
mod merge;

pub use create::{
    BranchMismatch, ConfirmBranch, CreationOptions, CreationPlacement, CreationStart, create,
};
pub use merge::{
    MergeGitStep, MergeInteraction, MergeOptions, MergeOutcome, MergeRemoval, MergeSquash, merge,
    select_merge_commits,
};

/// The uncommitted changes to copy from a source workspace.
#[derive(Debug, Default, Clone, Copy)]
pub struct WorktreeChanges {
    /// Copy staged changes.
    pub staged: bool,
    /// Copy unstaged changes to tracked files.
    pub unstaged: bool,
    /// Copy untracked files.
    pub untracked: bool,
}

impl WorktreeChanges {
    fn any(self) -> bool {
        self.staged || self.unstaged || self.untracked
    }
}

fn require_same_project(project: &Project, workspace: &Workspace) -> Result<()> {
    if workspace.project() != project {
        return Err(Error::CrossProjectTarget {
            expected: project.name().to_string(),
            actual: workspace.full_name(),
        });
    }
    Ok(())
}
