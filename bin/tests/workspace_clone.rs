use std::{fs, path::Path, process::Command};

mod common;

use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, workspace: Option<&str>, args: &[&str]) -> Value {
        let output = Command::new(common::subspace_binary())
            .args(["--json", "--no-interactive"])
            .args(args)
            .current_dir(
                workspace
                    .map(|name| self.dir.path().join("p/worktrees").join(name))
                    .unwrap_or_else(|| self.dir.path().to_path_buf()),
            )
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "init.defaultBranch")
            .env("GIT_CONFIG_VALUE_0", "main")
            .env_remove("PROJECT_NAME")
            .env_remove("PROJECT_PATH")
            .env_remove("SUBSPACE_PROJECT")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn commit(&self, workspace: &str, file: &str) {
        let path = self.dir.path().join("p/worktrees").join(workspace);
        fs::write(path.join(file), file).unwrap();
        self.git(&path, &["add", file]);
        self.git(
            &path,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                file,
            ],
        );
    }

    fn git(&self, path: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(path)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
}

#[test]
fn branch_from_a_child_uses_the_selected_parent_and_default_start() {
    let fixture = Fixture::new();
    let project = fixture.dir.path().join("p");
    fixture.run(
        None,
        &["project", "init", project.to_str().unwrap(), "--name", "p"],
    );
    fixture.commit("main", "base");
    fixture.run(Some("main"), &["branch", "child"]);
    fixture.commit("child", "child-only");
    fixture.commit("main", "main-only");
    let main = fixture.run(Some("main"), &["inspect", "workspace"]);
    let child = fixture.run(Some("child"), &["inspect", "workspace"]);
    assert_ne!(main["head"], child["head"]);

    for (name, reference, start) in [
        ("sibling", None, &main["head"]),
        ("from-origin", Some("@current"), &child["head"]),
    ] {
        let mut args = vec!["-w", "main", "branch", name];
        args.extend(reference);
        let mut preview_args = vec!["--preview"];
        preview_args.extend_from_slice(&args);
        let preview = fixture.run(Some("child"), &preview_args);
        let effects = &preview["plan"]["effects"];
        assert_eq!(effects["parent"], "main");
        assert!(!project.join("worktrees").join(name).exists());

        let created = fixture.run(Some("child"), &args);
        assert_eq!(created["parent"], effects["parent"]);
        let inspected = fixture.run(Some(name), &["inspect", "workspace"]);
        assert_eq!(inspected["parent"], created["parent"]);
        assert_eq!(&inspected["head"], start);
    }
}

#[test]
fn clone_preserves_source_fork_point_for_rebase() {
    let fixture = Fixture::new();
    let project = fixture.dir.path().join("p");
    fixture.run(
        None,
        &["project", "init", project.to_str().unwrap(), "--name", "p"],
    );
    let main = project.join("worktrees/main");
    fixture.git(&main, &["config", "user.name", "Test"]);
    fixture.git(&main, &["config", "user.email", "test@example.com"]);
    fixture.commit("main", "base");
    fixture.run(Some("main"), &["branch", "parent"]);
    fixture.commit("parent", "inherited");
    fixture.run(Some("parent"), &["branch", "source"]);
    fixture.commit("source", "own");
    let clone = fixture.run(Some("source"), &["clone", "pr"]);
    assert_eq!(clone["parent"], "parent");
    fixture.run(Some("pr"), &["rebase", "main"]);
    let path = project.join("worktrees/pr");
    assert!(path.join("own").exists());
    assert!(!path.join("inherited").exists());
    let show = fixture.run(Some("pr"), &["show"]);
    assert_eq!(show["parent"]["name"], "main");
    assert!(project.join("worktrees/source/inherited").exists());
}
