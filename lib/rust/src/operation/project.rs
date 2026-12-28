use std::{fs, path::Path};

use crate::{
    error::{Error, Result},
    hook::{HookReports, HookRunner, Kind, project_fields, workspace_fields},
    project::{Project, ProjectLock, create_project, rollback_creation},
    registry::Registry,
};

use super::{
    MutationProgress, OperationResult,
    results::{ProjectCreationResult, ProjectRemovalResult},
};

/// Removes a confirmed project's registration and optionally its directories.
pub fn remove<'a>(
    project: &'a Project,
    registry: &Registry,
    hooks: &HookRunner,
    remove_directory: bool,
    on_deregistered: impl FnOnce(),
) -> OperationResult<ProjectRemovalResult<'a>> {
    let mut report = ProjectRemovalResult {
        project: project.name(),
        path: project.path().display().to_string(),
        removed: Vec::new(),
        deregistered: false,
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let pending = [(Kind::ProjectRemove, project_fields(project))];
    let outcome = (|| {
        progress.pre(hooks, &pending, &mut report.hooks)?;
        registry.update(|state| {
            state.remove(project.name())?;
            Ok(())
        })?;
        report.deregistered = true;
        progress.applied();
        if remove_directory {
            let path = project.path();
            fs::remove_dir_all(path)?;
            report.removed.push(path.display().to_string());
            for path in [project.config_path(), project.state_path()] {
                if path.exists() {
                    fs::remove_dir_all(&path)?;
                    report.removed.push(path.display().to_string());
                }
            }
        }
        on_deregistered();
        progress.post(hooks, &pending, &mut report.hooks)
    })();
    progress.finish(report, outcome)
}

/// Creates and registers a project with one root workspace.
pub fn create<'a>(
    planned: &'a Project,
    registry: &Registry,
    hooks: &HookRunner,
    lock_holder: &str,
    create_root: impl FnOnce(&Path, &ProjectLock) -> Result<String>,
) -> OperationResult<ProjectCreationResult<'a>> {
    let mut report = ProjectCreationResult {
        project: planned.name(),
        path: planned.path().display().to_string(),
        workspace: None,
        registered: false,
        cleanup_failed_paths: Vec::new(),
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome = (|| {
        progress.pre(
            hooks,
            &[(Kind::ProjectAdd, project_fields(planned))],
            &mut report.hooks,
        )?;
        let (project, lock, workspace) = create_project(
            planned.name().to_string(),
            planned.path(),
            lock_holder,
            create_root,
        )?;
        let registration = (|| {
            project.metadata().update(&lock, |meta| {
                let branch = workspace.name().to_string();
                let entry = meta.workspaces.entry(branch.clone()).or_default();
                entry.branch = Some(branch);
                Ok(())
            })?;
            let canonical_path = project.path().canonicalize()?;
            registry.update(|state| state.insert(project.name(), canonical_path.clone()))?;
            Ok::<_, Error>(canonical_path)
        })();
        drop(lock);
        let canonical_path = match registration {
            Ok(path) => path,
            Err(error) => {
                let error =
                    rollback_creation(error, [project.path(), project.state_path().as_path()]);
                if workspace.worktree().is_ok() {
                    report.workspace = Some(workspace.name().to_string());
                }
                return Err(error);
            }
        };
        report.path = canonical_path.display().to_string();
        report.workspace = Some(workspace.name().to_string());
        report.registered = true;
        progress.applied();
        progress.post(
            hooks,
            &[
                (Kind::ProjectAdd, project_fields(&project)),
                (Kind::WorkspaceAdd, workspace_fields(&workspace)),
            ],
            &mut report.hooks,
        )
    })();
    if let Err(Error::ProjectCreationRollback { failures, .. }) = &outcome {
        report.cleanup_failed_paths = failures
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect();
        progress.applied();
    }
    progress.finish(report, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hook::Stdout, operation::Failure, paths};

    #[test]
    fn early_creation_failure_reports_a_project_path_rollback_cannot_remove() {
        let tmp = tempfile::tempdir().unwrap();
        paths::set_test_home(tmp.path());
        let path = tmp.path().join("demo");
        let planned = Project::new("demo".to_string(), path.clone()).unwrap();
        let registry = Registry::from_env().unwrap();
        let hooks = HookRunner::new(Default::default(), Stdout::Inherit);
        let result = create(&planned, &registry, &hooks, "init", |_, _| {
            fs::rename(&path, tmp.path().join("moved"))?;
            fs::write(&path, "not a directory")?;
            Err(Error::Command("root creation failed".to_string()))
        });
        let Err(error) = result else {
            panic!("root creation should fail");
        };
        assert!(matches!(
            error.failure,
            Failure::Cleanup(Error::ProjectCreationRollback { .. })
        ));
        assert!(error.to_string().contains("root creation failed"));
        let report = error.result.unwrap();
        assert_eq!(report.cleanup_failed_paths, [path.display().to_string()]);
        assert!(!report.registered);
        assert!(report.hooks.is_empty());
        assert!(path.is_file());
        assert!(!planned.state_path().exists());
    }
}
