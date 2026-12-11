use std::{fs, path::Path, process::Command};

mod common;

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
fn edge_commits_count_matching_patches_and_inherited_commits() {
    let dir = TempDir::new().unwrap();
    let run_result = |args: &[&str]| -> (bool, Value) {
        let workspace = args
            .windows(2)
            .find(|pair| pair[0] == "-w")
            .map(|pair| pair[1]);
        let directory = workspace
            .map(|name| dir.path().join("p/worktrees").join(name))
            .unwrap_or_else(|| dir.path().to_path_buf());
        let output = Command::new(common::subspace_binary())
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
        (output.status.success(), value)
    };
    let run = |args: &[&str]| -> Value {
        let (ok, value) = run_result(args);
        assert!(ok, "{args:?}: {value}");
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

    let status = run(&["-P", "p", "-w", "child", "show"]);
    assert_eq!(status["parent"]["commits_behind"], 2);
    assert_eq!(status["parent"]["commits_ahead"], 2);

    for range in ["--parent", "main..child", "main...child"] {
        let diff = run(&["-P", "p", "-w", "child", "diff", range, "--", "--name-only"]);
        assert!(
            diff["args"]
                .as_array()
                .unwrap()
                .contains(&Value::from("--name-only"))
        );
        let files = diff["stdout"].as_str().unwrap();
        assert!(files.lines().any(|file| file == "same"), "{range}: {diff}");
        assert!(files.lines().any(|file| file == "child"));
        assert!(!files.lines().any(|file| file == "parent"));

        let log = run(&["-P", "p", "-w", "child", "log", range, "--", "--format=%s"]);
        assert!(
            log["args"]
                .as_array()
                .unwrap()
                .contains(&Value::from("--format=%s"))
        );
        let subjects = log["stdout"].as_str().unwrap();
        assert_eq!(
            subjects.lines().collect::<Vec<_>>(),
            ["child", "child patch"]
        );
    }

    let own = run(&["-P", "p", "-w", "child", "commits", "--", "--format=%s"]);
    assert_eq!(own["command"], "log");
    assert_eq!(
        own["stdout"].as_str().unwrap().lines().collect::<Vec<_>>(),
        ["child", "child patch"]
    );
    let patch = run(&["-P", "p", "-w", "child", "commits", "--", "-p"]);
    assert!(patch["stdout"].as_str().unwrap().contains("diff --git"));

    fs::write(child.join("child"), "dirty\n").unwrap();
    let own_diff = run(&[
        "-P",
        "p",
        "-w",
        "child",
        "commits",
        "--diff",
        "--",
        "--name-only",
    ]);
    assert_eq!(own_diff["command"], "diff");
    let files = own_diff["stdout"].as_str().unwrap();
    assert!(files.lines().any(|file| file == "same"));
    assert!(files.lines().any(|file| file == "child"));
    assert!(!files.lines().any(|file| file == "parent"));
    assert_eq!(
        files,
        run(&["-P", "p", "-w", "child", "diff", "--parent", "--name-only"])["stdout"]
    );

    let (ok, error) = run_result(&["-P", "p", "-w", "main", "commits"]);
    assert!(!ok);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no parent fork point")
    );

    git(
        &parent,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "merge",
            "--no-ff",
            "child",
            "-m",
            "integrated",
        ],
    );
    let compared = run(&["-P", "p", "-w", "child", "log", "--parent", "--format=%s"]);
    assert_eq!(compared["stdout"], own["stdout"]);
    let own_after_merge = run(&["-P", "p", "-w", "child", "commits", "--", "--format=%s"]);
    assert_eq!(own_after_merge["stdout"], own["stdout"]);
    assert_eq!(compared["range"], own_after_merge["range"]);
    assert_eq!(own_after_merge["range"], own["range"]);
    let status = run(&["-P", "p", "-w", "child", "show"]);
    assert_eq!(status["parent"]["commits_behind"], 5);
    assert_eq!(status["parent"]["commits_ahead"], 2);

    git(&child, &["merge", "--ff-only", "main"]);
    let status = run(&["-P", "p", "-w", "child", "show"]);
    assert_eq!(status["parent"]["commits_behind"], 5);
    assert_eq!(status["parent"]["commits_ahead"], 5);

    run(&["-P", "p", "-w", "main", "branch", "grandchild"]);
    let grandchild = project.join("worktrees/grandchild");
    git(&parent, &["reset", "--hard", "HEAD~1"]);
    let status = run(&["-P", "p", "-w", "grandchild", "show"]);
    assert!(status["parent"]["commits_behind"].is_null());
    assert_eq!(status["parent"]["commits_ahead"], 0);
    assert!(!status["parent"]["replay_base"].is_null());
    let (ok, error) = run_result(&["-P", "p", "-w", "grandchild", "log", "--parent"]);
    assert!(!ok);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("main fork point")
    );

    git(&grandchild, &["reset", "--hard", "HEAD~1"]);
    let status = run(&["-P", "p", "-w", "grandchild", "show"]);
    assert!(status["parent"]["commits_behind"].is_null());
    assert!(status["parent"]["commits_ahead"].is_null());
    let (ok, error) = run_result(&["-P", "p", "-w", "grandchild", "log", "--parent"]);
    assert!(!ok);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fork point is not in its history")
    );

    git(&child, &["checkout", "--", "child"]);
    git(&child, &["checkout", "--orphan", "unrelated"]);
    git(&child, &["rm", "-qrf", "."]);
    commit(&child, "unrelated", "unrelated\n", "unrelated");
    let status = run(&["-P", "p", "-w", "child", "show"]);
    assert_eq!(status["parent"]["commits_behind"], 2);
    assert!(status["parent"]["commits_ahead"].is_null());
    let (ok, error) = run_result(&["-P", "p", "-w", "child", "commits"]);
    assert!(!ok);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fork point is not in its history")
    );
}
