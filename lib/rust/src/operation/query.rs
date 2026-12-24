use std::collections::HashSet;

use crate::{
    error::{Error, Result},
    project::Project,
    registry::GlobalState,
    revision::Revision,
    scope::Scope,
    workspace::{Workspace, plan_repair},
};

use super::results::{
    ConfigurationState, CurrentProjectResult, CurrentWorkspaceResult, InspectedWorkspaceStatus,
    ListEntryOwned, ParentChange, PathResult, ProjectInspection, RegisteredProjects, RepairState,
    WorkspaceInspection, WorkspaceNameResult, WorkspaceNames, workspace_status,
};

/// Reads the identity of a resolved workspace.
pub fn current_workspace(ws: &Workspace) -> CurrentWorkspaceResult<'_> {
    CurrentWorkspaceResult {
        project: ws.project().name(),
        name: ws.name(),
    }
}

/// Reads the name and directory of a resolved project.
pub fn current_project(project: &Project) -> CurrentProjectResult<'_> {
    CurrentProjectResult {
        project: project.name(),
        path: project.path().display().to_string(),
    }
}

/// Reads the path and kind of a resolved scope.
pub fn scope_path(scope: &Scope) -> PathResult<'static> {
    let (path, scope) = match scope {
        Scope::Workspace(ws) => (ws.path().display().to_string(), "workspace"),
        Scope::Project(project) => (project.path().display().to_string(), "project"),
    };
    PathResult { path, scope }
}

/// Lists the projects recorded in the registry.
pub fn projects(state: &GlobalState) -> Result<RegisteredProjects> {
    Ok(RegisteredProjects(
        Project::all(state)?
            .iter()
            .map(|project| {
                (
                    project.name().to_string(),
                    project.path().display().to_string(),
                )
            })
            .collect(),
    ))
}

/// Reads the name of a workspace's root.
pub fn root(ws: &Workspace) -> Result<WorkspaceNameResult> {
    let meta = ws.project().metadata().read()?;
    Ok(WorkspaceNameResult {
        name: ws.root_workspace(&meta)?.name().to_string(),
    })
}

/// Reads the name of a workspace's parent.
pub fn parent(ws: &Workspace) -> Result<WorkspaceNameResult> {
    let meta = ws.project().metadata().read()?;
    let parent = ws
        .parent_workspace(&meta)
        .ok_or_else(|| Error::NoParentWorkspace(ws.name().to_string()))?;
    Ok(WorkspaceNameResult {
        name: parent.name().to_string(),
    })
}

/// Lists the direct children of a workspace.
pub fn children(ws: &Workspace) -> Result<WorkspaceNames> {
    let meta = ws.project().metadata().read()?;
    Ok(WorkspaceNames(
        ws.children(&meta)?
            .iter()
            .map(|ws| ws.name().to_string())
            .collect(),
    ))
}

/// Lists the other workspaces that share a parent with this one.
pub fn siblings(ws: &Workspace) -> Result<WorkspaceNames> {
    let meta = ws.project().metadata().read()?;
    Ok(WorkspaceNames(
        ws.siblings(&meta)?
            .iter()
            .map(|ws| ws.name().to_string())
            .collect(),
    ))
}

/// Reads a workspace's identity, parent, children, and Git status.
pub fn inspect_workspace(ws: &Workspace) -> Result<WorkspaceInspection> {
    let meta = ws.project().metadata().read()?;
    let info = ws.info(&meta)?;
    let root = ws.root_workspace(&meta)?;
    let children = ws
        .children(&meta)?
        .iter()
        .map(|w| w.name().to_string())
        .collect();
    let head = ws.worktree()?.head()?;
    let status = workspace_status(&info, &meta, ws.name());
    Ok(WorkspaceInspection {
        project: ws.project().name().to_string(),
        name: ws.name().to_string(),
        path: ws.path().display().to_string(),
        branch: status.branch.map(str::to_string),
        head: head.sha(),
        parent: status.parent.as_ref().map(|p| p.name.clone()),
        root: root.name().to_string(),
        children,
        state_path: ws.state_path().display().to_string(),
        status: InspectedWorkspaceStatus {
            branch: status.branch.map(str::to_string),
            parent: status.parent,
            remote: status.remote,
            operation: status.operation,
            files: status.files,
        },
    })
}

/// Reads a project's identity, settings, workspace hierarchy, and repair state.
pub fn inspect_project(project: &Project) -> Result<ProjectInspection> {
    let meta = project.metadata().read()?;
    let workspaces = project.workspaces()?;
    let known: HashSet<&str> = workspaces.iter().map(|w| w.name()).collect();
    let edges = meta.edges(&known);
    let plan = plan_repair(project, &meta)?;
    Ok(ProjectInspection {
        project: project.name().to_string(),
        path: project.path().display().to_string(),
        config_path: project.config_path().display().to_string(),
        state_path: project.state_path().display().to_string(),
        metadata_config_path: project.metadata_config_path().display().to_string(),
        metadata_state_path: project.metadata_state_path().display().to_string(),
        default: meta.default,
        branch_prefix: meta.branch_prefix,
        workspaces: workspaces
            .iter()
            .map(|ws| ListEntryOwned {
                name: ws.name().to_string(),
                parent: edges.get(ws.name()).cloned(),
            })
            .collect(),
        configuration: ConfigurationState {
            config_exists: project.config_path().exists(),
            state_exists: project.state_path().exists(),
        },
        repair: RepairState {
            needed: !plan.is_empty(),
            pruned: plan.pruned().to_vec(),
            reparented: plan
                .reparented()
                .map(|(workspace, parent)| ParentChange {
                    workspace: workspace.to_string(),
                    parent: parent.map(str::to_string),
                })
                .collect(),
        },
    })
}
