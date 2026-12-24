use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;

mod common;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        let path = fixture.0.path().join("p");
        fixture.success(&["project", "init", path.to_str().unwrap(), "--name", "p"]);
        let status = fixture
            .command("git")
            .current_dir(fixture.workspace("main"))
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "base",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        fixture.success(&["-P", "p", "-w", "main", "branch", "child"]);
        fixture
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let path = self.0.path();
        let mut command = Command::new(program);
        command
            .current_dir(path)
            .env("HOME", path.join("home"))
            .env("XDG_STATE_HOME", path.join("state"))
            .env("XDG_CONFIG_HOME", path.join("config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_0", "init.defaultBranch")
            .env("GIT_CONFIG_VALUE_0", "main")
            .env("GIT_CONFIG_KEY_1", "user.name")
            .env("GIT_CONFIG_VALUE_1", "Test")
            .env("GIT_CONFIG_KEY_2", "user.email")
            .env("GIT_CONFIG_VALUE_2", "test@example.com")
            .env("GIT_EDITOR", "true")
            .env_remove("PROJECT_NAME")
            .env_remove("PROJECT_PATH")
            .env_remove("SUBSPACE_PROJECT");
        command
    }

    fn workspace(&self, name: &str) -> PathBuf {
        self.0
            .path()
            .canonicalize()
            .unwrap()
            .join("p/worktrees")
            .join(name)
    }

    fn hooks(&self, hooks: Value) {
        let dir = self.0.path().join("config/subspace");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.json"),
            json!({ "hooks": hooks }).to_string(),
        )
        .unwrap();
    }

    fn git(&self, workspace: &str, args: &[&str]) {
        let status = self
            .command("git")
            .current_dir(self.workspace(workspace))
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn commit_file(&self, workspace: &str, path: &str, contents: &str) {
        fs::write(self.workspace(workspace).join(path), contents).unwrap();
        self.git(workspace, &["add", path]);
        self.git(workspace, &["commit", "-qm", path]);
    }

    fn inspect(&self, workspace: &str) -> Value {
        self.success(&["-P", "p", "-w", workspace, "inspect", "workspace"])
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.0.path(), args)
    }

    fn run_in(&self, cwd: &std::path::Path, args: &[&str]) -> Output {
        self.command(common::subspace_binary())
            .current_dir(cwd)
            .args(["--json", "--no-interactive"])
            .args(args)
            .output()
            .unwrap()
    }

    fn success(&self, args: &[&str]) -> Value {
        self.success_in(self.0.path(), args)
    }

    fn success_in(&self, cwd: &std::path::Path, args: &[&str]) -> Value {
        let output = self.run_in(cwd, args);
        let document = one_document(&output);
        assert!(output.status.success(), "{args:?}: {document}");
        document
    }
}

fn one_document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: stdout={:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    })
}

#[test]
fn rename_success_returns_identities_and_keeps_hook_stdout_out_of_json() {
    let fixture = Fixture::new();
    fixture.hooks(json!({
        "workspace_rename_pre": "printf '%s' {previous} >&2",
        "workspace_rename_post": "echo hook-output; printf '%s' {workspace} >&2",
    }));

    let output = fixture.run(&["-P", "p", "rename", "child", "next"]);
    let result = one_document(&output);
    assert!(output.status.success(), "{result}");
    assert_eq!(result["project"], "p");
    assert_eq!(result["workspace"], "next");
    assert_eq!(result["previous"], "child");
    assert_eq!(result["path"], json!(fixture.workspace("next")));
    assert_eq!(result["previous_path"], json!(fixture.workspace("child")));
    assert_eq!(result["changes"]["worktree_moved"], true);
    assert_eq!(result["pre_hooks"][0]["stderr"], result["previous"]);
    assert_eq!(result["post_hooks"][0]["stderr"], result["workspace"]);
    assert_eq!(result["post_hooks"][0]["status"]["kind"], "succeeded");
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("hook-output"));
    assert!(diagnostic.find("child").unwrap() < diagnostic.find("hook-output").unwrap());
    assert!(diagnostic.contains("next"));
}

