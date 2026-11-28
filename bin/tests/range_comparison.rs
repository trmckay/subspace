use std::{fs, path::Path, process::Command};

use serde_json::Value;
use tempfile::TempDir;

fn git(path: &Path, args: &[&str]) {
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

fn commit(path: &Path, file: &str, content: &str, subject: &str) {
    fs::write(path.join(file), content).unwrap();
    git(path, &["add", file]);
    git(
        path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            subject,
        ],
    );
}

#[test]
fn diff_and_log_compare_from_merge_base_without_patch_filtering() {
    let dir = TempDir::new().unwrap();
    let run = |args: &[&str]| -> Value {
        let workspace = args
            .windows(2)
            .find(|pair| pair[0] == "-w")
            .map(|pair| pair[1]);
        let directory = workspace
            .map(|name| dir.path().join("p/worktrees").join(name))
            .unwrap_or_else(|| dir.path().to_path_buf());
        let output = Command::new(env!("CARGO_BIN_EXE_subspace"))
            .args(["--json", "--no-interactive"])
            .args(args)
            .current_dir(directory)
            .env("HOME", dir.path().join("home"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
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
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{args:?}: {value}");
        value
    };
    let project = dir.path().join("p");
    run(&["project", "init", project.to_str().unwrap(), "--name", "p"]);
    let parent = project.join("worktrees/main");
    commit(&parent, "base", "base\n", "base");
    run(&["-P", "p", "-w", "main", "branch", "child"]);
    let child = project.join("worktrees/child");
    commit(&parent, "same", "same\n", "parent patch");
    commit(&child, "same", "same\n", "child patch");
    commit(&parent, "parent", "parent\n", "parent");
    commit(&child, "child", "child\n", "child");

    for range in ["--parent", "main..child", "main...child"] {
        let diff = run(&["-P", "p", "-w", "child", "diff", range, "--name-only"]);
        let files = diff["stdout"].as_str().unwrap();
        assert!(files.lines().any(|file| file == "same"), "{range}: {diff}");
        assert!(files.lines().any(|file| file == "child"));
        assert!(!files.lines().any(|file| file == "parent"));

        let log = run(&["-P", "p", "-w", "child", "log", range, "--format=%s"]);
        let subjects = log["stdout"].as_str().unwrap();
        assert!(subjects.lines().any(|subject| subject == "child patch"));
        assert!(subjects.lines().any(|subject| subject == "child"));
        assert!(!subjects.lines().any(|subject| subject == "parent"));
    }
}
