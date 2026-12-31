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
        let (ok, result) = self.run_result(workspace, args);
        assert!(ok, "{args:?}: {result}");
        result
    }

    fn run_result(&self, workspace: Option<&str>, args: &[&str]) -> (bool, Value) {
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
        (
            output.status.success(),
            serde_json::from_slice(&output.stdout).unwrap(),
        )
    }

    fn project(&self) -> std::path::PathBuf {
        self.dir.path().join("p")
    }

    fn init_committed_project(&self) {
        self.run(
            None,
            &[
                "project",
                "init",
                self.project().to_str().unwrap(),
                "--name",
                "p",
            ],
        );
        self.commit("main", "base");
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

#[test]
fn a_standalone_clone_is_not_a_workspace_or_project_anchor() {
    let fixture = Fixture::new();
    fixture.init_committed_project();
    let worktrees = fixture.project().join("worktrees");
    fixture.git(&worktrees, &["clone", "-q", "main", "aaa"]);
    fs::write(worktrees.join("aaa/keep"), "standalone data").unwrap();

    let list = fixture.run(None, &["-P", "p", "list"]);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "main");
    for (cwd, args) in [
        (None, &["-P", "p", "-w", "aaa", "inspect", "workspace"][..]),
        (Some("aaa"), &["inspect", "workspace"][..]),
    ] {
        let (ok, result) = fixture.run_result(cwd, args);
        assert!(!ok, "{args:?}: {result}");
    }
    let (ok, result) = fixture.run_result(None, &["remove", "p/aaa", "--force"]);
    assert!(!ok);
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("workspace not found")
    );
    assert!(!fixture.run_result(Some("main"), &["add", "aaa"]).0);

    fixture.run(
        None,
        &["-P", "p", "add", "only-in-project", "HEAD", "--detach"],
    );
    fixture.run(Some("main"), &["remove", "only-in-project", "--force"]);
    fs::rename(worktrees.join("main"), fixture.project().join("offline")).unwrap();
    let (ok, result) = fixture.run_result(None, &["-P", "p", "add", "new", "main", "--detach"]);
    assert!(!ok, "{result}");
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no valid worktree")
    );
    let repair = fixture.run(None, &["repair", "p"]);
    assert_eq!(repair["pruned"], serde_json::json!(["main"]));
    assert_eq!(
        fixture.run(None, &["-P", "p", "list"]),
        serde_json::json!([])
    );
    assert_eq!(
        fs::read_to_string(worktrees.join("aaa/keep")).unwrap(),
        "standalone data"
    );
}

#[test]
fn detached_root_registration_survives_rename_and_is_removed_by_repair() {
    let fixture = Fixture::new();
    fixture.init_committed_project();
    let main = fixture.run(Some("main"), &["inspect", "workspace"]);
    fixture.run(Some("main"), &["add", "detached", "--detach"]);
    fixture.run(None, &["rename", "p/detached", "renamed"]);
    let renamed = fixture.run(Some("renamed"), &["inspect", "workspace"]);
    assert_eq!(renamed["head"], main["head"]);
    assert!(renamed["branch"].is_null());
    assert!(renamed["parent"].is_null());
    fixture.run(Some("renamed"), &["branch", "survivor"]);

    fs::remove_dir_all(fixture.project().join("worktrees/renamed")).unwrap();
    assert!(
        !fixture
            .run_result(Some("main"), &["add", "renamed", "--detach"])
            .0
    );
    let preview = fixture.run(None, &["repair", "p", "--dry-run"]);
    assert_eq!(preview["pruned"], serde_json::json!(["renamed"]));
    assert_eq!(
        fixture.run(None, &["-P", "p", "list"])[1]["name"],
        "renamed"
    );
    let applied = fixture.run(None, &["repair", "p"]);
    assert_eq!(
        applied["reparented"],
        serde_json::json!([{"workspace": "survivor", "parent": null}])
    );
    assert!(fixture.run(Some("survivor"), &["inspect", "workspace"])["parent"].is_null());
    fixture.run(Some("main"), &["add", "renamed", "--detach"]);
}

#[test]
fn repair_reports_present_mismatches_without_rebuilding_them() {
    let fixture = Fixture::new();
    fixture.init_committed_project();
    let worktrees = fixture.project().join("worktrees");
    fixture.run(Some("main"), &["branch", "child"]);
    fixture.git(&worktrees.join("child"), &["switch", "-q", "-c", "other"]);
    fs::create_dir(worktrees.join("foreign")).unwrap();
    fs::write(
        worktrees.join("foreign/.git"),
        "gitdir: /missing/worktrees/foreign\n",
    )
    .unwrap();
    let link = fs::read(worktrees.join("child/.git")).unwrap();

    let repair = fixture.run(None, &["repair", "p"]);
    let mismatches = repair["unrepairable"].as_array().unwrap();
    assert_eq!(mismatches.len(), 1);
    assert_eq!(mismatches[0]["workspace"], "child");
    assert_eq!(mismatches[0]["reason"], "branch_mismatch");
    assert!(
        !fixture
            .run_result(None, &["remove", "p/child", "--force"])
            .0
    );
    assert_eq!(fs::read(worktrees.join("child/.git")).unwrap(), link);
    let branch = Command::new("git")
        .arg("-C")
        .arg(worktrees.join("child"))
        .args(["branch", "--show-current"])
        .output()
        .unwrap();
    assert!(branch.status.success());
    assert_eq!(String::from_utf8(branch.stdout).unwrap().trim(), "other");
    assert!(worktrees.join("foreign/.git").is_file());
}

#[test]
fn repair_and_remove_leave_a_foreign_worktree_alone() {
    let fixture = Fixture::new();
    fixture.init_committed_project();
    let worktrees = fixture.project().join("worktrees");
    fixture.run(Some("main"), &["branch", "child"]);
    let child = worktrees.join("child");
    let offline = fixture.dir.path().join("offline");
    fixture.git(
        &worktrees.join("main"),
        &[
            "worktree",
            "move",
            child.to_str().unwrap(),
            offline.to_str().unwrap(),
        ],
    );
    fixture.git(
        fixture.dir.path(),
        &["clone", "-q", "p/worktrees/main", "foreign"],
    );
    fixture.git(
        &fixture.dir.path().join("foreign"),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "child",
            child.to_str().unwrap(),
        ],
    );
    let link = fs::read(child.join(".git")).unwrap();

    let repair = fixture.run(None, &["repair", "p"]);
    assert_eq!(repair["unrepairable"][0]["workspace"], "child");
    assert_eq!(repair["unrepairable"][0]["reason"], "wrong_repository");
    let (ok, result) = fixture.run_result(None, &["remove", "p/child", "--force"]);
    assert!(!ok, "{result}");
    assert_eq!(fs::read(child.join(".git")).unwrap(), link);
    assert!(offline.join(".git").is_file());
}

#[test]
fn force_abort_without_stored_state_is_a_noop() {
    let fixture = Fixture::new();
    fixture.init_committed_project();
    let original = fixture.run(Some("main"), &["inspect", "workspace"]);
    for operation in ["merge", "rebase"] {
        fixture.run(Some("main"), &[operation, "--abort", "--force"]);
    }
    assert_eq!(
        fixture.run(Some("main"), &["inspect", "workspace"])["head"],
        original["head"]
    );
}