#[test]
fn rename_veto_returns_the_failed_pre_hook_without_changes() {
    let fixture = Fixture::new();
    fixture.hooks(json!({
        "workspace_rename_pre": "printf '%s' {previous} >&2; exit 7",
        "workspace_rename_post": "exit 1",
    }));

    let output = fixture.run(&["-P", "p", "rename", "child", "next"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "pre_hook_failed");
    assert_eq!(result["changes"]["worktree_moved"], false);
    assert_eq!(result["pre_hooks"][0]["event"], "workspace_rename_pre");
    assert_eq!(
        result["pre_hooks"][0]["status"],
        json!({"kind":"exited", "code":7})
    );
    assert_eq!(result["pre_hooks"][0]["stderr"], result["previous"]);
    assert_eq!(result["post_hooks"], json!([]));
    assert!(fixture.workspace("child").exists());
    assert!(!fixture.workspace("next").exists());
}

#[test]
fn failed_removal_post_hook_returns_the_removed_worktree_and_reparenting() {
    let fixture = Fixture::new();
    fixture.success(&["-P", "p", "-w", "child", "branch", "leaf"]);
    fixture.hooks(json!({
        "workspace_remove_post": "printf '%s' {workspace} >&2; exit 9",
        "workspace_reparent_post": "printf '%s' {parent} >&2",
    }));

    let output = fixture.run(&["-P", "p", "remove", "child", "--keep-branch"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["removed"]["workspace"], "child");
    assert_eq!(result["removed"]["path"], json!(fixture.workspace("child")));
    assert_eq!(result["removed"]["deleted_branch"], Value::Null);
    assert_eq!(result["pre_hooks"], json!([]));
    assert_eq!(
        result["post_hooks"][0]["stderr"],
        result["removed"]["workspace"]
    );
    assert_eq!(result["post_hooks"][1]["workspace"], "leaf");
    assert_eq!(result["post_hooks"][1]["status"]["kind"], "succeeded");
    assert_eq!(
        result["post_hooks"][1]["stderr"],
        result["reparented"][0]["parent"]
    );
    assert!(!fixture.workspace("child").exists());
    let leaf = fixture.success(&["-P", "p", "-w", "leaf", "inspect", "workspace"]);
    assert_eq!(result["reparented"][0]["parent"], leaf["parent"]);
}

#[test]
fn branch_returns_the_created_worktree_when_a_post_hook_fails() {
    let fixture = Fixture::new();
    fixture.hooks(json!({
        "workspace_add_pre": "printf '%s' {parent} >&2",
        "workspace_add_post": "printf '%s' {workspace} >&2; exit 8",
    }));

    let output = fixture.run(&["-P", "p", "-w", "child", "branch", "leaf"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["worktree_created"], true);
    assert_eq!(result["metadata_updated"], true);
    let leaf = fixture.success(&["-P", "p", "-w", "leaf", "inspect", "workspace"]);
    assert_eq!(result["workspace"], leaf["name"]);
    assert_eq!(result["parent"], leaf["parent"]);
    assert_eq!(result["pre_hooks"][0]["stderr"], leaf["parent"]);
    assert_eq!(result["post_hooks"][0]["stderr"], leaf["name"]);
}

#[test]
fn merge_keeps_its_applied_changes_when_the_source_removal_is_vetoed() {
    let fixture = Fixture::new();
    fs::write(
        fixture.workspace("child").join("change.txt"),
        "merged content",
    )
    .unwrap();
    fixture.git("child", &["add", "change.txt"]);
    fixture.git(
        "child",
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "change",
        ],
    );
    fixture.git("main", &["config", "user.name", "Test"]);
    fixture.git("main", &["config", "user.email", "test@example.com"]);
    let child = fixture.success(&["-P", "p", "-w", "child", "inspect", "workspace"]);
    fixture.hooks(json!({ "workspace_remove_pre": "printf '%s' {workspace} >&2; exit 6" }));

    let output = fixture.run(&["-P", "p", "-w", "main", "merge", "child", "--remove"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "pre_hook_failed", "{document}");
    assert_eq!(result["merged"], true);
    assert_eq!(result["commits"], json!([child["head"]]));
    assert_eq!(result["removed"], Value::Null);
    assert_eq!(result["pre_hooks"][0]["stderr"], child["name"]);
    assert!(fixture.workspace("child").exists());
    assert_eq!(
        fs::read_to_string(fixture.workspace("main").join("change.txt")).unwrap(),
        "merged content"
    );
    fixture.commit_file("child", "later.txt", "a later change");
    let later = fixture.success(&["-P", "p", "-w", "main", "merge", "child"]);
    assert_eq!(later["merged"], true);
    assert!(fixture.workspace("main").join("later.txt").is_file());
}

#[test]
fn rebase_reports_the_new_parent_after_a_post_hook_failure() {
    let fixture = Fixture::new();
    fixture.success(&["-P", "p", "-w", "main", "branch", "base"]);
    fixture.hooks(json!({ "workspace_reparent_post": "printf '%s' {parent} >&2; exit 3" }));

    let output = fixture.run(&["-P", "p", "-w", "child", "rebase", "base"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    let child = fixture.success(&["-P", "p", "-w", "child", "inspect", "workspace"]);
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["outcome"], "reanchored");
    assert_eq!(result["base"], child["parent"]);
    assert_eq!(result["post_hooks"][0]["stderr"], child["parent"]);
}

#[test]
fn repair_reports_pruned_metadata_when_a_post_hook_fails() {
    let fixture = Fixture::new();
    fixture.git(
        "main",
        &[
            "worktree",
            "remove",
            fixture.workspace("child").to_str().unwrap(),
        ],
    );
    fixture.hooks(json!({ "workspace_remove_post": "printf '%s' {workspace} >&2; exit 5" }));

    let output = fixture.run(&["-P", "p", "repair"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["pruned"], json!(["child"]));
    assert_eq!(result["post_hooks"][0]["stderr"], result["pruned"][0]);
    let inspection = fixture.success(&["-P", "p", "inspect", "project"]);
    assert_eq!(inspection["repair"]["needed"], false);
}

#[test]
fn project_removal_cleanup_failure_keeps_the_deregistration_result() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.0.path().join("p")).unwrap();
    fixture.hooks(json!({ "project_remove_post": "exit 2" }));

    let output = fixture.run(&["project", "remove", "p", "--remove-directory"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "cleanup_failed");
    assert_eq!(result["deregistered"], true);
    assert_eq!(result["removed"], json!([]));
    assert_eq!(result["post_hooks"], json!([]));
    assert_eq!(fixture.success(&["project", "list"]), json!({}));
}

#[test]
fn project_rename_reports_its_registration_and_directory_after_a_post_hook_failure() {
    let fixture = Fixture::new();
    fixture.hooks(json!({ "project_rename_post": "printf '%s' {project} >&2; exit 4" }));

    let output = fixture.run(&["project", "rename", "p", "next"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["relocated"], true);
    assert_eq!(result["directory_moved"], true);
    assert_eq!(result["post_hooks"][0]["stderr"], result["project"]);
    let projects = fixture.success(&["project", "list"]);
    assert_eq!(projects["next"], result["path"]);
    assert!(projects.get("p").is_none());
    assert!(!fixture.0.path().join("p").exists());
    assert!(fixture.0.path().join("next/worktrees/child").is_dir());
}

#[test]
fn cli_shows_a_hook_prompt_before_the_hook_gets_an_answer() {
    let fixture = Fixture::new();
    fixture.hooks(json!({
        "workspace_rename_pre": "printf 'Proceed? ' >&2; read answer; test \"$answer\" = yes",
        "workspace_rename_post": "printf 'Finished\\n'",
    }));
    let mut proc = fixture
        .command(common::subspace_binary())
        .args([
            "--json",
            "--no-interactive",
            "-P",
            "p",
            "rename",
            "child",
            "next",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = proc.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut prompt = [0; 9];
        let _ = tx.send(stderr.read_exact(&mut prompt).map(|()| prompt));
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        rest
    });

    let prompt = rx.recv_timeout(Duration::from_secs(5));
    let mut input = proc.stdin.take().unwrap();
    if matches!(prompt, Ok(Ok(_))) {
        input.write_all(b"yes\n").unwrap();
    }
    drop(input);
    let output = proc.wait_with_output().unwrap();
    let tail = reader.join().unwrap();
    assert_eq!(&prompt.unwrap().unwrap(), b"Proceed? ");
    assert!(tail.contains("Finished"));
    assert!(!tail.contains("Proceed?"));
    assert!(output.status.success());
    assert_eq!(one_document(&output)["pre_hooks"][0]["stderr"], "Proceed? ");
}

#[test]
fn worktree_left_by_a_git_hook_is_reported() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let hooks = fixture.0.path().join("git-hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\nexit 7\n").unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.git(
        "main",
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );

    let output = fixture.run(&["-P", "p", "-w", "main", "branch", "next"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let result = &document["error"]["details"]["result"];
    assert_eq!(document["error"]["code"], "cleanup_failed");
    assert_eq!(result["worktree_created"], true);
    assert_eq!(result["metadata_updated"], false);
    assert_eq!(result["pre_hooks"], json!([]));
    let workspace = fixture.inspect("next");
    let head = fixture
        .command("git")
        .current_dir(fixture.workspace("next"))
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    assert_eq!(
        result["branch"],
        String::from_utf8(head.stdout).unwrap().trim()
    );
    assert_eq!(result["path"], workspace["path"]);
}

#[test]
fn merge_reports_only_the_source_commits_picked_before_a_conflict() {
    let fixture = Fixture::new();
    fixture.commit_file("main", "conflict.txt", "destination");
    fixture.commit_file("child", "clean.txt", "clean change");
    let clean = fixture.inspect("child")["head"].clone();
    fixture.commit_file("child", "conflict.txt", "source");

    let output = fixture.run(&["-P", "p", "-w", "main", "merge", "child"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let result = &document["error"]["details"]["result"];
    assert_eq!(result["merged"], false);
    assert_eq!(result["commits"], json!([clean]));
    assert_eq!(result["head"], fixture.inspect("main")["head"]);
    assert!(fixture.workspace("main").join("clean.txt").exists());
}

#[test]
fn detached_root_can_abort_a_conflicted_merge() {
    let fixture = Fixture::new();
    fixture.success(&["-P", "p", "add", "detached", "main", "--detach"]);
    fixture.commit_file("detached", "conflict.txt", "destination");
    fixture.commit_file("child", "conflict.txt", "source");
    let original = fixture.inspect("detached");

    let output = fixture.run(&["-P", "p", "-w", "detached", "merge", "child"]);
    assert!(!output.status.success());
    let result = fixture.success(&["-P", "p", "-w", "detached", "merge", "--abort"]);
    assert_eq!(result["outcome"], "aborted");
    assert_eq!(result["head"], original["head"]);
    assert_eq!(fixture.inspect("detached")["parent"], Value::Null);
}

#[test]
fn detached_root_rebase_continuation_reports_the_reparent_post_hook() {
    let fixture = Fixture::new();
    fixture.success(&["-P", "p", "add", "detached", "main", "--detach"]);
    fixture.commit_file("detached", "conflict.txt", "destination");
    fixture.commit_file("child", "conflict.txt", "source");
    fixture.hooks(json!({
        "workspace_reparent_pre": "printf '%s' {parent} >&2",
        "workspace_reparent_post": "printf '%s' {parent} >&2; exit 8",
    }));

    let initial = fixture.run(&["-P", "p", "-w", "detached", "rebase", "child"]);
    assert!(!initial.status.success());
    let document = one_document(&initial);
    let stopped = &document["error"]["details"]["result"];
    assert_eq!(stopped["outcome"], "stopped_mid_rebase");
    assert_eq!(stopped["pre_hooks"][0]["stderr"], stopped["base"]);
    assert_eq!(stopped["post_hooks"], json!([]));

    fs::write(
        fixture.workspace("detached").join("conflict.txt"),
        "resolution",
    )
    .unwrap();
    fixture.git("detached", &["add", "conflict.txt"]);
    let output = fixture.run(&["-P", "p", "-w", "detached", "rebase", "--continue"]);
    assert!(!output.status.success());
    let document = one_document(&output);
    let error = &document["error"];
    let result = &error["details"]["result"];
    assert_eq!(error["code"], "post_hook_failed");
    assert_eq!(result["metadata_cleared"], true);
    let detached = fixture.inspect("detached");
    assert_eq!(result["reparented"]["parent"], detached["parent"]);
    assert_eq!(result["head"], detached["head"]);
    assert_eq!(result["pre_hooks"], json!([]));
    assert_eq!(result["post_hooks"][0]["stderr"], detached["parent"]);
}

#[test]
fn snapshot_previews_resolve_the_same_revision_and_scope_as_execution() {
    let fixture = Fixture::new();
    fixture.commit_file("main", "root.txt", "root change");
    let child = fixture.workspace("child");
    let preview = fixture.success_in(&child, &["snapshot", "create", "@parent", "--preview"]);
    let snapshot = fixture.success_in(&child, &["snapshot", "create", "@parent"]);
    let resolved = preview["plan"]["effects"]["resolved"].as_str().unwrap();
    assert_eq!(resolved, fixture.inspect("main")["head"]);
    assert!(resolved.starts_with(snapshot["sha"].as_str().unwrap()));

    let file = snapshot["path"].as_str().unwrap();
    let args = ["-P", "p", "snapshot", "restore", file, "restored"];
    let preview = fixture.success(&[args.as_slice(), &["--preview"]].concat());
    let restored = fixture.success(&args);
    let effects = &preview["plan"]["effects"];
    assert_eq!(effects["name"], restored["workspace"]);
    assert_eq!(effects["ref"], fixture.inspect("restored")["head"]);
}
