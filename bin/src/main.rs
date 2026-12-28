use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, IsTerminal, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process,
};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use subspace::{
    client::{ClientSettings, Verbosity},
    error::Error,
    git::GitFileStatus,
    hook::{
        Fields, HookReports, HookRunner, Kind as HookKind, Stdout as HookStdout, project_fields,
        removal_hooks, workspace_fields,
    },
    metadata::{IntegrationState, ParentEdge, ProjectMeta, SquashMode, WorkspaceMeta},
    operation::{
        MutationProgress, OperationResult,
        preview::{
            IntegrationEffect, MergeEffect, PreviewEffect, ProjectCloneEffect, ProjectEffect,
            ProjectInitEffect, ProjectMoveEffect, ProjectRemovalEffect, ProjectRenameEffect,
            RebaseEffect, SettingEffect, SnapshotCreationEffect, SnapshotEffect,
            SnapshotRestoreEffect, WorkspaceCreationEffect, WorkspaceEffect,
            WorkspaceRemovalEffect, WorkspaceRemovalTarget, WorkspaceRenameEffect,
            WorkspaceRepairEffect,
        },
        project as project_operation, query, results,
        setting::{self, SettingChange},
    },
    paths,
    project::{Project, ProjectLock, move_target_path, rename_target_path, validate_project_name},
    registry::{GlobalState, Registry},
    removal::{RemovalError, RemovalOptions, RemovalOutcome, remove_workspace},
    revision::{Revision, Sha, StartPoint},
    scope::{Context, Scope, TargetScope},
    snapshot,
    workspace::{
        RebaseIo, RebaseMode, RebaseOutcome, RelinkPlan, RepairPlan, ReparentPlan, Workspace,
        WorkspaceTree, apply_relinks, plan_insert_parent, plan_relinks, plan_repair,
        plan_reparents, require_merge_chains_current, validate_name,
    },
    worktree::{self, InProgressOperation, Worktree},
};

mod format;
mod output;

#[derive(Parser)]
#[command(
    name = "subspace",
    version,
    about = "Manage workspaces backed by git worktrees"
)]
struct Cli {
    /// Target a specific project by name.
    #[arg(short = 'P', long = "project", global = true)]
    project_name: Option<String>,

    /// Use CWD's project without selecting a workspace.
    #[arg(short = 'p', global = true)]
    project_scope: bool,

    /// Target a specific workspace by name or @sigil.
    #[arg(short = 'w', long = "workspace", global = true)]
    workspace_name: Option<String>,

    /// When to use color output.
    #[arg(long, global = true, default_value = "auto")]
    color: ColorChoice,

    /// Prompt for confirmation (default: detect a terminal on stdin).
    #[arg(long, global = true, overrides_with = "no_interactive")]
    interactive: bool,

    /// Never prompt for confirmation.
    #[arg(long = "no-interactive", global = true, overrides_with = "interactive")]
    no_interactive: bool,

    /// Suppress informational output.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,

    /// Emit additional diagnostic output.
    #[arg(short, long, global = true, conflicts_with = "quiet")]
    verbose: bool,

    /// Reserve stdout for one machine JSON document and move human output to stderr.
    #[arg(long, global = true)]
    json: bool,

    /// Report the resolved mutation plan without changing state.
    #[arg(long, global = true)]
    preview: bool,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum ColorChoice {
    Always,
    Never,
    Auto,
}

/// The three-state color option of the library for a `--color` choice. The library detects `auto`
/// against the terminal itself.
fn color_flag(color: ColorChoice) -> Option<bool> {
    match color {
        ColorChoice::Always => Some(true),
        ColorChoice::Never => Some(false),
        ColorChoice::Auto => None,
    }
}

impl Cli {
    /// Maps the global flags to resolved [`ClientSettings`]. The library detects an `auto` option,
    /// and an option that no flag sets, against the given terminal states. The caller passes the
    /// real detection so tests can inject fixed states instead of the terminal of the test process.
    fn settings(&self, stdout_terminal: bool, stderr_terminal: bool) -> ClientSettings {
        let color = match (self.color, output::auto_color_stream_is_stderr(self.json)) {
            (ColorChoice::Auto, true) => Some(stderr_terminal),
            (ColorChoice::Auto, false) => Some(stdout_terminal),
            (choice, _) => color_flag(choice),
        };
        let interactive = if self.interactive {
            Some(true)
        } else if self.no_interactive {
            Some(false)
        } else {
            None
        };
        ClientSettings::resolve(color, interactive, self.verbosity())
    }

    /// The verbosity that the global flags select.
    fn verbosity(&self) -> Verbosity {
        if self.quiet {
            Verbosity::Quiet
        } else if self.verbose {
            Verbosity::Verbose
        } else {
            Verbosity::Normal
        }
    }
}

#[derive(Subcommand, Serialize)]
enum Cmd {
    /// Report the machine protocol identity.
    Capabilities,
    /// Print the current workspace name.
    Current,
    /// Print the workspace or project path.
    Path,
    /// Project subcommands.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Print the root workspace name.
    Root,
    /// Print the parent workspace name.
    Parent,
    /// Print or set the project's default workspace.
    Default {
        /// Workspace to set as the default. Without it, print the current default.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        set: Option<String>,
    },
    /// Print or set the project's branch prefix.
    BranchPrefix {
        /// New branch prefix. Without it, print the current prefix.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        set: Option<String>,
        /// Clear the branch prefix.
        #[arg(long, conflicts_with = "set")]
        unset: bool,
    },
    /// Print or set the branch recorded for workspace repair.
    WorkspaceBranch {
        /// Branch to record. Without it, print the recorded branch.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        set: Option<String>,
        /// Clear the recorded branch.
        #[arg(long, conflicts_with = "set")]
        unset: bool,
    },
    /// Print names of direct child workspaces.
    Children,
    /// Print names of sibling workspaces.
    Siblings,
    /// Print workspace names in the current project, one per line.
    #[command(alias = "ls")]
    List {
        /// Print "name<TAB>parent" per workspace. The parent is empty for a root.
        #[arg(long)]
        parents: bool,
    },
    /// Print workspace summaries and staged and unstaged paths as a flat list.
    Show,
    /// Inspect one workspace or project as a deterministic machine record.
    Inspect {
        #[command(subcommand)]
        target: InspectTarget,
    },
    /// Print the workspace tree with status indicators.
    #[command(alias = "st")]
    Tree,
    /// Compare workspace trees from their merge base, expanding names and @sigils.
    #[command(trailing_var_arg = true)]
    Diff {
        #[command(flatten)]
        range: RangeArgs,
        /// A bare workspace or @sigil expands to `<target>...@current`.
        /// `A..B` and `A...B` both use the merge base. More `git diff` arguments follow.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List commits since the merge base, or edge commits with --parent.
    #[command(trailing_var_arg = true)]
    Log {
        #[command(flatten)]
        range: RangeArgs,
        /// A bare workspace or @sigil expands to `<target>...@current`.
        /// `A..B` and `A...B` both use the merge base. More `git log` arguments follow.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show commits after the stored fork point on the child side.
    Commits {
        /// Show one combined diff instead of the commit log.
        #[arg(long)]
        diff: bool,
        /// Git log or diff arguments after `--`.
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Add a new workspace from a git ref or another workspace (default: the HEAD of @current).
    Add {
        #[command(flatten)]
        #[serde(flatten)]
        args: AddArgs,
        /// Parent workspace name or @sigil (default: none, a root workspace).
        #[arg(long)]
        parent: Option<String>,
        /// Insert the new workspace as the parent of CHILD, and anchor CHILD onto it. CHILD is not
        /// rebased. The new workspace takes the former parent of CHILD.
        #[arg(
            long,
            value_name = "CHILD",
            conflicts_with = "parent",
            conflicts_with = "git_ref"
        )]
        parent_of: Option<String>,
    },
    /// Add a child of the scoped workspace and start at its HEAD unless given a ref.
    Branch {
        #[command(flatten)]
        #[serde(flatten)]
        args: AddArgs,
    },
    /// Copy the current workspace tip and its parent fork point into a new workspace.
    Clone {
        #[command(flatten)]
        #[serde(flatten)]
        args: AddArgs,
    },
    /// Remove one workspace worktree and reparent its children.
    Remove {
        /// Workspace name, project/workspace, or @sigil.
        target: String,
        /// Keep the git branch after removing the worktree.
        #[arg(long)]
        keep_branch: bool,
        /// Remove the worktree even when it is dirty or locked.
        #[arg(long)]
        force: bool,
    },
    /// Rename a workspace.
    Rename {
        /// Workspace name, project/workspace, or @sigil.
        target: String,
        /// New workspace name.
        new_name: String,
    },
    /// Repair a project. It prunes the dead metadata, and corrects or rebuilds a broken worktree
    /// link.
    Repair {
        /// Project name (default: the scoped project).
        project: Option<String>,
        /// Report what changes, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Merge a workspace into the current one.
    Merge {
        /// Source workspace name or @sigil.
        #[arg(required_unless_present = "recovery", conflicts_with = "recovery")]
        source: Option<String>,
        /// Squash the selected commits into one commit.
        #[arg(long, conflicts_with = "recovery")]
        squash: bool,
        /// Use this commit message instead of Git's editor.
        #[arg(short = 'm', long, requires = "squash", conflicts_with = "recovery")]
        message: Option<String>,
        /// Replay every source commit since the common ancestor with the destination.
        #[arg(long, conflicts_with = "recovery")]
        all: bool,
        /// Also bring staged changes.
        #[arg(long, conflicts_with = "recovery")]
        staged: bool,
        /// Also bring unstaged changes.
        #[arg(long, conflicts_with = "recovery")]
        unstaged: bool,
        /// Also bring untracked files.
        #[arg(long, conflicts_with = "recovery")]
        untracked: bool,
        /// Remove the source workspace after a successful merge.
        #[arg(long, conflicts_with = "recovery")]
        remove: bool,
        /// Delete the source branch when removing the source workspace.
        #[arg(long, conflicts_with = "recovery")]
        delete_branch: bool,
        /// Continue a stopped merge.
        #[arg(long = "continue", group = "recovery")]
        resume: bool,
        /// Abort a stopped merge.
        #[arg(long, group = "recovery")]
        abort: bool,
        /// Succeed even when Git has no merge in progress.
        #[arg(long, requires = "abort", conflicts_with = "resume")]
        force: bool,
    },
    /// Rebase workspace onto a base workspace.
    Rebase {
        /// Base workspace name or @sigil (default: @parent).
        #[arg(conflicts_with = "recovery")]
        base: Option<String>,
        /// Rebase interactively (git rebase -i).
        #[arg(id = "rebase_interactive", short = 'i', conflicts_with = "recovery")]
        interactive: bool,
        /// Fold fixup and squash commits into their targets during replay.
        #[arg(long, conflicts_with = "recovery")]
        autosquash: bool,
        /// Replay every commit ahead of the base, not only those ahead of the branch point. It
        /// keeps the commits that the base rewrote below the branch point.
        #[arg(long, conflicts_with = "recovery")]
        all: bool,
        /// Continue a stopped rebase.
        #[arg(long = "continue", group = "recovery")]
        resume: bool,
        /// Abort a stopped rebase.
        #[arg(long, group = "recovery")]
        abort: bool,
        /// Succeed even when Git has no rebase in progress.
        #[arg(long, requires = "abort", conflicts_with = "resume")]
        force: bool,
    },
    /// Archive a workspace's commit, list snapshots, or restore one.
    Snapshot {
        #[command(subcommand)]
        action: Option<SnapshotAction>,
    },
}

#[derive(Subcommand, Serialize)]
enum InspectTarget {
    /// Inspect the current workspace.
    Workspace,
    /// Inspect the current project.
    Project,
}

#[derive(Args, Serialize)]
struct AddArgs {
    /// Name for the new workspace.
    name: String,
    /// Start point: a git ref or @sigil.
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    /// New branch name (default: from the workspace name). Without it, when the ref names an
    /// existing local branch, that branch is checked out and no new branch is created.
    #[arg(long, conflicts_with = "detach")]
    branch: Option<String>,
    /// Check out the start point with a detached HEAD, on no branch.
    #[arg(long)]
    detach: bool,
    /// Carry staged changes from the parent workspace.
    #[arg(long)]
    staged: bool,
    /// Carry unstaged changes from the parent workspace.
    #[arg(long)]
    unstaged: bool,
    /// Carry untracked files from the parent workspace.
    #[arg(long)]
    untracked: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
enum OutputMode {
    Patch,
    Stat,
    NameOnly,
}

#[derive(Args, Serialize)]
struct RangeArgs {
    /// Git output mode.
    #[arg(long, value_enum)]
    output: Option<OutputMode>,
    /// Repository-relative paths to include.
    #[arg(long = "path")]
    paths: Vec<String>,
    /// Range from @parent to @current.
    #[arg(long, conflicts_with_all = ["root", "in_ws", "from", "to"])]
    parent: bool,
    /// Range from @root to @current.
    #[arg(long, conflicts_with_all = ["parent", "in_ws", "from", "to"])]
    root: bool,
    /// Range from @parent to <WS>.
    #[arg(
        long = "in",
        value_name = "WS",
        conflicts_with_all = ["parent", "root", "from", "to"]
    )]
    in_ws: Option<String>,
    /// Range from <WS> to @current.
    #[arg(
        long,
        value_name = "WS",
        conflicts_with_all = ["parent", "root", "in_ws"]
    )]
    from: Option<String>,
    /// Range from @current to <WS>.
    #[arg(
        long,
        value_name = "WS",
        conflicts_with_all = ["parent", "root", "in_ws"]
    )]
    to: Option<String>,
}

impl RangeArgs {
    /// Whether any of the five range flags is set.
    fn is_set(&self) -> bool {
        self.parent || self.root || self.in_ws.is_some() || self.from.is_some() || self.to.is_some()
    }
}

#[derive(Subcommand, Serialize)]
enum ProjectAction {
    /// Print the current project name.
    Current,
    /// Deregister a project. It deletes a file only with `--remove-directory`.
    Remove {
        /// Project name.
        name: String,
        /// Also delete the project directory from disk.
        #[arg(long)]
        remove_directory: bool,
    },
    /// Rename a project. It renames the registry entry, and the directory too unless `--no-move`.
    Rename {
        /// Project name.
        name: String,
        /// New project name.
        new_name: String,
        /// Leave the project directory where it is, so its basename and the project name differ.
        #[arg(long)]
        no_move: bool,
    },
    /// Move the directory of a project. The registry entry follows it. The name stays, and so do
    /// the config and state directories.
    Move {
        /// Project name.
        name: String,
        /// Directory to move the project into, on the same filesystem. The project lands at
        /// `<dir>/<name>`.
        dir: String,
    },
    /// List all project names.
    List,
    /// Clone a remote repository into a new project.
    Clone {
        /// Remote URL to clone.
        remote: String,
        /// Project directory (default: `<name>` in the CWD).
        dir: Option<String>,
        /// Name for the project (default: derived from the remote URL).
        #[arg(long)]
        name: Option<String>,
    },
    /// Initialize a new blank repository as a workspace project, with no initial commit.
    Init {
        /// Path to the new project directory.
        path: String,
        /// Project name (default: the path basename).
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand, Serialize)]
enum SnapshotAction {
    /// Archive a commit into the snapshots directory of the project. The default action.
    Create {
        /// Git ref or @sigil to archive (default: the HEAD of the workspace).
        #[serde(rename = "ref")]
        git_ref: Option<String>,
    },
    /// List the snapshots of the project.
    List,
    /// Create a workspace at the commit of a snapshot.
    Restore {
        /// Snapshot path, or a file name in the snapshots directory of the project.
        file: String,
        /// Name for the new workspace (default: the workspace of the snapshot).
        name: Option<String>,
    },
}

#[derive(Serialize)]
enum ScopeInfo<'a> {
    Project { name: &'a str },
    Workspace { project: &'a str, name: &'a str },
}

#[derive(Serialize)]
struct LockHolder<'a> {
    scope: ScopeInfo<'a>,
    command: &'a Cmd,
}

fn lock_holder(scope: &Scope, cmd: &Cmd) -> String {
    let scope_info = match scope {
        Scope::Project(p) => ScopeInfo::Project { name: p.name() },
        Scope::Workspace(ws) => ScopeInfo::Workspace {
            project: ws.project().name(),
            name: ws.name(),
        },
    };
    let holder = LockHolder {
        scope: scope_info,
        command: cmd,
    };
    serde_json::to_string(&holder).unwrap_or_else(|_| "subspace".to_string())
}

fn resolve_absolute_target(state: &GlobalState, target: &str) -> Result<Workspace> {
    if target.starts_with('@') {
        bail!("sigil `{target}` requires a workspace context");
    }
    if let Some((project_name, ws_name)) = target.split_once('/') {
        let project = Project::get(state, project_name)?
            .ok_or_else(|| anyhow::anyhow!("project not found: {project_name}"))?;
        Workspace::get(&project, ws_name)
            .ok_or_else(|| anyhow::anyhow!("workspace not found: {target}"))
    } else {
        bail!("cannot resolve target outside a project: {target}")
    }
}

/// Resolves `target`, which is a workspace name, a `project/workspace`, or an @sigil, against the
/// context of the CWD. With no context, it resolves the target on its own.
fn resolve_workspace(state: &GlobalState, cli: &Cli, target: &str) -> Result<Workspace> {
    Ok(match try_resolve_context(state, cli)? {
        Some(ctx) => ctx.resolve_target(state, target, TargetScope::Any)?,
        None => resolve_absolute_target(state, target)?,
    })
}

fn try_resolve_context(state: &GlobalState, cli: &Cli) -> Result<Option<Context>> {
    let cwd = std::env::current_dir()?;
    let project_name = if cli.project_scope {
        Some("")
    } else {
        cli.project_name.as_deref()
    };
    Ok(Scope::resolve(
        state,
        project_name,
        cli.workspace_name.as_deref(),
        &cwd,
    )?)
}

fn resolve_context(state: &GlobalState, cli: &Cli) -> Result<Context> {
    match try_resolve_context(state, cli)? {
        Some(ctx) => Ok(ctx),
        None => {
            if cli.workspace_name.is_some() {
                bail!("workspace not found");
            } else if cli.project_name.is_some() || cli.project_scope {
                bail!("project not found");
            } else {
                bail!("context is not a project or workspace");
            }
        }
    }
}

/// Whether raw argv asks for the JSON error document on a clap usage error. This checks argv
/// directly, because a usage error means [`Cli`] never parsed, so the `--json` flag is not
/// available on it. The scan stops at the first `--`, so a flag on a nested command, such as
/// An argument after the delimiter does not switch the usage error to JSON.
fn wants_json_usage_error(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--json")
}

/// Writes the machine error document of a clap usage error to `out`, and returns the process
/// status. `--json` alone can fail to parse (an unknown flag, a missing value), so the caller
/// detects it from raw argv rather than from the unparsed [`Cli`].
fn report_usage_error<R: io::Write, D: io::Write, M: io::Write>(
    out: &mut output::Channel<R, D, M>,
    err: &clap::Error,
) -> i32 {
    out.failure("usage", err.to_string().trim_end());
    out.finish()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => {
            match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    e.exit()
                }
                _ => {}
            }
            if wants_json_usage_error(&args) {
                let mut out = output::Channel::stdio(true, Verbosity::Normal);
                process::exit(report_usage_error(&mut out, &e));
            }
            e.exit();
        }
    };
    let mut out = output::Channel::stdio(cli.json, cli.verbosity());
    if cli.json && !json_supported(&cli.command) {
        let (code, message) = json_rejection(&cli.command);
        out.failure(code, message);
        process::exit(out.finish());
    }
    if let Err(e) = run(&cli, &mut out) {
        // `{:#}` makes an anyhow context chain report its cause too. Without it, a wrapped error
        // prints the outer layer alone, which is the half that says least about the failure.
        out.failure("failed", &format!("{e:#}"));
    }
    process::exit(out.finish());
}

/// Whether a command produces a machine document for the global JSON channel. The later steps of
/// the JSON migration add one operation group at a time.
fn json_supported(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Capabilities
            | Cmd::Current
            | Cmd::Path
            | Cmd::Root
            | Cmd::Parent
            | Cmd::Children
            | Cmd::Siblings
            | Cmd::List { .. }
            | Cmd::Show
            | Cmd::Inspect { .. }
            | Cmd::Tree
            | Cmd::Diff { .. }
            | Cmd::Log { .. }
            | Cmd::Commits { .. }
            | Cmd::Default { .. }
            | Cmd::BranchPrefix { .. }
            | Cmd::WorkspaceBranch { .. }
            | Cmd::Project { .. }
            | Cmd::Add { .. }
            | Cmd::Branch { .. }
            | Cmd::Clone { .. }
            | Cmd::Remove { .. }
            | Cmd::Rename { .. }
            | Cmd::Repair { .. }
            | Cmd::Merge { .. }
            | Cmd::Rebase {
                interactive: false,
                ..
            }
            | Cmd::Snapshot { .. }
    )
}

/// The error code and message of a command that the JSON channel refuses. A creation action that
/// runs in the foreground attaches a session, so it holds the terminal and never returns a machine
/// result. The background flag is the fix, and the message says so.
fn json_rejection(cmd: &Cmd) -> (&'static str, &'static str) {
    match cmd {
        Cmd::Rebase {
            interactive: true, ..
        } => (
            "unsupported",
            "an interactive rebase holds the terminal, so it has no JSON result",
        ),
        _ => ("unsupported", "the command has no JSON result"),
    }
}

fn mutation_action(cmd: &Cmd) -> Option<&'static str> {
    match cmd {
        Cmd::Default { set } if set.is_some() => Some("default"),
        Cmd::BranchPrefix { set, unset } if set.is_some() || *unset => Some("branch-prefix"),
        Cmd::WorkspaceBranch { set, unset } if set.is_some() || *unset => Some("workspace-branch"),
        Cmd::Project { action } => match action {
            ProjectAction::Remove { .. } => Some("project-remove"),
            ProjectAction::Rename { .. } => Some("project-rename"),
            ProjectAction::Move { .. } => Some("project-move"),
            ProjectAction::Clone { .. } => Some("project-clone"),
            ProjectAction::Init { .. } => Some("project-init"),
            _ => None,
        },
        Cmd::Add { .. } | Cmd::Branch { .. } | Cmd::Clone { .. } => Some("add"),
        Cmd::Remove { .. } => Some("remove"),
        Cmd::Rename { .. } => Some("rename"),
        Cmd::Repair { dry_run: false, .. } => Some("repair"),
        Cmd::Merge { .. } => Some("merge"),
        Cmd::Rebase { .. } => Some("rebase"),
        Cmd::Snapshot { action } => match action {
            None | Some(SnapshotAction::Create { .. }) => Some("snapshot-create"),
            Some(SnapshotAction::Restore { .. }) => Some("snapshot-restore"),
            Some(SnapshotAction::List) => None,
        },
        _ => None,
    }
}

fn mutation_effects(state: &GlobalState, cli: &Cli) -> Result<PreviewEffect> {
    match &cli.command {
        Cmd::Default { set: Some(name) } => {
            let ctx = resolve_context(state, cli)?;
            let project = ctx.scope.project();
            let old = project.default_workspace()?.map(|ws| ws.name().to_string());
            let target = Workspace::get(project, name)
                .ok_or_else(|| anyhow::anyhow!("workspace not found: {name}"))?;
            Ok(PreviewEffect::Setting(SettingEffect {
                setting: "default",
                project: project.name().to_string(),
                workspace: None,
                from: old,
                to: Some(target.name().to_string()),
            }))
        }
        Cmd::BranchPrefix { set, unset } if set.is_some() || *unset => {
            let ctx = resolve_context(state, cli)?;
            let project = ctx.scope.project();
            Ok(PreviewEffect::Setting(SettingEffect {
                setting: "branch_prefix",
                project: project.name().to_string(),
                workspace: None,
                from: project.branch_prefix()?,
                to: if *unset { None } else { set.clone() },
            }))
        }
        Cmd::WorkspaceBranch { set, unset } if set.is_some() || *unset => {
            let ctx = resolve_context(state, cli)?;
            let ws = ctx.scope.require_workspace()?;
            let meta = ws.project().metadata().read()?;
            Ok(PreviewEffect::Setting(SettingEffect {
                setting: "workspace_branch",
                project: ws.project().name().to_string(),
                workspace: Some(ws.name().to_string()),
                from: meta
                    .workspaces
                    .get(ws.name())
                    .and_then(|entry| entry.branch.clone()),
                to: if *unset { None } else { set.clone() },
            }))
        }
        Cmd::Project { action } => {
            let effect = match action {
                ProjectAction::Remove {
                    name,
                    remove_directory,
                } => {
                    let path = state
                        .get(name)
                        .ok_or_else(|| Error::ProjectNotFound(name.clone()))?;
                    ProjectEffect::Remove(ProjectRemovalEffect {
                        name: name.clone(),
                        path: path.to_path_buf(),
                        remove_directory: *remove_directory,
                        config: paths::project_config_dir(name)?,
                        state: paths::project_state_dir(name)?,
                    })
                }
                ProjectAction::Rename {
                    name,
                    new_name,
                    no_move,
                } => {
                    let old = registered_project(state, name)?;
                    let path = if *no_move {
                        old.path().to_path_buf()
                    } else {
                        rename_target_path(&old, new_name)?
                    };
                    ProjectEffect::Rename(ProjectRenameEffect {
                        from: name.clone(),
                        to: new_name.clone(),
                        old_path: old.path().to_path_buf(),
                        new_path: path,
                        moves: !no_move,
                    })
                }
                ProjectAction::Move { name, dir } => {
                    let old = registered_project(state, name)?;
                    ProjectEffect::Move(ProjectMoveEffect {
                        name: name.clone(),
                        old_path: old.path().to_path_buf(),
                        new_path: move_target_path(&old, &PathBuf::from(dir).canonicalize()?)?,
                    })
                }
                ProjectAction::Clone { remote, dir, name } => {
                    let name = name.as_deref().unwrap_or_else(|| derive_clone_name(remote));
                    ProjectEffect::Clone(ProjectCloneEffect {
                        remote: remote.clone(),
                        name: name.to_string(),
                        path: project_clone_path(dir.as_deref(), name)?,
                    })
                }
                ProjectAction::Init { path, name } => {
                    let path = PathBuf::from(path);
                    let name = project_init_name(&path, name.as_deref())?;
                    ProjectEffect::Init(ProjectInitEffect { name, path })
                }
                _ => unreachable!(),
            };
            Ok(PreviewEffect::Project { project: effect })
        }
        Cmd::Add { args, .. } | Cmd::Branch { args } | Cmd::Clone { args } => {
            let ctx = resolve_context(state, cli)?;
            let project = ctx.scope.project();
            let (parent, parent_of) = match &cli.command {
                Cmd::Add {
                    parent, parent_of, ..
                } => (parent.clone(), parent_of.as_deref()),
                Cmd::Branch { .. } => (
                    Some(ctx.scope.require_workspace()?.name().to_string()),
                    None,
                ),
                Cmd::Clone { .. } => {
                    let origin = ctx.scope.require_workspace()?;
                    let meta = project.metadata().read()?;
                    (origin.parent_name(&meta), None)
                }
                _ => unreachable!(),
            };
            let meta = project.metadata().read()?;
            let parent_name = if let Some(child) = parent_of {
                ctx.resolve_target(state, child, TargetScope::SameProject)?
                    .parent_workspace(&meta)
                    .map(|ws| ws.name().to_string())
            } else {
                parent
                    .as_deref()
                    .map(|p| ctx.resolve_target(state, p, TargetScope::SameProject))
                    .transpose()?
                    .map(|ws| ws.name().to_string())
            };
            let child = parent_of
                .map(|s| ctx.resolve_target(state, s, TargetScope::SameProject))
                .transpose()?;
            Ok({
                let effect = WorkspaceCreationEffect {
                    project: project.name().to_string(),
                    name: args.name.clone(),
                    path: Workspace::new(project.clone(), args.name.clone()).path(),
                    parent: parent_name,
                    parent_of: child.map(|ws| ws.name().to_string()),
                    reference: args.git_ref.clone(),
                    branch: args.branch.clone(),
                    detach: args.detach,
                    staged: args.staged,
                    unstaged: args.unstaged,
                    untracked: args.untracked,
                };
                PreviewEffect::Workspace(if matches!(cli.command, Cmd::Clone { .. }) {
                    WorkspaceEffect::Clone(effect)
                } else {
                    WorkspaceEffect::Add(effect)
                })
            })
        }
        Cmd::Remove {
            target,
            keep_branch,
            force,
        } => {
            let ws = resolve_workspace(state, cli, target)?;
            let project = ws.project();
            let meta = project.metadata().read()?;
            let plan = plan_reparents(std::slice::from_ref(&ws), &meta)?;
            Ok(PreviewEffect::Workspace(WorkspaceEffect::Remove(
                WorkspaceRemovalEffect {
                    project: project.name().to_string(),
                    target: WorkspaceRemovalTarget {
                        name: ws.name().to_string(),
                        path: ws.path(),
                        branch: ws.worktree().ok().and_then(|wt| wt.get_branch()),
                    },
                    delete_branch: !keep_branch,
                    force: *force,
                    reparented: plan
                        .reparented()
                        .map(|(workspace, parent)| results::ParentChange {
                            workspace: workspace.to_string(),
                            parent: parent.map(str::to_string),
                        })
                        .collect(),
                },
            )))
        }
        Cmd::Rename { target, new_name } => {
            let ws = resolve_workspace(state, cli, target)?;
            let project = ws.project();
            let meta = project.metadata().read()?;
            Ok(PreviewEffect::Workspace(WorkspaceEffect::Rename(
                WorkspaceRenameEffect {
                    project: project.name().to_string(),
                    from: ws.name().to_string(),
                    to: new_name.clone(),
                    old_path: ws.path(),
                    new_path: Workspace::new(project.clone(), new_name.clone()).path(),
                    branch: ws.worktree()?.get_branch(),
                    parent: ws.parent_workspace(&meta).map(|p| p.name().to_string()),
                },
            )))
        }
        Cmd::Repair {
            project: name,
            dry_run: false,
        } => {
            let p = match name.as_deref() {
                Some(name) => registered_project(state, name)?,
                None => resolve_context(state, cli)?.scope.project().clone(),
            };
            let meta = p.metadata().read()?;
            let plan = plan_repair(&p, &meta)?;
            Ok(PreviewEffect::Workspace(WorkspaceEffect::Repair(
                WorkspaceRepairEffect {
                    project: p.name().to_string(),
                    dry_run: false,
                    pruned: plan.pruned().to_vec(),
                    reparented: plan
                        .reparented()
                        .map(|(ws, parent)| (ws.to_string(), parent.map(str::to_string)))
                        .collect(),
                },
            )))
        }
        Cmd::Snapshot { action } => {
            let ctx = resolve_context(state, cli)?;
            Ok(PreviewEffect::Snapshot(snapshot_effects(
                state,
                &ctx,
                action.as_ref(),
            )?))
        }
        Cmd::Merge { .. } | Cmd::Rebase { .. } => {
            unreachable!("merge and rebase previews use integration_preview")
        }
        _ => unreachable!("action has no mutation preview"),
    }
}

fn snapshot_effects(
    state: &GlobalState,
    ctx: &Context,
    action: Option<&SnapshotAction>,
) -> Result<SnapshotEffect> {
    match action {
        None | Some(SnapshotAction::Create { .. }) => {
            let git_ref = match action {
                Some(SnapshotAction::Create { git_ref }) => git_ref.as_deref(),
                _ => None,
            };
            let ws = ctx.scope.require_workspace()?;
            let resolved = resolve_snapshot_ref(state, ctx, &ws.worktree()?, git_ref)?;
            Ok(SnapshotEffect::Create(SnapshotCreationEffect {
                workspace: ws.name().to_string(),
                reference: git_ref.unwrap_or("HEAD").to_string(),
                resolved: resolved.sha(),
                path: git_ref.is_none().then(|| ws.project().snapshots_path()),
            }))
        }
        Some(SnapshotAction::Restore { file, name }) => {
            let (name, commit) =
                resolve_snapshot_restore(ctx.scope.project(), file, name.as_deref())?;
            Ok(SnapshotEffect::Restore(SnapshotRestoreEffect {
                file: file.clone(),
                name,
                reference: commit.sha(),
            }))
        }
        Some(SnapshotAction::List) => unreachable!("snapshot list has no mutation preview"),
    }
}

fn mutation_confirmation(action: &str) -> String {
    format!("Apply the resolved {action} change?")
}

fn mutation_warnings(_action: &str) -> Vec<String> {
    Vec::new()
}

fn cmd_mutation_preview(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    action: &str,
) -> Result<()> {
    let effects = mutation_effects(state, cli)?;
    out.success(&results::IntegrationPreview {
        plan: results::IntegrationPlan {
            effects,
            warnings: mutation_warnings(action),
            confirmation: mutation_confirmation(action),
            applied_commits: Vec::new(),
            dropped_commits: Vec::new(),
            anchors: Vec::new(),
            changed_paths: Vec::new(),
            overlap_paths: Vec::new(),
            requested_staged_paths: Vec::new(),
            requested_unstaged_paths: Vec::new(),
            requested_untracked_paths: Vec::new(),
            untracked_collisions: Vec::new(),
            stopped: false,
        },
    })?;
    Ok(())
}

fn integration_paths(status: &subspace::git::GitStatus) -> Vec<String> {
    let mut paths: Vec<String> = status
        .index
        .iter()
        .chain(status.worktree.iter())
        .map(|(path, _)| path.display().to_string())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

fn common_paths(left: &[String], right: &[String]) -> Vec<String> {
    let right: HashSet<&str> = right.iter().map(String::as_str).collect();
    left.iter()
        .filter(|path| right.contains(path.as_str()))
        .cloned()
        .collect()
}

fn committed_paths(wt: &Worktree, commits: &[Sha]) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for commit in commits {
        paths.extend(wt.revision_paths(commit)?);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn cli_staged(command: &Cmd) -> bool {
    matches!(command, Cmd::Merge { staged: true, .. })
}

fn cli_unstaged(command: &Cmd) -> bool {
    matches!(command, Cmd::Merge { unstaged: true, .. })
}

fn cli_untracked(command: &Cmd) -> bool {
    matches!(
        command,
        Cmd::Merge {
            untracked: true,
            ..
        }
    )
}

fn merge_commits(
    wt: &Worktree,
    dest: &impl Revision,
    source: &impl Revision,
    edge: Option<&subspace::metadata::ParentEdge>,
    all: bool,
) -> Result<(Vec<Sha>, Vec<Sha>, Sha)> {
    let anchor = if all {
        wt.merge_base(dest, source)?
    } else {
        let edge = edge.ok_or_else(|| anyhow::anyhow!("source has no parent; use --all"))?;
        if !wt.is_ancestor(&edge.base, source)? {
            bail!("source fork point is not in its history");
        }
        edge.base
    };
    Ok((wt.list_revisions(&anchor, source)?, Vec::new(), anchor))
}

fn integration_preview(state: &GlobalState, cli: &Cli) -> Result<results::IntegrationPreview> {
    integration_preview_in_context(state, cli, resolve_context(state, cli)?)
}

fn integration_preview_in_context(
    state: &GlobalState,
    cli: &Cli,
    ctx: Context,
) -> Result<results::IntegrationPreview> {
    let ws = ctx.scope.require_workspace()?;
    let project = ctx.scope.project();
    let meta = project.metadata().read()?;
    let wt = ws.worktree()?;
    let applied: Vec<String>;
    let dropped: Vec<String>;
    let mut anchors = Vec::new();
    let changed: Vec<String>;
    let mut overlap: Vec<String>;
    let mut requested_staged = Vec::new();
    let mut requested = Vec::new();
    let mut requested_untracked = Vec::new();
    let mut collisions = Vec::new();
    let mut stopped = false;
    let summary;
    match &cli.command {
        Cmd::Merge { source, all, .. } => {
            let source = source
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("merge source required"))?;
            let source_ws = ctx.resolve_target(state, source, TargetScope::SameProject)?;
            let base = wt.head()?;
            let source_wt = source_ws.worktree()?;
            let source_head = source_wt.head()?;
            require_merge_chains_current(ws, &source_ws, &meta)?;
            let (selected, skipped, anchor) = merge_commits(
                &wt,
                &base,
                &source_head,
                source_ws.parent_edge(&meta).as_ref(),
                *all,
            )?;
            applied = selected.iter().map(|sha| sha.sha()).collect();
            dropped = skipped.iter().map(|sha| sha.sha()).collect();
            let source_status = source_wt.status()?;
            let destination_status = wt.status()?;
            if cli_staged(&cli.command) {
                requested_staged.extend(
                    source_status
                        .index
                        .iter()
                        .map(|(path, _)| path.display().to_string()),
                );
            }
            if cli_unstaged(&cli.command) {
                requested.extend(
                    source_status
                        .worktree
                        .iter()
                        .filter(|(_, kind)| *kind != GitFileStatus::Untracked)
                        .map(|(path, _)| path.display().to_string()),
                );
            }
            if cli_untracked(&cli.command) {
                requested_untracked.extend(
                    source_status
                        .worktree
                        .iter()
                        .filter(|(_, kind)| *kind == GitFileStatus::Untracked)
                        .map(|(path, _)| path.display().to_string()),
                );
            }
            requested_staged.sort();
            requested_staged.dedup();
            requested.sort();
            requested.dedup();
            requested_untracked.sort();
            let destination_dirty = integration_paths(&destination_status);
            let merge_base = wt.merge_base(&base, &source_head)?;
            let destination_commits = wt.list_revisions(&merge_base, &base)?;
            let mut source_candidates = selected.clone();
            source_candidates.extend(skipped);
            let source_committed = committed_paths(&wt, &source_candidates)?;
            let destination_committed = committed_paths(&wt, &destination_commits)?;
            overlap = common_paths(&source_committed, &destination_committed);
            overlap.extend(common_paths(&requested_staged, &destination_dirty));
            overlap.extend(common_paths(&requested, &destination_dirty));
            overlap.extend(common_paths(&requested_untracked, &destination_dirty));
            overlap.sort();
            overlap.dedup();
            let destination_untracked: HashSet<String> = destination_status
                .worktree
                .iter()
                .filter(|(_, status)| *status == GitFileStatus::Untracked)
                .map(|(path, _)| path.display().to_string())
                .collect();
            let destination_tracked: HashSet<String> =
                wt.tracked_paths(&base)?.into_iter().collect();
            collisions = source_status
                .worktree
                .iter()
                .filter(|_| cli_untracked(&cli.command))
                .filter_map(|(path, status)| {
                    let value = path.display().to_string();
                    (status == &GitFileStatus::Untracked
                        && (destination_untracked.contains(&value)
                            || destination_tracked.contains(&value)))
                    .then_some(value)
                })
                .collect();
            changed = committed_paths(&wt, &selected)?;
            anchors.push(anchor.sha());
            summary = format!("merge {} into {}", source_ws.name(), ws.name());
        }
        Cmd::Rebase {
            base,
            interactive,
            autosquash,
            all,
            ..
        } => {
            let former = ws.parent_workspace(&meta);
            let onto = match base {
                Some(name) => ctx.resolve_target(state, name, TargetScope::SameProject)?,
                None => former.ok_or_else(|| {
                    anyhow::anyhow!("no base specified and workspace has no parent")
                })?,
            };
            let onto_head = onto.worktree()?.head()?;
            let head = wt.head()?;
            let plan = ws.plan_rebase(
                &wt,
                &meta,
                &onto,
                &onto_head,
                &head,
                RebaseMode {
                    interactive: *interactive,
                    autosquash: *autosquash,
                    all: *all,
                },
            )?;
            let replayed = match &plan {
                subspace::workspace::RebasePlan::SkipReplay => Vec::new(),
                subspace::workspace::RebasePlan::Replay { branch_point } => {
                    let replay_base =
                        (*branch_point).map_or_else(|| wt.merge_base(&onto_head, &head), Ok)?;
                    wt.list_revisions(&replay_base, &head)?
                }
            };
            applied = replayed.iter().map(Sha::sha).collect();
            dropped = Vec::new();
            changed = committed_paths(&wt, &replayed)?;
            let merge_base = wt.merge_base(&onto_head, &head)?;
            let onto_commits = wt.list_revisions(&merge_base, &onto_head)?;
            let onto_paths = committed_paths(&wt, &onto_commits)?;
            overlap = common_paths(&changed, &onto_paths);
            anchors.push(onto_head.sha());
            stopped = matches!(
                wt.operation_in_progress(),
                Some(InProgressOperation::Rebase { .. })
            );
            summary = format!("rebase {} onto {}", ws.name(), onto.name());
        }
        _ => unreachable!(),
    }
    Ok(results::IntegrationPreview {
        plan: results::IntegrationPlan {
            effects: PreviewEffect::Integration(match &cli.command {
                Cmd::Merge {
                    source,
                    squash,
                    staged,
                    unstaged,
                    untracked,
                    remove,
                    delete_branch,
                    all,
                    ..
                } => {
                    let source = ctx.resolve_target(
                        state,
                        source
                            .as_deref()
                            .ok_or_else(|| anyhow::anyhow!("merge source required"))?,
                        TargetScope::SameProject,
                    )?;
                    IntegrationEffect::Merge(MergeEffect {
                        all: *all,
                        source: source.name().to_string(),
                        destination: ws.name().to_string(),
                        source_path: source.path(),
                        destination_path: ws.path(),
                        squash: *squash,
                        staged: *staged,
                        unstaged: *unstaged,
                        untracked: *untracked,
                        remove: *remove,
                        delete_branch: *delete_branch,
                        applied_commits: applied.clone(),
                        dropped_commits: dropped.clone(),
                        changed_paths: changed.clone(),
                        overlap_paths: overlap.clone(),
                        requested_staged_paths: requested_staged.clone(),
                        requested_unstaged_paths: requested.clone(),
                        requested_untracked_paths: requested_untracked.clone(),
                        untracked_collisions: collisions.clone(),
                    })
                }
                Cmd::Rebase {
                    base,
                    all,
                    autosquash,
                    ..
                } => IntegrationEffect::Rebase(RebaseEffect {
                    action: "rebase",
                    workspace: ws.name().to_string(),
                    path: ws.path(),
                    base: base.clone(),
                    all: *all,
                    autosquash: *autosquash,
                    stopped,
                    applied_commits: applied.clone(),
                    dropped_commits: dropped.clone(),
                    changed_paths: changed.clone(),
                    overlap_paths: overlap.clone(),
                    anchors: anchors.clone(),
                }),
                _ => unreachable!(),
            }),
            warnings: Vec::new(),
            confirmation: format!("Apply the planned {}?", summary),
            applied_commits: applied,
            dropped_commits: dropped,
            anchors,
            changed_paths: changed,
            overlap_paths: overlap,
            requested_staged_paths: requested_staged,
            requested_unstaged_paths: requested,
            requested_untracked_paths: requested_untracked,
            untracked_collisions: collisions,
            stopped,
        },
    })
}

fn machine_action_fields(name: &str) -> &'static [&'static str] {
    match name {
        "default" => &["set"],
        "branchPrefix" | "workspaceBranch" => &["set", "unset"],
        "list" => &["parents"],
        "diff" | "log" => &["from", "to", "output", "paths", "gitArgs"],
        "commits" => &["diff", "gitArgs"],
        "projectRemove" => &["name", "removeDirectory"],
        "projectRename" => &["name", "newName", "noMove"],
        "projectMove" => &["name", "dir"],
        "projectClone" => &["remote", "dir", "name"],
        "projectInit" => &["path", "name"],
        "add" => &[
            "name",
            "ref",
            "branch",
            "detach",
            "staged",
            "unstaged",
            "untracked",
            "parent",
            "parentOf",
        ],
        "branch" | "clone" => &[
            "name",
            "ref",
            "branch",
            "detach",
            "staged",
            "unstaged",
            "untracked",
        ],
        "remove" => &["target", "keepBranch", "force"],
        "rename" => &["target", "newName"],
        "repair" => &["dryRun"],
        "mergePreview" | "merge" => &[
            "mergeSource",
            "squash",
            "message",
            "all",
            "staged",
            "unstaged",
            "untracked",
            "remove",
            "deleteBranch",
        ],
        "rebasePreview" | "rebase" => &["base", "all", "autoSquash"],
        "mergeAbort" | "rebaseAbort" => &["force"],
        "snapshotCreate" => &["archiveRef"],
        "snapshotRestore" => &["snapshotFile", "name"],
        _ => &[],
    }
}

fn machine_action_required(name: &str) -> &'static [&'static str] {
    match name {
        "diff" | "log" => &["from", "to"],
        "projectRemove" => &["name"],
        "projectRename" => &["name", "newName"],
        "projectMove" => &["name", "dir"],
        "projectClone" => &["remote"],
        "projectInit" => &["path"],
        "add" | "branch" | "clone" => &["name"],
        "remove" => &["target"],
        "rename" => &["target", "newName"],
        "mergePreview" | "merge" => &["mergeSource"],
        "snapshotRestore" => &["snapshotFile"],
        _ => &[],
    }
}

fn machine_action_constraints(name: &str) -> &'static [&'static str] {
    match name {
        "diff" | "log" => &["typed-range", "repository-relative-paths"],
        "branchPrefix" | "workspaceBranch" => &["set-or-unset"],
        "add" => &[
            "parent-or-parentOf",
            "parentOf-excludes-ref",
            "branch-excludes-detach",
        ],
        "branch" | "clone" => &["branch-excludes-detach"],
        "merge" | "mergePreview" => &["deleteBranch-requires-remove", "message-requires-squash"],
        _ => &[],
    }
}

fn machine_action_result(name: &str) -> &'static str {
    match name {
        "children" | "siblings" | "list" | "tree" | "snapshotList" => "array",
        "show" => "any",
        _ => "object",
    }
}

fn machine_capabilities() -> results::Capabilities {
    const READS: &[&str] = &[
        "current",
        "path",
        "root",
        "parent",
        "children",
        "siblings",
        "list",
        "show",
        "inspectWorkspace",
        "inspectProject",
        "tree",
        "diff",
        "log",
        "commits",
        "projectCurrent",
        "projectList",
        "snapshotList",
    ];
    const MANAGED_WRITES: &[&str] = &[
        "projectRemove",
        "projectRename",
        "default",
        "branchPrefix",
        "workspaceBranch",
        "repair",
        "projectMove",
        "projectClone",
        "projectInit",
        "add",
        "branch",
        "clone",
        "remove",
        "rename",
    ];
    const INTEGRATIONS: &[&str] = &[
        "mergePreview",
        "merge",
        "rebasePreview",
        "rebase",
        "mergeContinue",
        "mergeAbort",
        "rebaseContinue",
        "rebaseAbort",
        "snapshotCreate",
        "snapshotRestore",
    ];
    const COMMANDS: &[&str] = &[];
    let groups = results::ActionGroups {
        reads: READS,
        managed_writes: MANAGED_WRITES,
        integrations: INTEGRATIONS,
        commands: COMMANDS,
    };
    let mut actions = BTreeMap::new();
    for (group, names) in [
        ("reads", READS),
        ("managedWrites", MANAGED_WRITES),
        ("integrations", INTEGRATIONS),
        ("commands", COMMANDS),
    ] {
        for name in names {
            let effect = if name.ends_with("Preview") || group == "reads" {
                "read"
            } else if matches!(
                *name,
                "default" | "branchPrefix" | "workspaceBranch" | "repair"
            ) {
                "conditional"
            } else {
                "write"
            };
            actions.insert(
                *name,
                results::ActionCapability {
                    description: format!("Run the {name} machine action."),
                    group,
                    effect,
                    fields: machine_action_fields(name),
                    required: machine_action_required(name),
                    constraints: machine_action_constraints(name),
                    arguments: [name],
                    result: machine_action_result(name),
                },
            );
        }
    }
    results::Capabilities {
        protocol: "subspace-json",
        version: 2,
        features: &["action-contract", "direct-mutation", "mutation-preview"],
        groups,
        actions,
    }
}

fn run(cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    if matches!(&cli.command, Cmd::Capabilities) {
        out.success(&machine_capabilities())?;
        return Ok(());
    }
    let registry = Registry::from_env()?;
    let state = registry.read()?;
    if let Some(action) = mutation_action(&cli.command)
        && cli.preview
    {
        if matches!(
            cli.command,
            Cmd::Merge { resume: true, .. }
                | Cmd::Merge { abort: true, .. }
                | Cmd::Rebase { resume: true, .. }
                | Cmd::Rebase { abort: true, .. }
        ) {
            bail!("recovery commands do not support --preview");
        }
        if matches!(cli.command, Cmd::Merge { .. } | Cmd::Rebase { .. }) {
            out.success(&integration_preview(&state, cli)?)?;
            return Ok(());
        }
        return cmd_mutation_preview(&state, cli, out, action);
    }
    let global = registry.read_settings()?;
    let settings = cli.settings(io::stdout().is_terminal(), io::stderr().is_terminal());
    let hook_stdout = if cli.json {
        HookStdout::Diagnostic
    } else {
        HookStdout::Inherit
    };
    let hooks = HookRunner::with_live_stderr(global.hooks().clone(), hook_stdout, |bytes| {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(bytes);
        let _ = stderr.flush();
    });

    match &cli.command {
        Cmd::Capabilities => unreachable!("capabilities returned before command dispatch"),
        Cmd::Current => cmd_current(&state, out),
        Cmd::Path => cmd_path(&state, cli, out),
        Cmd::Project { action } => {
            cmd_project(&state, cli, &registry, &hooks, settings, out, action)
        }
        Cmd::Root => cmd_root(&state, cli, out),
        Cmd::Parent => cmd_parent(&state, cli, out),
        Cmd::Default { set } => cmd_default(&state, cli, out, set.as_deref()),
        Cmd::BranchPrefix { set, unset } => {
            cmd_branch_prefix(&state, cli, out, set.as_deref(), *unset)
        }
        Cmd::WorkspaceBranch { set, unset } => {
            cmd_workspace_branch(&state, cli, out, set.as_deref(), *unset)
        }
        Cmd::Children => cmd_children(&state, cli, out),
        Cmd::Siblings => cmd_siblings(&state, cli, out),
        Cmd::List { parents } => cmd_list(&state, cli, out, *parents),
        Cmd::Show => cmd_show(&state, cli, out, settings),
        Cmd::Inspect { target } => cmd_inspect(&state, cli, out, target),
        Cmd::Tree => cmd_tree(&state, cli, out, settings),
        Cmd::Diff { range, args } => cmd_diff(&state, cli, out, settings, range, args),
        Cmd::Log { range, args } => cmd_log(&state, cli, out, settings, range, args),
        Cmd::Commits { diff, args } => cmd_commits(&state, cli, out, settings, *diff, args),
        Cmd::Add {
            args,
            parent,
            parent_of,
        } => cmd_add(
            &state,
            cli,
            &hooks,
            out,
            args,
            &resolve_context(&state, cli)?,
            AddMode::Add {
                parent: parent.as_deref(),
                parent_of: parent_of.as_deref(),
                default_source: None,
            },
        ),
        Cmd::Branch { args } => cmd_branch(&state, cli, &hooks, out, args),
        Cmd::Clone { args } => cmd_add(
            &state,
            cli,
            &hooks,
            out,
            args,
            &resolve_context(&state, cli)?,
            AddMode::Clone,
        ),
        Cmd::Remove {
            target,
            keep_branch,
            force,
        } => cmd_remove(
            &state,
            cli,
            &hooks,
            settings,
            out,
            target,
            *keep_branch,
            *force,
        ),
        Cmd::Rename { target, new_name } => cmd_rename(&state, cli, &hooks, out, target, new_name),
        Cmd::Repair { project, dry_run } => {
            cmd_repair(&state, cli, &hooks, out, project.as_deref(), *dry_run)
        }
        Cmd::Merge {
            resume,
            abort,
            force,
            ..
        } if *resume || *abort => {
            cmd_integration_recovery(&state, cli, &hooks, out, "merge", *resume, *force)
        }
        Cmd::Merge {
            source,
            squash,
            message,
            all,
            staged,
            unstaged,
            untracked,
            remove,
            delete_branch,
            ..
        } => cmd_merge(
            &state,
            cli,
            &hooks,
            settings,
            out,
            source
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("merge source required"))?,
            squash.then(|| {
                message
                    .as_ref()
                    .map_or(SquashMode::Edit, |text| SquashMode::Message(text.clone()))
            }),
            *all,
            *staged,
            *unstaged,
            *untracked,
            *remove,
            *delete_branch,
        ),
        Cmd::Rebase {
            resume,
            abort,
            force,
            ..
        } if *resume || *abort => {
            cmd_integration_recovery(&state, cli, &hooks, out, "rebase", *resume, *force)
        }
        Cmd::Rebase {
            base,
            interactive,
            autosquash,
            all,
            ..
        } => cmd_rebase(
            &state,
            cli,
            &hooks,
            settings,
            out,
            base.as_deref(),
            *interactive,
            *autosquash,
            *all,
        ),
        Cmd::Snapshot { action } => {
            cmd_snapshot(&state, cli, &hooks, settings, out, action.as_ref())
        }
    }
}

fn cmd_current(state: &GlobalState, out: &mut output::Stdio) -> Result<()> {
    let scope = Scope::from_path(state, &std::env::current_dir()?)?
        .ok_or_else(|| anyhow::anyhow!("scope is not a workspace"))?;
    let ws = scope
        .workspace()
        .ok_or_else(|| anyhow::anyhow!("scope is not a workspace"))?;
    let result = query::current_workspace(ws);
    if !out.json() {
        out.report(&format!("{}/{}", result.project, result.name));
    }
    out.success(&result)
}

fn cmd_path(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = query::scope_path(&ctx.scope);
    if !out.json() {
        out.report(&result.path);
    }
    out.success(&result)
}

fn cmd_project(
    state: &GlobalState,
    cli: &Cli,
    registry: &Registry,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Stdio,
    action: &ProjectAction,
) -> Result<()> {
    let cmd = &cli.command;
    match action {
        ProjectAction::Current => {
            let cwd = std::env::current_dir()?;
            let scope = Scope::from_path(state, &cwd)?;
            let scope = scope.ok_or_else(|| anyhow::anyhow!("scope is not a project"))?;
            let result = query::current_project(scope.project());
            if !out.json() {
                out.report(result.project);
            }
            out.success(&result)?;
        }
        ProjectAction::Remove {
            name,
            remove_directory,
        } => {
            cmd_project_remove(
                state,
                registry,
                hooks,
                settings,
                out,
                name,
                *remove_directory,
            )?;
        }
        ProjectAction::Rename {
            name,
            new_name,
            no_move,
        } => {
            cmd_project_rename(state, registry, hooks, out, cmd, name, new_name, *no_move)?;
        }
        ProjectAction::Move { name, dir } => {
            cmd_project_move(state, registry, hooks, out, cmd, name, dir)?;
        }
        ProjectAction::List => {
            let result = query::projects(state)?;
            if !out.json() {
                for name in result.0.keys() {
                    out.report(name);
                }
            }
            out.success(&result)?;
        }
        ProjectAction::Clone { remote, dir, name } => {
            cmd_project_clone(
                registry,
                hooks,
                out,
                cmd,
                remote,
                dir.as_deref(),
                name.as_deref(),
            )?;
        }
        ProjectAction::Init { path, name } => {
            cmd_project_init(registry, hooks, out, cmd, path, name.as_deref())?;
        }
    }
    Ok(())
}

/// Resolve the clone destination to the given directory or a directory named after the project.
fn project_clone_path(dir: Option<&str>, name: &str) -> Result<PathBuf> {
    let path = PathBuf::from(dir.unwrap_or(name));
    if path.exists() {
        Ok(path.canonicalize()?)
    } else if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn project_init_name(path: &Path, name: Option<&str>) -> Result<String> {
    if let Some(name) = name {
        return Ok(name.to_string());
    }
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.file_name()
        .and_then(|part| part.to_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("invalid project path: {}", path.display()))
}

/// Reports a declined prompt as a `declined` failure document, with the given message.
/// Returns whether the caller must stop, which holds whenever `confirmed` is false.
fn report_declined<R: std::io::Write, D: std::io::Write, M: std::io::Write>(
    confirmed: bool,
    message: &str,
    out: &mut output::Channel<R, D, M>,
) -> bool {
    if confirmed {
        return false;
    }
    if out.json() {
        out.failure("declined", message);
    }
    true
}

fn cmd_project_remove<R: io::Write, D: io::Write, M: io::Write>(
    state: &GlobalState,
    registry: &Registry,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Channel<R, D, M>,
    name: &str,
    remove_directory: bool,
) -> Result<()> {
    let path = state
        .get(name)
        .ok_or_else(|| Error::ProjectNotFound(name.to_string()))?
        .to_path_buf();

    let config_dir = paths::project_config_dir(name)?;
    let state_dir = paths::project_state_dir(name)?;
    let prompt = if remove_directory {
        format!(
            "deregister {name} and delete {}, {}, and {}? [y/N] ",
            path.display(),
            config_dir.display(),
            state_dir.display()
        )
    } else {
        format!("deregister {name}? [y/N] ")
    };
    if settings.interactive
        && report_declined(
            confirm(settings, &prompt)?,
            &format!("{name} was not deregistered"),
            out,
        )
    {
        return Ok(());
    }

    let project = Project::new(name.to_string(), path)?;
    let result = project_operation::remove(&project, registry, hooks, remove_directory, || {
        out.note(&format!("deregistered {name}"));
    });
    out.operation_result(result)
}

/// Rewrites the worktree links that a move of the project directory breaks. Every linked worktree
/// holds an absolute path back into the repository, so the move breaks all of them until git
/// rewrites the links. A project whose repository does not open has no repair, and the notice says
/// so.
fn repair_worktree_links(
    project: &Project,
    lock: &ProjectLock,
    out: &mut output::Stdio,
) -> Result<()> {
    match project.anchor_worktree() {
        Ok(anchor) => {
            let paths: Vec<PathBuf> = project.workspaces()?.iter().map(|ws| ws.path()).collect();
            Ok(anchor.repair_paths(lock, &paths)?)
        }
        Err(e) => {
            out.note(&format!("cannot repair worktree links: {e}"));
            Ok(())
        }
    }
}

/// Resolves a registered project by name, for a change to its directory. The directory must be a
/// project root.
fn registered_project(state: &GlobalState, name: &str) -> Result<Project> {
    let path = state
        .get(name)
        .ok_or_else(|| Error::ProjectNotFound(name.to_string()))?
        .to_path_buf();
    Project::open(name.to_string(), path.clone())?
        .ok_or_else(|| anyhow::anyhow!("not a project root: {}", path.display()))
}

/// Returns the original failure after restoring the name-keyed files and project directory.
fn rollback_relocation(
    project: &Project,
    new_path: &Path,
    directory_moved: &mut bool,
    undo: impl FnOnce() -> Result<()>,
    error: anyhow::Error,
) -> anyhow::Error {
    let mut failures = Vec::new();
    if let Err(failure) = undo() {
        failures.push(format!("name-keyed files: {failure:#}"));
    }
    if *directory_moved {
        match std::fs::rename(new_path, project.path()) {
            Ok(()) => *directory_moved = false,
            Err(failure) => failures.push(format!("project directory: {failure}")),
        }
    }
    if failures.is_empty() {
        error
    } else {
        anyhow::anyhow!("{error:#}\nrollback failed:\n{}", failures.join("\n"))
    }
}

/// Moves `project` to `new_name` at `new_path`, and points everything that names it at the new
/// place. It moves the directory, runs `finish` for the name-keyed moves of the caller, and
/// rewrites the registry last. So a failure leaves the old name everywhere, or a project that
/// resolves in whole.
///
/// It repairs the worktree links that the directory move broke last of all, after the registry
/// write. So a repair that fails leaves a project that still resolves, and `subspace repair` can
/// finish the work.
///
/// The caller reports the outcome after the project lock drops.
#[allow(clippy::too_many_arguments)]
fn relocate_project<U>(
    registry: &Registry,
    out: &mut output::Stdio,
    cmd: &Cmd,
    project: &Project,
    new_name: &str,
    new_path: &Path,
    changes: &mut results::RelocationChanges,
    finish: impl FnOnce(&Project) -> Result<U>,
) -> Result<()>
where
    U: FnOnce() -> Result<()>,
{
    let holder = lock_holder(&Scope::Project(project.clone()), cmd);
    let lock = project.lock(&holder)?;
    let target = Project::new(new_name.to_string(), new_path.to_path_buf())?;
    if new_path != project.path() {
        std::fs::rename(project.path(), new_path)?;
        changes.directory_moved = true;
    }

    let undo = match finish(&target) {
        Ok(undo) => undo,
        Err(error) => {
            return Err(rollback_relocation(
                project,
                new_path,
                &mut changes.directory_moved,
                || Ok(()),
                error,
            ));
        }
    };

    if let Err(error) = registry.update(|state| {
        state.remove(project.name())?;
        state.insert(new_name, new_path.to_path_buf())
    }) {
        return Err(rollback_relocation(
            project,
            new_path,
            &mut changes.directory_moved,
            undo,
            error.into(),
        ));
    }

    changes.relocated = true;
    if changes.directory_moved {
        repair_worktree_links(&target, &lock, out)?;
    }
    drop(lock);

    Ok(())
}

fn remove_new_empty_config_dir(path: Option<&Path>, existed: bool) -> Result<()> {
    if !existed
        && let Some(path) = path
        && path.is_dir()
        && std::fs::read_dir(path)?.next().is_none()
    {
        std::fs::remove_dir(path)?;
    }
    Ok(())
}

fn relocate_project_metadata(
    old_config: &Path,
    new_config: &Path,
    old_state: &Path,
    new_state: &Path,
) -> Result<Box<dyn FnOnce() -> Result<()>>> {
    let old_config = old_config.to_path_buf();
    let new_config = new_config.to_path_buf();
    let old_state = old_state.to_path_buf();
    let new_state = new_state.to_path_buf();
    let moved_config = old_config.exists();
    let moved_state = old_state.exists();
    let target_config_dir = new_config.parent().map(Path::to_path_buf);
    let target_config_dir_existed = target_config_dir.as_ref().is_some_and(|path| path.exists());
    if moved_config && let Some(parent) = &target_config_dir {
        std::fs::create_dir_all(parent)?;
    }
    if moved_state && let Some(parent) = new_state.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if moved_config {
        std::fs::rename(&old_config, &new_config)?;
    }
    if moved_state && let Err(error) = std::fs::rename(&old_state, &new_state) {
        if moved_config {
            std::fs::rename(&new_config, &old_config).map_err(|rollback| {
                anyhow::anyhow!("state move failed: {error}\nconfig rollback failed: {rollback}")
            })?;
            remove_new_empty_config_dir(target_config_dir.as_deref(), target_config_dir_existed)?;
        }
        return Err(error.into());
    }
    Ok(Box::new(move || {
        if moved_state {
            std::fs::rename(&new_state, &old_state)?;
        }
        if moved_config {
            std::fs::rename(&new_config, &old_config)?;
            remove_new_empty_config_dir(target_config_dir.as_deref(), target_config_dir_existed)?;
        }
        Ok(())
    }))
}

#[allow(clippy::too_many_arguments)]
fn cmd_project_rename(
    state: &GlobalState,
    registry: &Registry,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    cmd: &Cmd,
    name: &str,
    new_name: &str,
    no_move: bool,
) -> Result<()> {
    let project = registered_project(state, name)?;

    validate_project_name(new_name)?;
    if new_name == project.name() {
        bail!("project is already named {new_name}");
    }
    if state.get(new_name).is_some() {
        return Err(Error::ProjectExists(new_name.to_string()).into());
    }

    let new_metadata_config =
        Project::new(new_name.to_string(), project.path().to_path_buf())?.metadata_config_path();
    if new_metadata_config.exists() {
        bail!(
            "config file already exists: {}",
            new_metadata_config.display()
        );
    }
    let new_state = paths::project_state_dir(new_name)?;
    if new_state.exists() {
        bail!("state directory already exists: {}", new_state.display());
    }

    let new_path = if no_move {
        project.path().to_path_buf()
    } else {
        let path = rename_target_path(&project, new_name)?;
        if path.exists() {
            bail!("directory already exists: {}", path.display());
        }
        path
    };

    let moved = new_path != project.path();
    let old_path = project.path().to_path_buf();
    let old_config = project.metadata_config_path();
    let old_state = project.state_path();

    let renamed = Project::new(new_name.to_string(), new_path.clone())?;
    let pending = [(
        HookKind::ProjectRename,
        project_fields(&renamed)
            .previous(project.name())
            .previous_path(old_path.to_string_lossy()),
    )];
    let mut report = results::ProjectRenameResult {
        project: new_name,
        previous: project.name(),
        path: new_path.display().to_string(),
        previous_path: old_path.display().to_string(),
        changes: results::RelocationChanges::default(),
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        progress.pre(hooks, &pending, &mut report.hooks)?;
        let relocation = relocate_project(
            registry,
            out,
            cmd,
            &project,
            new_name,
            &new_path,
            &mut report.changes,
            |renamed| {
                relocate_project_metadata(
                    &old_config,
                    &renamed.metadata_config_path(),
                    &old_state,
                    &renamed.state_path(),
                )
            },
        );
        if report.changes.relocated || report.changes.directory_moved {
            progress.applied();
        }
        relocation?;
        out.note(&format!("renamed {} -> {new_name}", project.name()));
        if moved {
            out.note(&format!("moved to {}", new_path.display()));
        }
        progress.post(hooks, &pending, &mut report.hooks)?;
        Ok(())
    })();
    out.operation_result(progress.finish(report, outcome))
}

fn cmd_project_move(
    state: &GlobalState,
    registry: &Registry,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    cmd: &Cmd,
    name: &str,
    dir: &str,
) -> Result<()> {
    let project = registered_project(state, name)?;

    let dest = PathBuf::from(dir);
    let dest = dest
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("directory does not exist: {}", dest.display()))?;
    let new_path = move_target_path(&project, &dest)?;
    if new_path == project.path() {
        bail!("project is already in {}", dest.display());
    }
    if new_path.exists() {
        bail!("directory already exists: {}", new_path.display());
    }

    if std::fs::metadata(project.path())?.dev() != std::fs::metadata(&dest)?.dev() {
        bail!(
            "cannot move across filesystems: {} and {} are on different devices",
            project.path().display(),
            dest.display()
        );
    }

    let old_path = project.path().to_path_buf();

    let moved_project = Project::new(name.to_string(), new_path.clone())?;
    let pending = [(
        HookKind::ProjectMove,
        project_fields(&moved_project).previous_path(old_path.to_string_lossy()),
    )];
    let mut report = results::ProjectMoveResult {
        project: name,
        path: new_path.display().to_string(),
        previous_path: old_path.display().to_string(),
        changes: results::RelocationChanges::default(),
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        progress.pre(hooks, &pending, &mut report.hooks)?;
        let relocation = relocate_project(
            registry,
            out,
            cmd,
            &project,
            name,
            &new_path,
            &mut report.changes,
            |_| Ok(|| Ok(())),
        );
        if report.changes.relocated || report.changes.directory_moved {
            progress.applied();
        }
        relocation?;
        out.note(&format!("moved {name} to {}", new_path.display()));
        progress.post(hooks, &pending, &mut report.hooks)?;
        Ok(())
    })();
    out.operation_result(progress.finish(report, outcome))
}

/// The project name that a remote URL yields: the last path segment without any `.git` suffix.
fn derive_clone_name(remote: &str) -> &str {
    let last = remote
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(remote);
    last.strip_suffix(".git").unwrap_or(last)
}

fn cmd_project_clone(
    registry: &Registry,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    cmd: &Cmd,
    remote: &str,
    dir: Option<&str>,
    name: Option<&str>,
) -> Result<()> {
    let name = name.unwrap_or_else(|| derive_clone_name(remote));
    validate_project_name(name)?;
    if registry.read()?.get(name).is_some() {
        return Err(Error::ProjectExists(name.to_string()).into());
    }

    let remote = if Path::new(remote).exists() {
        std::fs::canonicalize(remote)?
            .to_string_lossy()
            .into_owned()
    } else {
        remote.to_string()
    };
    let path = project_clone_path(dir, name)?;
    let planned = Project::new(name.to_string(), path)?;
    let holder = lock_holder(&Scope::Project(planned.clone()), cmd);
    let result =
        project_operation::create(&planned, registry, hooks, &holder, |worktrees, _lock| {
            let worktree = worktree::clone_repo(worktrees, &remote, &worktrees.join(".clone-tmp"))?;
            let branch = worktree.get_branch().unwrap_or_else(|| "main".to_string());
            validate_name(&branch)?;
            worktree::rename_worktree(worktree, &worktrees.join(&branch))?;
            Ok(branch)
        });
    out.operation_result(result)
}

fn cmd_project_init(
    registry: &Registry,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    cmd: &Cmd,
    path: &str,
    name: Option<&str>,
) -> Result<()> {
    let path = PathBuf::from(path);
    let name = project_init_name(&path, name)?;
    validate_project_name(&name)?;
    if registry.read()?.get(&name).is_some() {
        return Err(Error::ProjectExists(name).into());
    }
    let planned = Project::new(name.clone(), path)?;
    let holder = lock_holder(&Scope::Project(planned.clone()), cmd);
    let result =
        project_operation::create(&planned, registry, hooks, &holder, |worktrees, _lock| {
            let worktree = Worktree::init_empty(&worktrees.join(".init-tmp"))?;
            let branch = worktree
                .head_branch_name()
                .unwrap_or_else(|| "main".to_string());
            validate_name(&branch)?;
            worktree::rename_worktree(worktree, &worktrees.join(&branch))?;
            Ok(branch)
        });
    out.operation_result(result)
}

fn cmd_root(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = query::root(ctx.scope.require_workspace()?)?;
    if !out.json() {
        out.report(&result.name);
    }
    out.success(&result)
}

fn cmd_parent(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = query::parent(ctx.scope.require_workspace()?)?;
    if !out.json() {
        out.report(&result.name);
    }
    out.success(&result)
}

fn cmd_default(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    workspace: Option<&str>,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = setting::default_workspace(
        ctx.scope.project(),
        workspace,
        &lock_holder(&ctx.scope, &cli.command),
    )?;
    if let Some(name) = workspace {
        out.note(&format!("default workspace set to {name}"));
    } else if !out.json()
        && let Some(name) = &result.value
    {
        out.report(name);
    }
    out.success(&result)
}

fn cmd_branch_prefix(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    value: Option<&str>,
    unset: bool,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let change = if unset || value.is_some() {
        SettingChange::Write(value)
    } else {
        SettingChange::Read
    };
    let result = setting::branch_prefix(
        ctx.scope.project(),
        change,
        &lock_holder(&ctx.scope, &cli.command),
    )?;
    if let Some(value) = value {
        out.note(&format!("branch prefix set to {value}"));
    } else if unset {
        out.note("branch prefix cleared");
    } else if !out.json()
        && let Some(value) = &result.value
    {
        out.report(value);
    }
    out.success(&result)
}

fn cmd_workspace_branch(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Channel<impl Write, impl Write, impl Write>,
    value: Option<&str>,
    unset: bool,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    workspace_branch(ws, cli, out, value, unset)
}

fn workspace_branch(
    ws: &Workspace,
    cli: &Cli,
    out: &mut output::Channel<impl Write, impl Write, impl Write>,
    value: Option<&str>,
    unset: bool,
) -> Result<()> {
    let change = if unset || value.is_some() {
        SettingChange::Write(value)
    } else {
        SettingChange::Read
    };
    let result = setting::workspace_branch(
        ws,
        change,
        &lock_holder(&Scope::Workspace(ws.clone()), &cli.command),
    )?;
    if let Some(value) = value {
        out.note(&format!("workspace branch set to {value}"));
    } else if unset {
        out.note("workspace branch cleared");
    } else if !out.json()
        && let Some(value) = &result.value
    {
        out.report(value);
    }
    out.success(&result)
}

fn cmd_children(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = query::children(ctx.scope.require_workspace()?)?;
    if !out.json() {
        for name in &result.0 {
            out.report(name);
        }
    }
    out.success(&result)
}

fn cmd_siblings(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let result = query::siblings(ctx.scope.require_workspace()?)?;
    if !out.json() {
        for name in &result.0 {
            out.report(name);
        }
    }
    out.success(&result)
}

/// Prints the workspace names of the project. The machine result always names the parent edge.
/// `--parents` governs the text form alone: it adds a `name<TAB>parent` shape there, so one action
/// keeps one machine shape.
fn cmd_list(state: &GlobalState, cli: &Cli, out: &mut output::Stdio, parents: bool) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let workspaces = ctx.scope.project().workspaces()?;
    let edges = if out.json() || parents {
        let meta = ctx.scope.project().metadata().read()?;
        let known: HashSet<&str> = workspaces.iter().map(|ws| ws.name()).collect();
        Some(meta.edges(&known))
    } else {
        None
    };
    if out.json() {
        let names: Vec<&str> = workspaces.iter().map(|ws| ws.name()).collect();
        out.success(&results::WorkspaceList(results::workspace_list(
            &names,
            edges.as_ref().unwrap(),
        )))?;
        return Ok(());
    }
    if let Some(edges) = &edges {
        for ws in &workspaces {
            let parent = edges.get(ws.name()).map(String::as_str).unwrap_or("");
            out.report(&format!("{}\t{}", ws.name(), parent));
        }
    } else {
        for ws in &workspaces {
            out.report(ws.name());
        }
    }
    Ok(())
}

fn cmd_show(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    settings: ClientSettings,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let color = settings.color;
    let meta = ctx.scope.project().metadata().read()?;

    match ctx.scope.workspace() {
        Some(workspace) => {
            let info = workspace.info(&meta)?;
            if out.json() {
                out.success(&results::workspace_status(&info, &meta, workspace.name()))?;
            } else {
                println!(
                    "{}",
                    format::format_workspace_details(workspace.name(), &info, color)
                );
            }
        }
        None => {
            let trees = WorkspaceTree::roots(ctx.scope.project())?;
            let mut info_map = HashMap::new();
            for tree in &trees {
                for node in tree.nodes() {
                    if let Ok(info) = node.info(&meta) {
                        info_map.insert(node.name().to_string(), info);
                    }
                }
            }
            let mut workspaces = ctx.scope.project().workspaces()?;
            workspaces.sort_by(|a, b| a.name().cmp(b.name()));
            if out.json() {
                let views: Vec<_> = workspaces
                    .iter()
                    .map(|ws| results::WorkspaceStatusEntry {
                        name: ws.name(),
                        status: info_map
                            .get(ws.name())
                            .map(|info| results::workspace_status(info, &meta, ws.name())),
                    })
                    .collect();
                out.success(&results::ProjectStatus(views))?;
            } else {
                for ws in &workspaces {
                    match info_map.get(ws.name()) {
                        Some(info) => println!(
                            "{}",
                            format::format_workspace_details(ws.name(), info, color)
                        ),
                        None => println!("{}", ws.name()),
                    }
                }
            }
        }
    }
    Ok(())
}

fn cmd_inspect<R: Write, D: Write, M: Write>(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Channel<R, D, M>,
    target: &InspectTarget,
) -> Result<()> {
    inspect_in_context(resolve_context(state, cli)?, out, target)
}

fn inspect_in_context<R: Write, D: Write, M: Write>(
    ctx: Context,
    out: &mut output::Channel<R, D, M>,
    target: &InspectTarget,
) -> Result<()> {
    match target {
        InspectTarget::Workspace => {
            let result = query::inspect_workspace(ctx.scope.require_workspace()?)?;
            if !out.json() {
                out.report(&format!(
                    "{}/{} {}",
                    result.project, result.name, result.path
                ));
            }
            out.success(&result)
        }
        InspectTarget::Project => {
            let result = query::inspect_project(ctx.scope.project())?;
            if !out.json() {
                out.report(&result.project);
            }
            out.success(&result)
        }
    }
}

fn cmd_tree(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    settings: ClientSettings,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let project = ctx.scope.project();
    let color = settings.color;
    let meta = project.metadata().read()?;

    let sort_key = |ws: &Workspace| ws.name().to_string();

    let mark_name = ctx.scope.workspace().map(|ws| ws.name().to_string());

    let trees = match ctx.scope.workspace() {
        Some(ws) => vec![WorkspaceTree::from_workspace(ws)?],
        None => WorkspaceTree::roots(project)?,
    };
    if out.json() {
        let mut info_map = HashMap::new();
        for tree in &trees {
            for node in tree.nodes() {
                if let Ok(info) = node.info(&meta) {
                    info_map.insert(node.name().to_string(), info);
                }
            }
        }
        out.success(&results::WorkspaceForest(results::workspace_tree(
            &trees,
            &info_map,
            &meta,
            mark_name.as_deref(),
        )))?;
        return Ok(());
    }
    for (i, tree) in trees.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let mut info_map = HashMap::new();
        for node in tree.nodes() {
            if let Ok(info) = node.info(&meta) {
                info_map.insert(node.name().to_string(), info);
            }
        }
        let label = |ws: &Workspace| -> String {
            let display_name = if mark_name.as_deref() == Some(ws.name()) {
                format::ansi(format::Color::Cyan, ws.name(), color)
            } else {
                ws.name().to_string()
            };
            match info_map.get(ws.name()) {
                Some(info) => format::format_tree_workspace(&display_name, info, color),
                None => display_name,
            }
        };
        print!("{}", format::render_tree(tree, &sort_key, &label));
    }
    Ok(())
}

fn resolve_endpoint(ctx: &Context, state: &GlobalState, key: &str) -> Result<Sha> {
    let key = if key.is_empty() { "@current" } else { key };
    let ws = ctx.resolve_target(state, key, TargetScope::SameProject)?;
    Ok(ws.worktree()?.head()?.commit())
}

fn parse_range(ctx: &Context, state: &GlobalState, target: &str) -> Result<String> {
    if let Some((left, right)) = target.split_once("...").or_else(|| target.split_once("..")) {
        let left = resolve_endpoint(ctx, state, left)?;
        let right = resolve_endpoint(ctx, state, right)?;
        format_range(ctx, &left, &right)
    } else {
        let left = resolve_endpoint(ctx, state, target)?;
        let right = resolve_endpoint(ctx, state, "@current")?;
        format_range(ctx, &left, &right)
    }
}

fn format_range(ctx: &Context, left: &Sha, right: &Sha) -> Result<String> {
    Ok(ctx
        .scope
        .require_workspace()?
        .worktree()?
        .comparison_range(left, right)?
        .git_spec())
}

fn flag_range(ctx: &Context, state: &GlobalState, range: &RangeArgs) -> Result<Option<String>> {
    if let (Some(left), Some(right)) = (range.from.as_deref(), range.to.as_deref()) {
        let left = resolve_endpoint(ctx, state, left)?;
        let right = resolve_endpoint(ctx, state, right)?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    if range.parent {
        let left = resolve_endpoint(ctx, state, "@parent")?;
        let right = resolve_endpoint(ctx, state, "@current")?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    if range.root {
        let left = resolve_endpoint(ctx, state, "@root")?;
        let right = resolve_endpoint(ctx, state, "@current")?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    if let Some(ws) = range.in_ws.as_deref() {
        let left = resolve_endpoint(ctx, state, "@parent")?;
        let right = resolve_endpoint(ctx, state, ws)?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    if let Some(ws) = range.from.as_deref() {
        let left = resolve_endpoint(ctx, state, ws)?;
        let right = resolve_endpoint(ctx, state, "@current")?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    if let Some(ws) = range.to.as_deref() {
        let left = resolve_endpoint(ctx, state, "@current")?;
        let right = resolve_endpoint(ctx, state, ws)?;
        return Ok(Some(format_range(ctx, &left, &right)?));
    }
    Ok(None)
}

fn strip_git_separator(args: &[String]) -> &[String] {
    if args.first().is_some_and(|arg| arg == "--") {
        &args[1..]
    } else {
        args
    }
}

fn split_target<'a>(
    ctx: &Context,
    state: &GlobalState,
    range: &RangeArgs,
    args: &'a [String],
) -> Result<(Option<String>, &'a [String])> {
    let positional = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => Some((first.as_str(), rest)),
        _ => None,
    };
    match (flag_range(ctx, state, range)?, positional) {
        (Some(_), Some((first, _))) => {
            bail!("range flag conflicts with positional target: {first}")
        }
        (Some(rev), None) => Ok((Some(rev), args)),
        (None, Some((first, rest))) => Ok((Some(parse_range(ctx, state, first)?), rest)),
        (None, None) => Ok((None, args)),
    }
}

/// The `--color=<when>` argument of git, from the resolved color setting. It goes at the front of a
/// git invocation that passes arguments through, so a `--color` value that only git knows, such as
/// `--color=true`, still wins from the trailing arguments.
fn git_color_arg(settings: ClientSettings) -> String {
    let when = if settings.color { "always" } else { "never" };
    format!("--color={when}")
}

/// The [`ColorChoice`] that a `--color` value names, or `None` for a value that only git knows,
/// such as `true`.
fn color_choice(value: &str) -> Option<ColorChoice> {
    ColorChoice::from_str(value, false).ok()
}

/// Takes a `--color` out of the arguments that `diff` and `log` pass to git, and folds it into the
/// settings.
///
/// Clap gives the trailing arguments every token after the first one it does not know. So a
/// `--color` after such a token reaches git, which reads the value of the space form as a revision.
/// This handles the `--color never` form and the `--color=never` form instead, and the last one
/// wins. It leaves a value that only git knows in place for git.
///
/// In JSON mode, `auto` means no color, because the machine result is not a terminal.
fn take_passthrough_color(
    settings: ClientSettings,
    json: bool,
    args: &[String],
) -> (ClientSettings, Vec<String>) {
    let mut choice = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let taken = match arg.strip_prefix("--color=") {
            Some(value) => color_choice(value),
            None if arg == "--color" => {
                let value = args.peek().and_then(|next| color_choice(next));
                if value.is_some() {
                    args.next();
                }
                value
            }
            None => None,
        };
        match taken {
            Some(value) => choice = Some(value),
            None => rest.push(arg.clone()),
        }
    }
    let settings = choice.map_or(settings, |choice| {
        let flag = match (choice, json) {
            (ColorChoice::Auto, true) => Some(false),
            (choice, _) => color_flag(choice),
        };
        settings.with_color(flag)
    });
    (settings, rest)
}

/// Warns when an edge on the chain of `ws` up to `bound` rewrote the history below its anchor. It
/// does not fail. A `bound` of `None` scans up to the root.
///
/// An error of the scan, such as a dangling parent, becomes a warning too, so a read-only command
/// like `diff` or `log` always runs.
fn warn_if_parent_rewritten(
    ws: &Workspace,
    meta: &ProjectMeta,
    bound: Option<&Workspace>,
    out: &mut output::Stdio,
) {
    match ws.first_rewritten_edge(meta, bound) {
        Ok(Some((child, dropped))) => {
            let message = Error::ParentRewritten {
                workspace: child.name().to_string(),
                dropped,
            };
            out.warn(&message.to_string());
        }
        Ok(None) => {}
        Err(err) => out.warn(&err.to_string()),
    }
}

/// The rewrite scan that a range flag asks for: no scan, or a scan that starts at one workspace and
/// stops at an ancestor. A `bound` of `None` walks to the root.
enum RewriteScan {
    NoScan,
    Scan {
        start: Workspace,
        bound: Option<Workspace>,
    },
}

/// Resolves the rewrite scan that a range asks for.
///
/// `--parent` scans `ws` and stops at its direct parent. `--root` scans `ws` and walks to the root.
/// `--in <WS>` scans the resolved `WS`, which is the right endpoint of the range, because `--in`
/// runs from `@parent` to `WS`, and stops at the direct parent of `ws`. `--from <WS>` and `--to
/// <WS>` scan `ws` and stop at the resolved `WS`, when `WS` is an ancestor of `ws` in the stored
/// parent chain. The scan follows the stored ancestor relation, not the direction of the diff.
///
/// It gives `NoScan` when no range flag is set, when the target of `--in`, `--from`, or `--to` does
/// not resolve, and when the target of `--from` or `--to` is not an ancestor of `ws`.
fn range_rewrite_scan(
    ctx: &Context,
    state: &GlobalState,
    ws: &Workspace,
    range: &RangeArgs,
    meta: &ProjectMeta,
    out: &mut output::Stdio,
) -> Result<RewriteScan> {
    if range.parent {
        return Ok(RewriteScan::Scan {
            start: ws.clone(),
            bound: ws.parent_workspace(meta),
        });
    }
    if range.root {
        return Ok(RewriteScan::Scan {
            start: ws.clone(),
            bound: None,
        });
    }
    if let Some(target) = range.in_ws.as_deref() {
        return Ok(
            match ctx.resolve_target(state, target, TargetScope::SameProject) {
                Ok(target_ws) => RewriteScan::Scan {
                    start: target_ws,
                    bound: ws.parent_workspace(meta),
                },
                Err(_) => RewriteScan::NoScan,
            },
        );
    }
    if let Some(target) = range.from.as_deref().or(range.to.as_deref()) {
        return ancestor_rewrite_scan(ctx, state, ws, target, meta, out);
    }
    Ok(RewriteScan::NoScan)
}

/// Resolves `target`. When the target is an ancestor of `ws` in the stored parent chain, it scans
/// `ws` and stops at the target. `--from` and `--to` share it.
fn ancestor_rewrite_scan(
    ctx: &Context,
    state: &GlobalState,
    ws: &Workspace,
    target: &str,
    meta: &ProjectMeta,
    out: &mut output::Stdio,
) -> Result<RewriteScan> {
    let target_ws = match ctx.resolve_target(state, target, TargetScope::SameProject) {
        Ok(target_ws) => target_ws,
        Err(_) => return Ok(RewriteScan::NoScan),
    };
    let is_ancestor = match ws.has_ancestor(&target_ws, meta) {
        Ok(is_ancestor) => is_ancestor,
        Err(err) => {
            out.warn(&err.to_string());
            return Ok(RewriteScan::NoScan);
        }
    };
    Ok(if is_ancestor {
        RewriteScan::Scan {
            start: ws.clone(),
            bound: Some(target_ws),
        }
    } else {
        RewriteScan::NoScan
    })
}

/// Warns when the base workspace of the range sits above `ws` across a rewritten edge. See
/// [`range_rewrite_scan`] for how each range flag maps to a scan. It reads the metadata only when a
/// range flag is set, so a range with no flag skips the read.
fn warn_if_range_parent_rewritten(
    ctx: &Context,
    state: &GlobalState,
    ws: &Workspace,
    range: &RangeArgs,
    out: &mut output::Stdio,
) -> Result<()> {
    if !range.is_set() {
        return Ok(());
    }
    let meta = ctx.scope.project().metadata().read()?;
    if let RewriteScan::Scan { start, bound } =
        range_rewrite_scan(ctx, state, ws, range, &meta, out)?
    {
        warn_if_parent_rewritten(&start, &meta, bound.as_ref(), out);
    }
    Ok(())
}

/// The client settings of a pass-through git run. In JSON mode the machine result is not a
/// terminal, so an automatic color choice means no color. An explicit `--color` still wins.
fn capture_settings<R: io::Write, D: io::Write, M: io::Write>(
    cli: &Cli,
    settings: ClientSettings,
    out: &output::Channel<R, D, M>,
) -> ClientSettings {
    if out.json() {
        cli.settings(false, false)
    } else {
        settings
    }
}

/// Writes the machine result of a pass-through git command. A failed git run gives one error
/// document and a nonzero process status.
fn report_passthrough<R: io::Write, D: io::Write, M: io::Write>(
    out: &mut output::Channel<R, D, M>,
    command: &str,
    rev: Option<&str>,
    args: &[String],
    run: &subspace::worktree::CapturedGit,
) -> Result<()> {
    if !run.status.success() {
        let code = run
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        out.failure("git", &format!("git {command} exited with status {code}"));
        return Ok(());
    }
    out.success(&results::GitQueryResult {
        command,
        range: rev,
        args,
        stdout: &run.stdout,
    })
}

/// Formats a process exit status as `<code>` or `signal` when the process died from a signal.
fn exit_code(status: &std::process::ExitStatus) -> String {
    status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".to_string())
}

fn cmd_diff(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    settings: ClientSettings,
    range: &RangeArgs,
    args: &[String],
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    let wt = ws.worktree()?;
    warn_if_range_parent_rewritten(&ctx, state, ws, range, out)?;
    let (rev, extra) = split_target(&ctx, state, range, args)?;
    let extra = strip_git_separator(extra);
    let (settings, extra) =
        take_passthrough_color(capture_settings(cli, settings, out), out.json(), extra);
    let mut diff_args = vec![git_color_arg(settings)];
    if let Some(output) = range.output {
        diff_args.push(
            match output {
                OutputMode::Patch => "--patch",
                OutputMode::Stat => "--stat",
                OutputMode::NameOnly => "--name-only",
            }
            .to_string(),
        );
    }
    diff_args.extend(extra);
    if !range.paths.is_empty() {
        diff_args.push("--".to_string());
        diff_args.extend(range.paths.iter().cloned());
    }
    if out.json() {
        let run = wt.diff_captured(rev.as_deref(), &diff_args)?;
        return report_passthrough(out, "diff", rev.as_deref(), &diff_args, &run);
    }
    let st = wt.diff(rev.as_deref(), &diff_args)?;
    if !st.success() {
        process::exit(st.code().unwrap_or(1));
    }
    Ok(())
}

fn required_edge_commits(ws: &Workspace, meta: &ProjectMeta) -> Result<(String, Vec<Sha>)> {
    let edge = ws
        .edge(meta)?
        .ok_or_else(|| Error::NoParentForkPoint(ws.name().to_string()))?;
    let spec = edge.diff_spec();
    let Some(ahead) = edge.ahead else {
        return Err(Error::ForkPointOutsideHistory(ws.name().to_string()).into());
    };
    if edge.behind.is_none() {
        return Err(Error::ForkPointOutsideHistory(
            ws.parent_name(meta).expect("edge has a parent"),
        )
        .into());
    }
    Ok((spec, ahead))
}

fn edge_log_args(mut commits: Vec<Sha>) -> Vec<String> {
    commits.reverse();
    let mut args = vec!["--no-walk=unsorted".to_string()];
    if commits.is_empty() {
        args.extend(["HEAD".to_string(), "^HEAD".to_string()]);
    } else {
        args.extend(commits.iter().map(Sha::sha));
    }
    args
}

fn cmd_log(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    settings: ClientSettings,
    range: &RangeArgs,
    args: &[String],
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    let wt = ws.worktree()?;
    warn_if_range_parent_rewritten(&ctx, state, ws, range, out)?;
    let (rev, extra, edge_commits) = if range.parent {
        if let Some(first) = args.first().filter(|first| !first.starts_with('-')) {
            bail!("range flag conflicts with positional target: {first}");
        }
        let meta = ws.project().metadata().read()?;
        let (spec, ahead) = required_edge_commits(ws, &meta)?;
        (Some(spec), args, Some(ahead))
    } else {
        let (rev, extra) = split_target(&ctx, state, range, args)?;
        (rev, extra, None)
    };
    let extra = strip_git_separator(extra);
    let (settings, extra) =
        take_passthrough_color(capture_settings(cli, settings, out), out.json(), extra);
    let mut log_args: Vec<String> = vec![git_color_arg(settings)];
    if let Some(output) = range.output {
        log_args.push(
            match output {
                OutputMode::Patch => "--patch",
                OutputMode::Stat => "--stat",
                OutputMode::NameOnly => "--name-only",
            }
            .to_string(),
        );
    }
    if let Some(commits) = edge_commits {
        log_args.extend(edge_log_args(commits));
    } else if rev.as_deref().is_some_and(|r| r.contains("...")) {
        log_args.push("--right-only".to_string());
    }
    let log_rev = if range.parent { None } else { rev.as_deref() };
    log_args.extend(extra);
    if !range.paths.is_empty() {
        log_args.push("--".to_string());
        log_args.extend(range.paths.iter().cloned());
    }
    if out.json() {
        let run = wt.log_captured(log_rev, &log_args)?;
        return report_passthrough(out, "log", rev.as_deref(), &log_args, &run);
    }
    let st = wt.log(log_rev, &log_args)?;
    if !st.success() {
        process::exit(st.code().unwrap_or(1));
    }
    Ok(())
}

/// Shows the selected workspace's edge commits or its combined diff from the fork point.
fn cmd_commits(
    state: &GlobalState,
    cli: &Cli,
    out: &mut output::Stdio,
    settings: ClientSettings,
    diff: bool,
    args: &[String],
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    let meta = ws.project().metadata().read()?;
    let wt = ws.worktree()?;
    let (settings, extra) =
        take_passthrough_color(capture_settings(cli, settings, out), out.json(), args);
    let mut git_args = vec![git_color_arg(settings)];
    let (range, ahead) = required_edge_commits(ws, &meta)?;
    if !diff {
        git_args.extend(edge_log_args(ahead));
    }
    git_args.extend(extra);
    let command = if diff { "diff" } else { "log" };
    if out.json() {
        let run = if diff {
            wt.diff_captured(Some(&range), &git_args)?
        } else {
            wt.log_captured(None, &git_args)?
        };
        return report_passthrough(out, command, Some(&range), &git_args, &run);
    }
    let st = if diff {
        wt.diff(Some(&range), &git_args)?
    } else {
        wt.log(None, &git_args)?
    };
    if !st.success() {
        process::exit(st.code().unwrap_or(1));
    }
    Ok(())
}

fn resolve_start(
    ctx: &Context,
    state: &GlobalState,
    git_ref: Option<&str>,
    default_source: Option<&Workspace>,
) -> Result<StartPoint> {
    Ok(match git_ref {
        None => {
            let workspace = match default_source {
                Some(ws) => ws,
                None => ctx.origin()?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "no start ref given, and not inside a workspace\npass a ref to start from: a branch, a tag, or a SHA"
                    )
                })?,
            };
            StartPoint::Commit(workspace.worktree()?.resolve_ref("HEAD")?)
        }
        Some(r) if r.starts_with('@') => StartPoint::Commit(
            ctx.resolve_target(state, r, TargetScope::SameProject)?
                .worktree()?
                .resolve_ref("HEAD")?,
        ),
        Some(r) => ctx.scope.project().anchor_worktree()?.resolve_start(r)?,
    })
}

/// Selects an add from a ref or a clone of the current workspace and its fork point.
enum AddMode<'a> {
    Add {
        parent: Option<&'a str>,
        parent_of: Option<&'a str>,
        default_source: Option<&'a Workspace>,
    },
    Clone,
}

fn select_add_branch(
    workspace: &Workspace,
    anchor: &Worktree,
    start: &mut StartPoint,
    branch: Option<&str>,
    detach: bool,
    settings: ClientSettings,
    ask: impl FnOnce(ClientSettings, &str) -> Result<bool>,
) -> Result<Option<String>> {
    if detach || (matches!(start, StartPoint::Branch(_)) && branch.is_none()) {
        return Ok(None);
    }
    let name = workspace.derived_branch(branch)?;
    if !anchor.has_branch(&name) {
        return Ok(None);
    }
    let existing = anchor.resolve_start(&name)?;
    if start.sha() != existing.sha() {
        if !settings.interactive {
            bail!(
                "branch '{name}' already exists at a different commit\nrun with --interactive to choose whether to use it"
            );
        }
        if !ask(
            settings,
            &format!("Use existing branch '{name}' at a different commit? [y/N] "),
        )? {
            bail!("did not use existing branch '{name}'");
        }
    }
    *start = existing;
    Ok(Some(name))
}

fn cmd_branch(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    args: &AddArgs,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let parent = ctx.scope.require_workspace()?;
    cmd_add(
        state,
        cli,
        hooks,
        out,
        args,
        &ctx,
        AddMode::Add {
            parent: Some(parent.name()),
            parent_of: None,
            default_source: Some(parent),
        },
    )
}

fn cmd_add(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    args: &AddArgs,
    ctx: &Context,
    mode: AddMode<'_>,
) -> Result<()> {
    let clone_source = matches!(mode, AddMode::Clone);
    let (parent, parent_of, default_source) = match mode {
        AddMode::Add {
            parent,
            parent_of,
            default_source,
        } => (parent, parent_of, default_source),
        AddMode::Clone => (None, None, None),
    };
    let AddArgs {
        name,
        git_ref,
        branch,
        detach,
        staged,
        unstaged,
        untracked,
    } = args;
    let (branch, detach, staged, unstaged, untracked) =
        (branch.as_deref(), *detach, *staged, *unstaged, *untracked);

    let project = ctx.scope.project();

    validate_name(name)?;

    let new_ws = Workspace::new(project.clone(), name.to_string());
    // This check runs twice: once before the pre hooks, so they never fire for a name that is
    // already taken, and again under the lock, because these reads take no lock.
    if new_ws.path().exists() {
        bail!("workspace already exists: {}", name);
    }

    // For `--parent-of`, put the new workspace between the child and its former parent. The new
    // workspace takes that former parent, and the child anchors onto the new workspace later. See
    // `plan_insert_parent`, which runs once the new workspace exists.
    let source = if clone_source {
        Some(ctx.scope.require_workspace()?)
    } else {
        None
    };
    let source_edge = if let Some(source) = &source {
        source.parent_edge(&project.metadata().read()?)
    } else {
        None
    };
    let (parent_ws, reparent_child, former_parent_edge) = match parent_of {
        Some(child) => {
            let child = ctx.resolve_target(state, child, TargetScope::SameProject)?;
            let meta = project.metadata().read()?;
            let former_parent_edge = child.parent_edge(&meta);
            let former_parent = child.parent_workspace(&meta);
            (former_parent, Some(child), former_parent_edge)
        }
        None => {
            let parent_ws = match source_edge
                .as_ref()
                .map(|edge| edge.name.as_str())
                .or(parent)
            {
                Some(p) => Some(ctx.resolve_target(state, p, TargetScope::SameProject)?),
                None => None,
            };
            (parent_ws, None, None)
        }
    };

    if (staged || unstaged || untracked) && parent_ws.is_none() && source.is_none() {
        bail!("working-tree flags require a source workspace");
    }

    let default_source = if reparent_child.is_some() {
        parent_ws.as_ref()
    } else {
        source.or(default_source)
    };
    let mut start = resolve_start(ctx, state, git_ref.as_deref(), default_source)?;

    let anchor = project.anchor_worktree()?;
    let settings = cli.settings(io::stdout().is_terminal(), io::stderr().is_terminal());
    let existing_branch = select_add_branch(
        &new_ws, &anchor, &mut start, branch, detach, settings, confirm,
    )?;

    if let Some(edge) = &source_edge
        && !anchor.is_ancestor(&edge.base, &start)?
    {
        bail!("clone start point is before the source fork point");
    }

    // Both phases run the same fields, so they are built here, from the tree as it stands before
    // the change: the planned path of the new workspace, and the parent each edge moves from.
    let mut add_fields = workspace_fields(&new_ws);
    if let Some(parent_ws) = &parent_ws {
        add_fields = add_fields.parent(parent_ws.name());
    }
    let reparent_fields = reparent_child.as_ref().map(|child| {
        let mut fields = workspace_fields(child).parent(new_ws.name());
        if let Some(former_parent_edge) = &former_parent_edge {
            fields = fields.previous(former_parent_edge.name.clone());
        }
        fields
    });
    let mut pending = vec![(HookKind::WorkspaceAdd, add_fields)];
    if let Some(fields) = reparent_fields {
        pending.push((HookKind::WorkspaceReparent, fields));
    }
    let mut report = results::WorkspaceCreationResult {
        project: project.name(),
        workspace: new_ws.name(),
        path: new_ws.path().display().to_string(),
        branch: None,
        parent: None,
        reparented: Vec::new(),
        worktree_created: false,
        metadata_updated: false,
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        progress.pre(hooks, &pending, &mut report.hooks)?;
        let lock = project.lock(&lock_holder(&ctx.scope, &cli.command))?;

        // `former_parent_edge` and `parent_ws` were read before the lock, and `plan_insert_parent`
        // below feeds `former_parent_edge` into the new metadata. Re-read here and bail if the child's
        // edge moved, or its former parent is gone, since the plan captured above is now stale.
        if let Some(source) = &source
            && source.parent_edge(&project.metadata().read()?) != source_edge
        {
            bail!("source workspace changed since the clone was planned\nrun it again");
        }
        if let Some(child) = &reparent_child {
            let meta = project.metadata().read()?;
            let parent_gone = parent_ws
                .as_ref()
                .is_some_and(|ws| Workspace::get(project, ws.name()).is_none());
            if child.parent_edge(&meta) != former_parent_edge || parent_gone {
                bail!("workspace changed since the add was planned\nrun it again");
            }
        }

        if let Some(name) = &existing_branch
            && (!anchor.has_branch(name) || anchor.resolve_start(name)?.sha() != start.sha())
        {
            bail!("branch '{name}' changed since the add was planned\nrun it again");
        }

        // Resolve the parent edge before anything lands on disk, so a failure here cannot leave half a
        // workspace behind. For `--parent-of`, `plan_insert_parent` plans the edge after creation
        // instead, because `start` is the tip of the former parent and cannot fail there.
        let parent_edge = if reparent_child.is_some() {
            None
        } else {
            match &parent_ws {
                Some(_) if source.is_some() => source_edge.clone(),
                Some(parent_ws) => match parent_ws.edge_for_child(&start) {
                    Ok(edge) => Some(edge),
                    Err(Error::NoCommonAncestor { .. }) => bail!(
                        "start point '{start}' shares no history with parent workspace '{}'",
                        parent_ws.name()
                    ),
                    Err(error) => return Err(error.into()),
                },
                None => None,
            }
        };

        if new_ws.path().exists() {
            bail!("workspace already exists: {}", name);
        }

        let creation = if detach {
            new_ws.checkout_detached(&lock, &anchor, &start)
        } else if let Some(existing) = &existing_branch {
            new_ws.checkout_branch(&lock, &anchor, existing)
        } else {
            match &start {
                StartPoint::Branch(existing) if branch.is_none() => {
                    new_ws.checkout_branch(&lock, &anchor, existing.name())
                }
                StartPoint::RemoteBranch(remote) => {
                    new_ws.create_tracking_branch(&lock, &anchor, branch, remote.name())
                }
                _ => new_ws.create_branch(&lock, &anchor, branch, &start),
            }
        };
        let worktree = new_ws.worktree();
        let actual_branch = worktree.as_ref().ok().and_then(Worktree::get_branch);
        if creation.is_ok() || worktree.is_ok() {
            report.worktree_created = true;
            report.branch = actual_branch.clone();
            progress.applied();
        }
        creation?;
        worktree?;

        // The edge of the child onto the new workspace is a new branch base off the current tip of the
        // child, not the old base into its former parent. The history of the new workspace can diverge
        // from the history of that former parent before it reaches the first anchor of the child.
        let (parent_edge, reparent_child_edge) = match &reparent_child {
            Some(child) => {
                let (new_ws_edge, child_edge) =
                    plan_insert_parent(child, former_parent_edge.as_ref(), &new_ws)?;
                (new_ws_edge, Some(child_edge))
            }
            None => (parent_edge, None),
        };

        if parent_edge.is_some() || actual_branch.is_some() || reparent_child.is_some() {
            project.metadata().update(&lock, |meta| {
                let ws_meta = meta
                    .workspaces
                    .entry(name.to_string())
                    .or_insert_with(WorkspaceMeta::default);
                if let Some(branch) = &actual_branch {
                    ws_meta.branch = Some(branch.clone());
                }
                if let Some(parent_edge) = &parent_edge {
                    ws_meta.parent = Some(parent_edge.clone());
                }
                if let (Some(child), Some(edge)) = (&reparent_child, &reparent_child_edge) {
                    meta.workspaces
                        .entry(child.name().to_string())
                        .or_default()
                        .parent = Some(edge.clone());
                }
                Ok(())
            })?;
            report.metadata_updated = true;
            report.parent = parent_edge.as_ref().map(|edge| edge.name.clone());
            if let (Some(child), Some(edge)) = (&reparent_child, &reparent_child_edge) {
                report.reparented.push(results::ParentChange {
                    workspace: child.name().to_string(),
                    parent: Some(edge.name.clone()),
                });
            }
        }

        if staged || unstaged || untracked {
            let from_ws = source
                .or(parent_ws.as_ref())
                .expect("checked working-tree source");
            let new_wt = new_ws.worktree()?;
            from_ws
                .worktree()?
                .merge_working_tree(&lock, &new_wt, staged, unstaged, untracked)?;
            if staged || unstaged {
                new_wt.unstage_all(&lock)?;
            }
        }

        drop(lock);
        progress.post(hooks, &pending, &mut report.hooks)?;
        Ok(())
    })();
    out.operation_result(progress.finish(report, outcome))
}

#[allow(clippy::too_many_arguments)]
fn cmd_remove<R: io::Write, D: io::Write, M: io::Write>(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Channel<R, D, M>,
    target: &str,
    keep_branch: bool,
    force: bool,
) -> Result<()> {
    let target_ws = resolve_workspace(state, cli, target)?;
    let scope = Scope::Workspace(target_ws.clone());
    let result = remove_workspace(
        &target_ws,
        RemovalOptions {
            force,
            delete_branch: !keep_branch,
            lock_label: &lock_holder(&scope, &cli.command),
        },
        hooks,
        |target| {
            if !settings.interactive {
                return Ok(true);
            }
            confirm(settings, &format!("remove {}? [y/N] ", target.full_name()))
        },
        |warning| out.diagnostic(&format!("git branch delete failed: {}", warning.error)),
    );
    let result = match result {
        Ok(RemovalOutcome::Removed(report)) => Ok(report),
        Ok(RemovalOutcome::Declined) => {
            report_declined(
                false,
                &format!("{} was not removed", target_ws.full_name()),
                out,
            );
            return Ok(());
        }
        Err(RemovalError::Confirmation(error)) => return Err(error),
        Err(RemovalError::Operation(error)) => Err(error),
    };
    out.operation_result(result)
}

fn cmd_rename(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    target: &str,
    new_name: &str,
) -> Result<()> {
    let ws = resolve_workspace(state, cli, target)?;
    let holder = lock_holder(&Scope::Workspace(ws.clone()), &cli.command);
    let result = ws.rename(new_name, hooks, &holder, |report| {
        out.note(&format!(
            "renamed to {}/{}",
            report.project, report.workspace
        ));
    });
    out.operation_result(result)
}

/// The hook fields a repair pass earns, as one `workspace_remove` field set per pruned entry and
/// one `workspace_reparent` field set per child the plan moves.
///
/// Both phases run the same fields, so each pass builds them from `meta` as it stands before the
/// change. A pruned entry has no worktree left to name a parent from, so it carries none.
fn repair_fields(
    project: &Project,
    plan: &RepairPlan,
    meta: &ProjectMeta,
) -> (Vec<Fields>, Vec<Fields>) {
    let removed = plan
        .pruned()
        .iter()
        .map(|name| workspace_fields(&Workspace::new(project.clone(), name.clone())))
        .collect();
    let reparented = plan
        .reparented()
        .map(|(child, parent)| {
            let child_ws = Workspace::new(project.clone(), child.to_string());
            let mut fields = workspace_fields(&child_ws);
            if let Some(parent) = parent {
                fields = fields.parent(parent);
            }
            if let Some(previous) = child_ws.parent_workspace(meta) {
                fields = fields.previous(previous.name());
            }
            fields
        })
        .collect();
    (removed, reparented)
}

fn repair_relink_fields(project: &Project, relinks: &[subspace::workspace::Relink]) -> Vec<Fields> {
    relinks
        .iter()
        .map(|relink| {
            let workspace = Workspace::new(project.clone(), relink.workspace.clone());
            workspace_fields(&workspace)
        })
        .collect()
}

fn cmd_repair(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    name: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let scope = match name {
        Some(name) => Scope::Project(registered_project(state, name)?),
        None => resolve_context(state, cli)?.scope,
    };
    let project = scope.project().clone();

    if dry_run {
        let meta = project.metadata().read()?;
        let (anchor, relinks, plan) = plan_repair_pass(&project, &meta, out)?;
        report_repair(&plan, &relinks, out, true, anchor.is_some());
        out.success(&results::repair_result(
            &project,
            &plan,
            &relinks,
            true,
            anchor.is_some(),
        ))?;
        return Ok(());
    }

    // The pre hooks run before the lock, and every one of them runs before the first change. This
    // pass reports nothing, because the locked pass reports the plan. The locked pass plans again,
    // because this read takes no lock, and bails if the plan it finds there differs from this one.
    let mut report = results::RepairResult::new(&project, false);
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        let (pre_removed, pre_reparented, pre_relinks) = {
            let meta = project.metadata().read()?;
            let (_, relinks, plan) = plan_repair_pass(&project, &meta, out)?;
            let (removed, reparented) = repair_fields(&project, &plan, &meta);
            let pending: Vec<_> = removed
                .iter()
                .cloned()
                .map(|fields| (HookKind::WorkspaceRemove, fields))
                .chain(
                    reparented
                        .iter()
                        .cloned()
                        .map(|fields| (HookKind::WorkspaceReparent, fields)),
                )
                .chain(
                    repair_relink_fields(&project, relinks.relinks())
                        .into_iter()
                        .map(|fields| (HookKind::WorkspaceRelink, fields)),
                )
                .collect();
            progress.pre(hooks, &pending, &mut report.hooks)?;
            (removed, reparented, relinks)
        };

        let lock = project.lock(&lock_holder(&scope, &cli.command))?;
        let meta = project.metadata().read()?;
        let (anchor, mut relinks, plan) = plan_repair_pass(&project, &meta, out)?;
        let (removed, reparented) = repair_fields(&project, &plan, &meta);
        if (removed.as_slice(), reparented.as_slice(), &relinks)
            != (
                pre_removed.as_slice(),
                pre_reparented.as_slice(),
                &pre_relinks,
            )
        {
            bail!("repair plan changed since the pre-hooks ran, run it again");
        }

        let links = if let Some(anchor) = &anchor {
            apply_relinks(&project, &mut relinks, anchor, &lock)
        } else {
            Ok(())
        };
        report.record_links(&relinks, anchor.is_some());
        if !report.relinked.is_empty() {
            progress.applied();
        }
        links?;

        if !plan.is_empty() {
            project.metadata().update(&lock, |meta| {
                plan.apply(meta);
                Ok(())
            })?;
            progress.applied();
        }
        report.record_metadata(&plan);
        report_repair(&plan, &relinks, out, false, anchor.is_some());

        drop(lock);

        let pending: Vec<_> = removed
            .into_iter()
            .map(|fields| (HookKind::WorkspaceRemove, fields))
            .chain(
                reparented
                    .into_iter()
                    .map(|fields| (HookKind::WorkspaceReparent, fields)),
            )
            .chain(
                repair_relink_fields(&project, relinks.relinks())
                    .into_iter()
                    .map(|fields| (HookKind::WorkspaceRelink, fields)),
            )
            .collect();
        progress.post(hooks, &pending, &mut report.hooks)?;
        Ok(())
    })();
    out.operation_result(progress.finish(report, outcome))
}

/// Plans both halves of a repair pass, the worktree-link rebuilds and the metadata corrections,
/// against one metadata snapshot.
///
/// A project with no worktree that opens gets a notice on the terminal and an empty link plan,
/// because the link half needs a repository to read. The metadata half runs either way.
fn plan_repair_pass(
    project: &Project,
    meta: &ProjectMeta,
    out: &mut output::Stdio,
) -> Result<(Option<Worktree>, RelinkPlan, RepairPlan)> {
    let anchor = match project.anchor_worktree() {
        Ok(anchor) => Some(anchor),
        Err(e) => {
            out.note(&format!("cannot repair worktree links: {e}"));
            None
        }
    };
    let relinks = match &anchor {
        Some(anchor) => plan_relinks(project, meta, anchor)?,
        None => RelinkPlan::default(),
    };
    let plan = plan_repair(project, meta)?;
    Ok((anchor, relinks, plan))
}

/// Prints what a repair pass found and did. `links_checked` says whether the link half ran. A pass
/// that skipped it must not report that the links are good.
fn report_repair(
    plan: &RepairPlan,
    relinks: &RelinkPlan,
    out: &mut output::Stdio,
    dry_run: bool,
    links_checked: bool,
) {
    if plan.is_empty() && relinks.is_empty() {
        let line = if !links_checked {
            "nothing to repair in the metadata"
        } else if dry_run {
            "nothing to repair"
        } else {
            "nothing to repair (worktree links checked)"
        };
        out.note(line);
        return;
    }
    let verb = if dry_run { "will rebuild" } else { "rebuilt" };
    for relink in relinks.relinks() {
        out.note(&format!(
            "{verb} worktree link: {} (branch {})",
            relink.workspace, relink.branch
        ));
    }
    for (name, why) in relinks.unrepairable() {
        let reason = results::unrepairable_link(name, why).message;
        out.note(&format!("cannot rebuild worktree link: {name} ({reason})"));
    }
    let verb = if dry_run { "will prune" } else { "pruned" };
    for name in plan.pruned() {
        out.note(&format!("{verb} dead workspace metadata: {name}"));
    }
    let verb = if dry_run {
        "will reparent"
    } else {
        "reparented"
    };
    for (child, parent) in plan.reparented() {
        out.note(&format!(
            "{verb} {child} onto {}",
            parent.unwrap_or("<root>")
        ));
    }
    if let Some(name) = plan.stale_default() {
        let verb = if dry_run { "will clear" } else { "cleared" };
        out.note(&format!("{verb} stale default: {name}"));
    }
}

/// Refuses to replace recovery state from an unfinished integration.
fn require_no_integration(meta: &ProjectMeta, workspace: &Workspace) -> Result<()> {
    if let Some(integration) = meta
        .workspaces
        .get(workspace.name())
        .and_then(|entry| entry.integration.as_ref())
    {
        let operation = recovery_operation(integration)?;
        bail!(
            "unfinished {operation} for workspace {}; use {operation} --continue or --abort",
            workspace.name()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_merge(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Stdio,
    source: &str,
    squash: Option<SquashMode>,
    all: bool,
    staged: bool,
    unstaged: bool,
    untracked: bool,
    remove: bool,
    delete_branch: bool,
) -> Result<()> {
    if matches!(squash.as_ref(), Some(SquashMode::Edit)) && !settings.interactive {
        bail!("--squash requires -m in noninteractive mode");
    }
    cmd_merge_in_context(
        state,
        cli,
        hooks,
        settings,
        out,
        resolve_context(state, cli)?,
        source,
        squash,
        all,
        staged,
        unstaged,
        untracked,
        remove,
        delete_branch,
    )
}

#[allow(clippy::too_many_arguments)]
fn cmd_merge_in_context<R: Write, D: Write, M: Write>(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Channel<R, D, M>,
    ctx: Context,
    source: &str,
    squash: Option<SquashMode>,
    all: bool,
    staged: bool,
    unstaged: bool,
    untracked: bool,
    remove: bool,
    delete_branch: bool,
) -> Result<()> {
    let dest_ws = ctx.scope.require_workspace()?;
    let source_ws = ctx.resolve_target(state, source, TargetScope::SameProject)?;
    let project = ctx.scope.project();
    let lock = project.lock(&lock_holder(&ctx.scope, &cli.command))?;

    let dest_wt = dest_ws.worktree()?;

    if source_ws.path() == dest_ws.path() {
        bail!("source and base resolve to the same workspace");
    }

    let meta = project.metadata().read()?;
    require_no_integration(&meta, dest_ws)?;
    let original_base = dest_ws.parent_edge(&meta);
    require_merge_chains_current(dest_ws, &source_ws, &meta)?;

    let base_head = dest_wt.head()?;
    let source_wt = source_ws.worktree()?;
    let source_head = source_wt.head()?;
    let source_status = source_wt.status()?;
    let staged_dirty = !source_status.index.is_empty();
    let unstaged_dirty = source_status
        .worktree
        .iter()
        .any(|(_, kind)| *kind != GitFileStatus::Untracked);
    let untracked_dirty = source_status
        .worktree
        .iter()
        .any(|(_, kind)| *kind == GitFileStatus::Untracked);
    if remove
        && ((staged_dirty && !staged)
            || (unstaged_dirty && !unstaged)
            || (untracked_dirty && !untracked))
    {
        bail!("--remove requires flags for every uncommitted source change");
    }
    if squash.is_none() && (staged || unstaged) && !dest_wt.status()?.index.is_empty() {
        bail!("working-tree merge requires an unstaged destination index");
    }

    let (commits, _, _) = merge_commits(
        &dest_wt,
        &base_head,
        &source_head,
        source_ws.parent_edge(&meta).as_ref(),
        all,
    )?;

    let no_changes =
        !(staged && staged_dirty || unstaged && unstaged_dirty || untracked && untracked_dirty);
    let mut report = results::MergeResult {
        project: project.name(),
        workspace: dest_ws.name(),
        source: source_ws.name(),
        squash: squash.is_some(),
        staged,
        unstaged,
        untracked,
        commits: Vec::new(),
        removed: None,
        merged: false,
        head: None,
        hooks: HookReports::default(),
    };
    if commits.is_empty() && no_changes {
        out.note("nothing to merge");
        return out.success(&report);
    }

    if settings.interactive {
        if settings.verbosity != Verbosity::Quiet {
            let log_args = ["-1".to_string(), git_color_arg(settings)];
            for commit in &commits {
                if out.json() {
                    let run = dest_wt.log_captured(Some(&commit.sha()), &log_args)?;
                    for line in run.stdout.lines() {
                        out.diagnostic(line);
                    }
                } else {
                    dest_wt.log(Some(&commit.sha()), &log_args)?;
                }
            }
        }
        if report_declined(
            confirm(
                settings,
                &format!(
                    "merge {} into {}? [y/N] ",
                    source_ws.full_name(),
                    dest_ws.full_name()
                ),
            )?,
            "the merge was declined",
            out,
        ) {
            return Ok(());
        }
    }

    let mut progress = MutationProgress::default();
    let mut recovery_saved = false;
    let outcome: Result<()> = (|| {
        let destination_stash = if squash.is_some() {
            dest_wt.stash_destination(&lock)?
        } else {
            None
        };
        if destination_stash.is_some() {
            progress.observed();
        }
        project.metadata().update(&lock, |metadata| {
            metadata
                .workspaces
                .entry(dest_ws.name().to_string())
                .or_default()
                .integration = Some(IntegrationState {
                original_base,
                target: squash.as_ref().map(|_| ParentEdge {
                    name: dest_ws.name().to_string(),
                    base: base_head.commit(),
                }),
                mode: destination_stash
                    .as_ref()
                    .map_or_else(|| "merge".to_string(), |sha| format!("merge:stash:{sha}")),
                squash: squash.clone(),
            });
            Ok(())
        })?;
        recovery_saved = true;

        match squash.as_ref() {
            None => {
                if !commits.is_empty() {
                    let pick = if out.json() {
                        dest_wt
                            .cherry_pick_commits_captured(&lock, &commits)
                            .map_err(anyhow::Error::from)
                            .and_then(|run| {
                                for line in run.stdout.lines() {
                                    out.note(line);
                                }
                                if !run.status.success() {
                                    bail!("git exited with status {}", exit_code(&run.status));
                                }
                                Ok(())
                            })
                    } else {
                        dest_wt
                            .cherry_pick_commits(&lock, &commits, settings)
                            .map_err(anyhow::Error::from)
                    };
                    if let Err(error) = pick {
                        if let Ok(head) = dest_wt.head()
                            && let Ok(applied) = dest_wt.list_revisions(&base_head, &head)
                        {
                            report
                                .commits
                                .extend(commits.iter().take(applied.len()).cloned());
                        }
                        if dest_wt.operation_in_progress().is_none() {
                            clear_integration(project, &lock, dest_ws.name())?;
                            recovery_saved = false;
                        }
                        return Err(error);
                    }
                    report.commits.clone_from(&commits);
                    progress.applied();
                }
                clear_integration(project, &lock, dest_ws.name())?;
                recovery_saved = false;
                if staged || unstaged || untracked {
                    source_wt.merge_working_tree(&lock, &dest_wt, staged, unstaged, untracked)?;
                    if staged || unstaged {
                        dest_wt.unstage_all(&lock)?;
                    }
                }
            }
            Some(message) => {
                if !commits.is_empty() {
                    let run = dest_wt.stage_commits_captured(&lock, &commits)?;
                    for line in run.stdout.lines() {
                        out.note(line);
                    }
                    if !run.status.success() {
                        bail!("git exited with status {}", exit_code(&run.status));
                    }
                }
                if staged || unstaged || untracked {
                    source_wt.merge_working_tree(&lock, &dest_wt, staged, unstaged, untracked)?;
                    let run = dest_wt.stage_all_captured(&lock)?;
                    if !run.status.success() {
                        bail!("git exited with status {}", exit_code(&run.status));
                    }
                }
                if dest_wt.status()?.index.is_empty() && commits.is_empty() {
                    let restored = destination_stash
                        .as_ref()
                        .map(|sha| restore_destination_changes(&dest_wt, &lock, sha))
                        .transpose();
                    clear_integration(project, &lock, dest_ws.name())?;
                    restored?;
                    out.note("nothing to merge");
                    return Ok(());
                }
                let status = match message {
                    SquashMode::Edit => dest_wt.edit_commit(&lock)?,
                    SquashMode::Message(message) => {
                        let run = dest_wt.create_commit_captured(&lock, message)?;
                        for line in run.stdout.lines() {
                            out.note(line);
                        }
                        run.status
                    }
                };
                if !status.success() {
                    bail!("git exited with status {}", exit_code(&status));
                }
            }
        }

        report.commits = commits;
        report.merged = true;
        progress.applied();

        let restored = destination_stash
            .as_ref()
            .map(|sha| restore_destination_changes(&dest_wt, &lock, sha))
            .transpose();
        if recovery_saved {
            clear_integration(project, &lock, dest_ws.name())?;
            recovery_saved = false;
        }
        restored?;

        let should_remove = if remove && settings.interactive {
            confirm(
                settings,
                &format!("remove {}? [y/N] ", source_ws.full_name()),
            )?
        } else {
            remove
        };
        let pending_hooks = if should_remove {
            // The removal is decided after the merge, so the pre hooks run here, before the removal
            // and after the merge, rather than before the lock.
            let meta = project.metadata().read()?;
            let plan = plan_reparents(std::slice::from_ref(&source_ws), &meta)?;
            let pending = removal_hooks(&source_ws, &meta, &plan);
            progress.pre(hooks, &pending, &mut report.hooks)?;
            if staged || unstaged || untracked {
                source_wt.discard_working_tree(&lock, staged, unstaged, untracked)?;
            }
            remove_merged_source(
                &lock,
                project,
                &source_ws,
                delete_branch,
                plan,
                &mut report.removed,
                out,
            )?;
            pending
        } else {
            Vec::new()
        };

        drop(lock);
        progress.post(hooks, &pending_hooks, &mut report.hooks)?;
        Ok(())
    })();
    if outcome.is_err() {
        if let Ok(head) = dest_wt.head() {
            if head.sha() != base_head.sha() {
                progress.observed();
            }
            report.head = Some(head.sha());
        }
        if recovery_saved || dest_wt.operation_in_progress().is_some() {
            progress.observed();
        }
    }
    out.operation_result(progress.finish(report, outcome))
}

/// Removes the merged source workspace and returns its machine record.
fn remove_merged_source<R: io::Write, D: io::Write, M: io::Write>(
    lock: &ProjectLock,
    project: &Project,
    source_ws: &Workspace,
    delete_branch: bool,
    plan: ReparentPlan,
    removed: &mut Option<results::MergeSourceRemoval>,
    out: &mut output::Channel<R, D, M>,
) -> Result<()> {
    if project.metadata().read()?.default.as_deref() == Some(source_ws.name()) {
        return Err(Error::IsDefaultWorkspace.into());
    }
    let wt = source_ws.worktree()?;
    let branch = wt.get_branch();
    let path = source_ws.path().display().to_string();
    wt.remove_worktree(lock, false)?;
    let record = removed.insert(results::MergeSourceRemoval {
        workspace: source_ws.name().to_string(),
        path,
        branch,
        deleted_branch: None,
        reparented: Vec::new(),
    });
    project.metadata().update(lock, |meta| {
        if meta.default.as_deref() == Some(source_ws.name()) {
            return Err(Error::IsDefaultWorkspace);
        }
        plan.apply(meta);
        meta.workspaces.remove(source_ws.name());
        Ok(())
    })?;
    record.reparented.extend(
        plan.reparented()
            .map(|(child, parent)| results::ParentChange {
                workspace: child.to_string(),
                parent: parent.map(str::to_string),
            }),
    );
    let source_state = source_ws.state_path();
    if source_state.exists() {
        std::fs::remove_dir_all(&source_state)?;
    }
    if delete_branch && let Some(branch_name) = record.branch.clone() {
        match project.delete_branch(lock, &branch_name) {
            Ok(()) => record.deleted_branch = Some(branch_name),
            Err(e) => out.diagnostic(&format!("git branch delete failed: {}", e)),
        }
    }
    Ok(())
}

/// Prompts on stderr and reads a yes or no answer from stdin. Returns `false` when the run is not
/// interactive.
fn confirm(settings: ClientSettings, prompt: &str) -> Result<bool> {
    if !settings.interactive {
        return Ok(false);
    }
    eprint!("{prompt}");
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn complete_rebase_recovery(
    worktree: &Worktree,
    lock: &ProjectLock,
    continue_rebase: bool,
    force: bool,
) -> Result<&'static str> {
    if force && !continue_rebase && worktree.operation_in_progress().is_none() {
        return Ok("aborted");
    }
    let args = if continue_rebase {
        ["--continue"]
    } else {
        ["--abort"]
    };
    let result = worktree.rebase_captured(lock, &args)?;
    if !result.status.success() {
        bail!(
            "git rebase failed with status {}",
            exit_code(&result.status)
        );
    }
    if worktree.operation_in_progress().is_some() {
        bail!("git rebase did not complete");
    }
    Ok(if continue_rebase {
        "reanchored"
    } else {
        "aborted"
    })
}

fn complete_merge_recovery(
    worktree: &Worktree,
    lock: &ProjectLock,
    squash: Option<&SquashMode>,
    starting_head: Option<&Sha>,
    continue_merge: bool,
    force: bool,
) -> Result<&'static str> {
    let in_progress = worktree.operation_in_progress().is_some();
    if force && !continue_merge && !in_progress {
        return Ok("aborted");
    }
    let result = match (squash, continue_merge, in_progress) {
        (Some(_), true, true) | (Some(_), false, true) | (None, _, _) => worktree
            .cherry_pick_captured(
                lock,
                &[if continue_merge {
                    "--continue"
                } else {
                    "--abort"
                }],
            )?,
        (Some(_), true, false) => worktree.soft_reset_captured(
            lock,
            starting_head.ok_or_else(|| anyhow::anyhow!("squash merge has no starting commit"))?,
        )?,
        (Some(_), false, false) => worktree.reset_merge_captured(lock)?,
    };
    if !result.status.success() {
        bail!("git merge failed with status {}", exit_code(&result.status));
    }
    if worktree.operation_in_progress().is_some() {
        bail!("git merge did not complete");
    }
    if let (Some(message), true) = (squash, continue_merge) {
        let starting_head =
            starting_head.ok_or_else(|| anyhow::anyhow!("squash merge has no starting commit"))?;
        if in_progress {
            let run = worktree.soft_reset_captured(lock, starting_head)?;
            if !run.status.success() {
                bail!("git reset failed with status {}", exit_code(&run.status));
            }
        }
        let status = match message {
            SquashMode::Edit => worktree.edit_commit(lock)?,
            SquashMode::Message(message) => worktree.create_commit_captured(lock, message)?.status,
        };
        if !status.success() {
            bail!("git commit failed with status {}", exit_code(&status));
        }
    }
    Ok(if continue_merge {
        "continued"
    } else {
        "aborted"
    })
}

fn restore_destination_changes(worktree: &Worktree, lock: &ProjectLock, sha: &str) -> Result<()> {
    let result = worktree.apply_destination_stash(lock, sha)?;
    if !result.status.success() {
        worktree.unstage_all(lock)?;
        bail!("could not restore destination changes; saved stash: {sha}");
    }
    worktree.unstage_all(lock)?;
    worktree.drop_destination_stash(lock, sha)?;
    Ok(())
}

fn finish_integration_recovery<'a>(
    project: &'a Project,
    workspace: &'a Workspace,
    worktree: &Worktree,
    lock: &ProjectLock,
    integration: &IntegrationState,
    continue_integration: bool,
    force: bool,
) -> OperationResult<results::IntegrationRecoveryResult<'a>, anyhow::Error> {
    let operation = recovery_operation(integration)?;
    let previous_head = worktree.head().ok().map(|head| head.sha());
    let previous_operation = worktree.operation_in_progress();
    let mut report = results::IntegrationRecoveryResult {
        project: project.name(),
        workspace: workspace.name(),
        operation,
        outcome: "not_completed",
        head: None,
        metadata_cleared: false,
        reparented: None,
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        let stash = integration.mode.strip_prefix("merge:stash:");
        let (outcome, parent) = if integration.mode == "merge" || stash.is_some() {
            (
                complete_merge_recovery(
                    worktree,
                    lock,
                    integration.squash.as_ref(),
                    integration.target.as_ref().map(|edge| &edge.base),
                    continue_integration,
                    force,
                )?,
                None,
            )
        } else {
            let (_interactive, _all) = integration
                .mode
                .strip_prefix("rebase:interactive=")
                .and_then(|mode| mode.split_once(",all="))
                .map(|(interactive, all)| (interactive == "true", all == "true"))
                .ok_or_else(|| anyhow::anyhow!("invalid stored rebase mode"))?;
            let target = integration
                .target
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("stored rebase has no target"))?;
            (
                complete_rebase_recovery(worktree, lock, continue_integration, force)?,
                if continue_integration {
                    Some(Some(target.clone()))
                } else {
                    Some(integration.original_base.clone())
                },
            )
        };
        report.outcome = outcome;
        progress.applied();
        let restored = stash
            .map(|sha| restore_destination_changes(worktree, lock, sha))
            .transpose();
        let edge_moved = continue_integration
            && parent
                .as_ref()
                .is_some_and(|edge| edge != &integration.original_base);
        project.metadata().update(lock, |metadata| {
            if let Some(parent) = &parent {
                metadata
                    .workspaces
                    .entry(workspace.name().to_string())
                    .or_default()
                    .parent = parent.clone();
            }
            remove_integration(metadata, workspace.name());
            Ok(())
        })?;
        if edge_moved {
            report.reparented = Some(results::ParentChange {
                workspace: workspace.name().to_string(),
                parent: parent.flatten().map(|edge| edge.name),
            });
        }
        report.metadata_cleared = true;
        restored?;
        report.head = Some(worktree.head()?.sha());
        Ok(())
    })();
    if outcome.is_err() {
        report.head = worktree.head().ok().map(|head| head.sha());
        if report.head != previous_head || worktree.operation_in_progress() != previous_operation {
            progress.observed();
        }
    }
    progress.finish(report, outcome)
}

fn clear_integration(project: &Project, lock: &ProjectLock, workspace: &str) -> Result<()> {
    project.metadata().update(lock, |metadata| {
        remove_integration(metadata, workspace);
        Ok(())
    })?;
    Ok(())
}

fn remove_integration(metadata: &mut ProjectMeta, workspace: &str) {
    if let Some(entry) = metadata.workspaces.get_mut(workspace) {
        entry.integration = None;
    }
}

fn recovery_operation(integration: &IntegrationState) -> Result<&'static str> {
    match integration.mode.as_str() {
        "merge" => Ok("merge"),
        mode if mode.starts_with("merge:stash:") => Ok("merge"),
        mode if mode.starts_with("rebase:") => Ok("rebase"),
        _ => bail!("invalid stored integration mode"),
    }
}

fn require_recovery_operation(
    integration: &IntegrationState,
    expected_operation: &str,
) -> Result<()> {
    let actual_operation = recovery_operation(integration)?;
    if actual_operation != expected_operation {
        bail!(
            "stopped operation is a {actual_operation}; use {actual_operation} --continue or --abort"
        );
    }
    Ok(())
}

fn cmd_integration_recovery(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    expected_operation: &str,
    continue_integration: bool,
    force: bool,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    let project = ctx.scope.project();
    let lock = project.lock(&lock_holder(&ctx.scope, &cli.command))?;
    let wt = ws.worktree()?;
    let meta = project.metadata().read()?;
    let integration = meta
        .workspaces
        .get(ws.name())
        .and_then(|entry| entry.integration.clone());
    let result = if let Some(integration) = &integration {
        require_recovery_operation(integration, expected_operation)?;
        finish_integration_recovery(
            project,
            ws,
            &wt,
            &lock,
            integration,
            continue_integration,
            force,
        )
    } else if force && !continue_integration && wt.operation_in_progress().is_none() {
        Ok(results::IntegrationRecoveryResult {
            project: project.name(),
            workspace: ws.name(),
            operation: expected_operation,
            outcome: "aborted",
            head: Some(wt.head()?.sha()),
            metadata_cleared: false,
            reparented: None,
            hooks: HookReports::default(),
        })
    } else {
        bail!(
            "no stopped {expected_operation} for workspace {}",
            ws.name()
        );
    };
    drop(lock);
    let result = result.and_then(|mut report| {
        let Some(change) = &report.reparented else {
            return Ok(report);
        };
        let previous = integration
            .as_ref()
            .and_then(|state| state.original_base.as_ref());
        let pending = [reparent_hook(ws, change.parent.as_deref(), previous)];
        let mut progress = MutationProgress::default();
        progress.applied();
        let outcome = progress.post(hooks, &pending, &mut report.hooks);
        progress.finish(report, outcome.map_err(anyhow::Error::from))
    });
    out.operation_result(result)
}

fn reparent_hook(
    workspace: &Workspace,
    parent: Option<&str>,
    previous: Option<&ParentEdge>,
) -> (HookKind, Fields) {
    let mut fields = workspace_fields(workspace);
    if let Some(parent) = parent {
        fields = fields.parent(parent);
    }
    if let Some(edge) = previous {
        fields = fields.previous(edge.name.clone());
    }
    (HookKind::WorkspaceReparent, fields)
}

#[allow(clippy::too_many_arguments)]
fn cmd_rebase(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Stdio,
    base: Option<&str>,
    interactive: bool,
    autosquash: bool,
    all: bool,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let ws = ctx.scope.require_workspace()?;
    let project = ctx.scope.project();
    let lock = project.lock(&lock_holder(&ctx.scope, &cli.command))?;

    let wt = ws.worktree()?;

    let meta = project.metadata().read()?;
    require_no_integration(&meta, ws)?;
    let former_parent = ws.parent_workspace(&meta);
    let onto_ws = match base {
        Some(target) => ctx.resolve_target(state, target, TargetScope::SameProject)?,
        None => match &former_parent {
            Some(pw) => pw.clone(),
            None => bail!("no base specified and workspace has no parent"),
        },
    };
    let former_edge = ws.parent_edge(&meta);

    let onto_head = onto_ws.worktree()?.head()?;
    let head = wt.head()?;
    let mode = RebaseMode {
        interactive,
        autosquash,
        all,
    };
    let plan = ws.plan_rebase(&wt, &meta, &onto_ws, &onto_head, &head, mode)?;
    let new_edge = ParentEdge {
        name: onto_ws.name().to_string(),
        base: onto_head.commit(),
    };
    // The replay needs the base tip, which needs the lock, so the pre hook runs here rather than
    // before the lock. It runs only when the edge would move, and the post hook runs only when it
    // did.
    let moves_edge = former_edge.as_ref() != Some(&new_edge);
    let pending = [reparent_hook(
        ws,
        Some(onto_ws.name()),
        former_edge.as_ref(),
    )];
    let mut report = results::RebaseResult {
        project: project.name(),
        workspace: ws.name(),
        base: onto_ws.name(),
        base_head: onto_head.sha(),
        previous_head: head.sha(),
        all,
        outcome: "not_applied",
        head: None,
        hooks: HookReports::default(),
    };
    let mut progress = MutationProgress::default();
    let outcome: Result<()> = (|| {
        if moves_edge {
            progress.pre(hooks, &pending, &mut report.hooks)?;
        }
        project.metadata().update(&lock, |metadata| {
            metadata
                .workspaces
                .entry(ws.name().to_string())
                .or_default()
                .integration = Some(IntegrationState {
                original_base: former_edge.clone(),
                target: Some(new_edge.clone()),
                mode: format!("rebase:interactive={interactive},all={all},autosquash={autosquash}"),
                squash: None,
            });
            Ok(())
        })?;

        let result = if out.json() && !interactive {
            let mut sink = |line: &str| out.diagnostic(line);
            ws.rebase_onto(
                &lock,
                &onto_ws,
                &onto_head,
                &plan,
                RebaseIo {
                    interactive,
                    autosquash,
                    quiet: settings.quiet(),
                    on_output: Some(&mut sink),
                },
            )
        } else {
            ws.rebase_onto(
                &lock,
                &onto_ws,
                &onto_head,
                &plan,
                RebaseIo {
                    interactive,
                    autosquash,
                    quiet: settings.quiet(),
                    on_output: None,
                },
            )
        };
        let mid_rebase = matches!(&result, Ok(RebaseOutcome::StoppedMidRebase))
            || matches!(
                wt.operation_in_progress(),
                Some(InProgressOperation::Rebase { .. })
            );
        if mid_rebase {
            report.outcome = "stopped_mid_rebase";
            progress.observed();
            out.diagnostic("after resolving conflicts, run `subspace rebase --continue` (or `subspace rebase --abort`)");
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                if !matches!(
                    wt.operation_in_progress(),
                    Some(InProgressOperation::Rebase { .. })
                ) {
                    clear_integration(project, &lock, ws.name())?;
                }
                return Err(error.into());
            }
        };
        if outcome == RebaseOutcome::Reanchored {
            report.outcome = "reanchored";
            progress.applied();
            clear_integration(project, &lock, ws.name())?;
        }
        drop(lock);
        if outcome == RebaseOutcome::Reanchored && moves_edge {
            progress.post(hooks, &pending, &mut report.hooks)?;
        }
        Ok(())
    })();
    if outcome.is_err()
        && let Ok(actual_head) = wt.head()
    {
        let actual_head = actual_head.sha();
        if actual_head != report.previous_head {
            progress.observed();
        }
        report.head = Some(actual_head);
    }
    out.operation_result(progress.finish(report, outcome))
}

fn cmd_snapshot(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    settings: ClientSettings,
    out: &mut output::Stdio,
    action: Option<&SnapshotAction>,
) -> Result<()> {
    match action {
        None => cmd_snapshot_create(state, cli, settings, out, None),
        Some(SnapshotAction::Create { git_ref }) => {
            cmd_snapshot_create(state, cli, settings, out, git_ref.as_deref())
        }
        Some(SnapshotAction::List) => cmd_snapshot_list(state, cli, out),
        Some(SnapshotAction::Restore { file, name }) => {
            cmd_snapshot_restore(state, cli, hooks, out, file, name.as_deref())
        }
    }
}

fn cmd_snapshot_create(
    state: &GlobalState,
    cli: &Cli,
    settings: ClientSettings,
    out: &mut output::Stdio,
    git_ref: Option<&str>,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let workspace = ctx.scope.require_workspace()?;
    let worktree = workspace.worktree()?;
    // The scoped workspace resolves the ref, so `-w` and a relative ref agree on the commit that
    // the archive holds. A sigil names the HEAD of another workspace.
    let sha = resolve_snapshot_ref(state, &ctx, &worktree, git_ref)?;

    if !settings.quiet() {
        let status = worktree.status()?;
        let tracked_changes = !status.index.is_empty()
            || status
                .worktree
                .iter()
                .any(|(_, s)| *s != GitFileStatus::Untracked);
        if tracked_changes {
            out.warn("the snapshot holds the commit, so uncommitted changes stay behind");
        }
        if worktree.exports_ignore(&sha)? {
            out.warn("export-ignore is set, so the archive leaves files out");
        }
    }

    let result = snapshot::create(workspace, &sha)?;
    if out.json() {
        out.success(&result)?;
    } else {
        println!("{}", result.snapshot.path().display());
    }
    Ok(())
}

fn resolve_snapshot_ref(
    state: &GlobalState,
    ctx: &Context,
    worktree: &Worktree,
    git_ref: Option<&str>,
) -> Result<Sha> {
    Ok(match git_ref {
        Some(reference) if reference.starts_with('@') => ctx
            .resolve_target(state, reference, TargetScope::SameProject)?
            .worktree()?
            .resolve_ref("HEAD")?,
        reference => worktree.resolve_ref(reference.unwrap_or("HEAD"))?,
    })
}

fn resolve_snapshot_restore(
    project: &Project,
    file: &str,
    name: Option<&str>,
) -> Result<(String, Sha)> {
    let snapshot = snapshot::find(project, file)?;
    let commit = snapshot.commit(project)?;
    Ok((name.unwrap_or(snapshot.workspace()).to_string(), commit))
}

fn cmd_snapshot_list(state: &GlobalState, cli: &Cli, out: &mut output::Stdio) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let snapshots = snapshot::list(ctx.scope.project())?;

    if out.json() {
        out.success(&snapshots)?;
    } else {
        for record in &snapshots.0 {
            let name = record
                .snapshot
                .path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            println!("{name}  {}", record.bytes);
        }
    }
    Ok(())
}

fn cmd_snapshot_restore(
    state: &GlobalState,
    cli: &Cli,
    hooks: &HookRunner,
    out: &mut output::Stdio,
    file: &str,
    name: Option<&str>,
) -> Result<()> {
    let ctx = resolve_context(state, cli)?;
    let (name, commit) = resolve_snapshot_restore(ctx.scope.project(), file, name)?;
    let args = AddArgs {
        name,
        git_ref: Some(commit.sha()),
        branch: None,
        detach: false,
        staged: false,
        unstaged: false,
        untracked: false,
    };
    cmd_add(
        state,
        cli,
        hooks,
        out,
        &args,
        &ctx,
        AddMode::Add {
            parent: None,
            parent_of: None,
            default_source: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use serde_json::json;
    use subspace::{
        hook::{HookExecution, HookStatus},
        operation::{Failure, OperationError},
        workspace::{EdgeRelation, Unrepairable, WorkspaceInfo},
    };

    #[test]
    fn integration_machine_gate_covers_every_integration_command() {
        for argv in [
            vec!["subspace", "merge", "work"],
            vec!["subspace", "merge", "work", "--squash", "-m", "msg"],
            vec!["subspace", "merge", "work", "--remove", "--delete-branch"],
            vec!["subspace", "rebase"],
            vec!["subspace", "rebase", "root", "--all"],
            vec!["subspace", "snapshot"],
            vec!["subspace", "snapshot", "create"],
            vec!["subspace", "snapshot", "create", "HEAD~1"],
            vec!["subspace", "snapshot", "list"],
            vec!["subspace", "snapshot", "restore", "work.tar"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    /// An interactive rebase holds the terminal, so JSON mode refuses it.
    fn integration_machine_gate_rejects_a_terminal_command() {
        for argv in [
            vec!["subspace", "rebase", "-i"],
            vec!["subspace", "rebase", "root", "-i"],
        ] {
            let cli = Cli::parse_from(&argv);
            assert!(
                !json_supported(&cli.command),
                "{argv:?} must not have a machine result"
            );
            let (code, message) = json_rejection(&cli.command);
            assert_eq!(code, "unsupported");
            assert!(message.contains("holds the terminal"), "{message}");
        }
    }

    #[test]
    /// A rejected command writes one error document and exits with a nonzero status.
    fn integration_machine_a_terminal_command_gives_its_error_document() {
        let cli = Cli::parse_from(["subspace", "rebase", "-i"]);
        let (code, message) = json_rejection(&cli.command);
        let mut buffer = Vec::new();
        {
            let mut channel = output::Channel::new(
                Vec::new(),
                Vec::new(),
                &mut buffer,
                true,
                subspace::client::Verbosity::Normal,
            );
            channel.failure(code, message);
            assert_eq!(channel.finish(), 1);
        }
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8(buffer).unwrap().trim()).unwrap();
        assert_eq!(value["error"]["code"], "unsupported");
    }

    #[test]
    /// A declined merge prompt writes a `declined` failure document and exits with status 1.
    fn integration_machine_merge_reports_a_declined_prompt() {
        let mut buffer = Vec::new();
        {
            let mut channel = output::Channel::new(
                Vec::new(),
                Vec::new(),
                &mut buffer,
                true,
                subspace::client::Verbosity::Normal,
            );
            let stopped = report_declined(false, "the merge was declined", &mut channel);
            assert!(stopped);
            assert_eq!(channel.finish(), 1);
        }
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8(buffer).unwrap().trim()).unwrap();
        assert_eq!(value["error"]["code"], "declined");
        assert_eq!(value["error"]["message"], "the merge was declined");
    }

    #[test]
    fn integration_machine_merge_names_its_commits_and_keeps_removal_null() {
        let value = to_value(&results::MergeResult {
            project: "tide",
            workspace: "root",
            source: "work",
            squash: false,
            staged: false,
            unstaged: false,
            untracked: false,
            commits: vec![Sha::from_hex("0123456789012345678901234567890123456789").unwrap()],
            removed: None,
            merged: true,
            head: None,
            hooks: HookReports::default(),
        });
        assert_eq!(
            value,
            json!({
                "project": "tide",
                "workspace": "root",
                "source": "work",
                "squash": false,
                "staged": false,
                "unstaged": false,
                "untracked": false,
                "commits": ["0123456789012345678901234567890123456789"],
                "removed": null,
                "merged": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    /// A merge that removes its source reports the removal, its branches, the children it moved,
    /// and the session it killed.
    fn integration_machine_merge_reports_its_removal() {
        let value = to_value(&results::MergeResult {
            project: "tide",
            workspace: "root",
            source: "work",
            squash: true,
            staged: true,
            unstaged: true,
            untracked: true,
            commits: Vec::new(),
            removed: Some(results::MergeSourceRemoval {
                workspace: "work".to_string(),
                path: "/p/tide/work".to_string(),
                branch: Some("work".to_string()),
                deleted_branch: Some("work".to_string()),
                reparented: vec![results::ParentChange {
                    workspace: "child".to_string(),
                    parent: Some("root".to_string()),
                }],
            }),
            merged: true,
            head: None,
            hooks: HookReports::default(),
        });
        assert_eq!(value["removed"]["workspace"], "work");
        assert_eq!(value["removed"]["deleted_branch"], "work");
        assert_eq!(value["removed"]["reparented"][0]["parent"], "root");
    }

    #[test]
    fn integration_machine_recovery_names_its_operation_and_outcome() {
        assert_eq!(
            to_value(&results::IntegrationRecoveryResult {
                project: "tide",
                workspace: "work",
                operation: "merge",
                outcome: "continued",
                head: Some("a".repeat(40)),
                metadata_cleared: true,
                reparented: None,
                hooks: HookReports::default(),
            }),
            json!({
                "project": "tide",
                "workspace": "work",
                "operation": "merge",
                "outcome": "continued",
                "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "metadata_cleared": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    fn integration_machine_rebase_names_its_outcome() {
        let value = to_value(&results::RebaseResult {
            project: "tide",
            workspace: "work",
            base: "root",
            base_head: "a".repeat(40),
            previous_head: "b".repeat(40),
            all: false,
            outcome: "reanchored",
            head: None,
            hooks: HookReports::default(),
        });
        assert_eq!(
            value,
            json!({
                "project": "tide",
                "workspace": "work",
                "base": "root",
                "base_head": "a".repeat(40),
                "previous_head": "b".repeat(40),
                "all": false,
                "outcome": "reanchored",
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    /// A stopped replay is a result, not a failure, so it keeps the success shape.
    fn integration_machine_rebase_reports_a_stopped_replay() {
        let value = to_value(&results::RebaseResult {
            project: "tide",
            workspace: "work",
            base: "root",
            base_head: "a".repeat(40),
            previous_head: "b".repeat(40),
            all: true,
            outcome: "stopped_mid_rebase",
            head: None,
            hooks: HookReports::default(),
        });
        assert_eq!(value["outcome"], "stopped_mid_rebase");
        assert_eq!(value["all"], true);
    }

    #[test]
    /// Create and list share one snapshot shape.
    fn integration_machine_snapshot_names_its_archive() {
        let value = to_value(&results::SnapshotResult {
            snapshot: snapshot::Snapshot::open(Path::new(
                "/p/.subspace/snapshots/work-aaaaaaaaaaaa.tar.gz",
            ))
            .unwrap(),
            bytes: 42,
        });
        assert_eq!(
            value,
            json!({
                "workspace": "work",
                "sha": "aaaaaaaaaaaa",
                "path": "/p/.subspace/snapshots/work-aaaaaaaaaaaa.tar.gz",
                "bytes": 42,
            }),
        );
    }

    #[test]
    fn json_channel_usage_error_writes_a_json_document_in_json_mode() {
        let args: Vec<String> = ["subspace", "--json", "--unknown-flag"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(wants_json_usage_error(&args));
        let err = match Cli::try_parse_from(&args) {
            Ok(_) => panic!("expected a usage error"),
            Err(e) => e,
        };
        let mut channel = output::Channel::new(
            Vec::<u8>::new(),
            Vec::<u8>::new(),
            Vec::<u8>::new(),
            true,
            Verbosity::Normal,
        );
        let status = report_usage_error(&mut channel, &err);
        assert_ne!(status, 0);
        let machine = String::from_utf8(channel.into_machine()).unwrap();
        let value: serde_json::Value = serde_json::from_str(machine.trim()).unwrap();
        assert_eq!(value["error"]["code"], "usage");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--unknown-flag")
        );
    }

    #[test]
    fn json_channel_usage_error_stays_clap_text_in_text_mode() {
        let args: Vec<String> = ["subspace", "--unknown-flag"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!wants_json_usage_error(&args));
        let err = match Cli::try_parse_from(&args) {
            Ok(_) => panic!("expected a usage error"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert!(err.to_string().contains("--unknown-flag"));
    }

    #[test]
    fn json_channel_help_does_not_produce_an_error_document() {
        let args: Vec<String> = ["subspace", "--json", "--help"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = match Cli::try_parse_from(&args) {
            Ok(_) => panic!("expected clap to intercept --help"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn json_channel_flag_is_global_and_off_by_default() {
        assert!(!Cli::parse_from(["subspace", "current"]).json);
        assert!(Cli::parse_from(["subspace", "--json", "current"]).json);
        assert!(Cli::parse_from(["subspace", "current", "--json"]).json);
    }

    #[test]
    fn json_channel_gate_names_the_commands_with_a_machine_result() {
        assert!(json_supported(
            &Cli::parse_from(["subspace", "current"]).command
        ));
        assert!(!json_supported(
            &Cli::parse_from(["subspace", "rebase", "-i"]).command
        ));
    }

    #[test]
    fn json_channel_gate_covers_show_project_list_and_snapshot_list() {
        assert!(json_supported(
            &Cli::parse_from(["subspace", "show"]).command
        ));
        assert!(json_supported(
            &Cli::parse_from(["subspace", "project", "list"]).command
        ));
        assert!(json_supported(
            &Cli::parse_from(["subspace", "snapshot", "list"]).command
        ));
    }

    #[test]
    fn show_global_json_flag_is_accepted_in_the_old_local_placement() {
        let cli = Cli::parse_from(["subspace", "show", "--json"]);
        assert!(cli.json);
        assert!(matches!(cli.command, Cmd::Show));
    }

    #[test]
    fn show_global_json_flag_is_accepted_before_the_subcommand() {
        let cli = Cli::parse_from(["subspace", "--json", "show"]);
        assert!(cli.json);
        assert!(matches!(cli.command, Cmd::Show));
    }

    /// The old local placement still parses.
    /// Clap resolves `--json` here to the global flag now, not to a removed action-local one.
    #[test]
    fn project_list_and_snapshot_list_take_only_the_global_json_flag() {
        let old_placement = Cli::parse_from(["subspace", "project", "list", "--json"]);
        assert!(old_placement.json);
        assert!(matches!(
            old_placement.command,
            Cmd::Project {
                action: ProjectAction::List
            }
        ));
        assert!(Cli::parse_from(["subspace", "--json", "project", "list"]).json);
        assert!(Cli::parse_from(["subspace", "snapshot", "list", "--json"]).json);
        assert!(Cli::parse_from(["subspace", "--json", "snapshot", "list"]).json);
    }

    #[test]
    fn json_channel_keeps_the_color_flags() {
        let color = |argv: &[&str]| Cli::parse_from(argv).settings(false, false).color;
        assert!(color(&[
            "subspace", "--json", "--color", "always", "current"
        ]));
        assert!(!color(&[
            "subspace", "--json", "--color", "never", "current"
        ]));
        assert!(color(&["subspace", "--color", "always", "current"]));
    }

    /// `--json` uses stderr for automatic color, never stdout, and text mode uses stdout, never
    /// stderr. Both fixtures below flip stdout and stderr against each other, so a swap between the
    /// two streams fails the assertion even when the test process has no terminal on either stream.
    #[test]
    fn json_channel_auto_color_reads_stderr_instead_of_stdout() {
        let color = |argv: &[&str], stdout_terminal, stderr_terminal| {
            Cli::parse_from(argv)
                .settings(stdout_terminal, stderr_terminal)
                .color
        };
        for (stdout_terminal, stderr_terminal) in [(true, false), (false, true)] {
            assert_eq!(
                color(
                    &["subspace", "--json", "current"],
                    stdout_terminal,
                    stderr_terminal
                ),
                stderr_terminal
            );
            assert_eq!(
                color(&["subspace", "current"], stdout_terminal, stderr_terminal),
                stdout_terminal
            );
        }
    }

    #[test]
    fn json_channel_keeps_the_verbosity_flags() {
        let of = |argv: &[&str]| Cli::parse_from(argv).verbosity();
        assert_eq!(of(&["subspace", "--json", "current"]), Verbosity::Normal);
        assert_eq!(
            of(&["subspace", "--json", "-q", "current"]),
            Verbosity::Quiet
        );
        assert_eq!(
            of(&["subspace", "--json", "-v", "current"]),
            Verbosity::Verbose
        );
    }

    #[test]
    fn json_channel_keeps_the_interactive_flags() {
        let of = |argv: &[&str]| Cli::parse_from(argv).settings(false, false).interactive;
        assert!(of(&["subspace", "--json", "--interactive", "current"]));
        assert!(!of(&["subspace", "--json", "--no-interactive", "current"]));
    }

    /// A workspace status with one of every dimension set: a rewritten parent with a replay base,
    /// a remote, an in-progress rebase, and one file in each state.
    fn full_info() -> WorkspaceInfo {
        use subspace::worktree::RebaseSteps;
        WorkspaceInfo {
            git_status: subspace::git::GitStatus {
                index: vec![
                    (PathBuf::from("a"), GitFileStatus::Added),
                    (PathBuf::from("b"), GitFileStatus::Modified),
                    (PathBuf::from("c"), GitFileStatus::Renamed),
                ],
                worktree: vec![
                    (PathBuf::from("d"), GitFileStatus::Deleted),
                    (PathBuf::from("e"), GitFileStatus::Untracked),
                    (PathBuf::from("f"), GitFileStatus::Unmerged),
                ],
            },
            parent: Some(subspace::workspace::ParentData {
                name: "root".to_string(),
                relation: EdgeRelation {
                    base: Sha::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap(),
                    tip: Sha::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap(),
                    behind: Some(vec![
                        Sha::from_hex(
                            "0123456789012345678901234567890123456789"
                        )
                        .unwrap();
                        2
                    ]),
                    ahead: Some(vec![
                        Sha::from_hex(
                            "0123456789012345678901234567890123456789"
                        )
                        .unwrap();
                        3
                    ]),
                },
                rewritten: true,
                replay_base: Some(
                    Sha::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap(),
                ),
            }),
            remote: Some(worktree::UpstreamStatus {
                ahead: 4,
                behind: 5,
            }),
            operation: Some(InProgressOperation::Rebase {
                steps: Some(RebaseSteps { done: 1, total: 7 }),
            }),
        }
    }

    /// Project metadata that gives `child` a branch and a parent edge to `root`.
    fn two_workspace_meta() -> ProjectMeta {
        let mut meta = ProjectMeta::default();
        meta.workspaces.insert(
            "root".to_string(),
            WorkspaceMeta {
                parent: None,
                branch: Some("main".to_string()),
                integration: None,
            },
        );
        meta.workspaces.insert(
            "child".to_string(),
            WorkspaceMeta {
                parent: Some(subspace::metadata::ParentEdge {
                    name: "root".to_string(),
                    base: Sha::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap(),
                }),
                branch: Some("work/child".to_string()),
                integration: None,
            },
        );
        meta
    }

    fn to_value(value: &impl Serialize) -> serde_json::Value {
        serde_json::to_value(value).unwrap()
    }

    #[test]
    fn context_machine_gate_covers_every_context_command() {
        for argv in [
            vec!["subspace", "current"],
            vec!["subspace", "path"],
            vec!["subspace", "root"],
            vec!["subspace", "parent"],
            vec!["subspace", "children"],
            vec!["subspace", "siblings"],
            vec!["subspace", "list"],
            vec!["subspace", "list", "--parents"],
            vec!["subspace", "show"],
            vec!["subspace", "tree"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    fn context_machine_name_and_path_results_are_named_objects() {
        assert_eq!(
            to_value(&results::WorkspaceNameResult {
                name: "child".to_string()
            }),
            json!({"name": "child"})
        );
        assert_eq!(
            to_value(&results::PathResult {
                path: "/w/child".to_string(),
                scope: "workspace",
            }),
            json!({"path": "/w/child", "scope": "workspace"}),
        );
    }

    #[test]
    fn context_machine_current_carries_the_project_and_the_bare_name() {
        assert_eq!(
            to_value(&results::CurrentWorkspaceResult {
                project: "tide",
                name: "child",
            }),
            json!({"project": "tide", "name": "child"}),
        );
    }

    #[test]
    fn context_machine_show_project_scope_keeps_one_entry_per_workspace() {
        let info = full_info();
        let meta = two_workspace_meta();
        assert_eq!(
            to_value(&results::WorkspaceStatusEntry {
                name: "child",
                status: Some(results::workspace_status(&info, &meta, "child")),
            })["status"]["name"],
            "child",
        );
        assert_eq!(
            to_value(&results::WorkspaceStatusEntry {
                name: "unreadable",
                status: None,
            }),
            json!({"name": "unreadable", "status": null}),
        );
    }

    #[test]
    fn context_machine_list_always_names_the_parent_edge() {
        let entries = vec![
            results::WorkspaceListEntry {
                name: "root",
                parent: None,
            },
            results::WorkspaceListEntry {
                name: "child",
                parent: Some("root"),
            },
        ];
        assert_eq!(
            to_value(&entries),
            json!([
                {"name": "root", "parent": null},
                {"name": "child", "parent": "root"},
            ]),
        );
    }

    #[test]
    /// `--parents` only changes the text form.
    fn context_machine_list_entries_json_names_each_parent_edge() {
        let mut edges = HashMap::new();
        edges.insert("child".to_string(), "root".to_string());
        let names = ["root", "child"];

        let entries = results::workspace_list(&names, &edges);
        assert_eq!(
            to_value(&entries),
            json!([
                {"name": "root", "parent": null},
                {"name": "child", "parent": "root"},
            ]),
        );
    }

    #[test]
    fn context_machine_status_carries_parent_remote_operation_and_files() {
        let info = full_info();
        let meta = two_workspace_meta();
        assert_eq!(
            to_value(&results::workspace_status(&info, &meta, "child")),
            json!({
                "name": "child",
                "branch": "work/child",
                "parent": {
                    "name": "root",
                    "commits_behind": 2,
                    "commits_ahead": 3,
                    "rewritten": true,
                    "replay_base": "0123456789abcdef0123456789abcdef01234567",
                },
                "remote": {"ahead": 4, "behind": 5},
                "operation": {"kind": "rebase", "done": 1, "total": 7},
                "files": {
                    "added": 1,
                    "modified": 1,
                    "renamed": 1,
                    "deleted": 1,
                    "untracked": 1,
                    "unmerged": 1,
                    "staged": [
                        {"path": "a", "status": "added"},
                        {"path": "b", "status": "modified"},
                        {"path": "c", "status": "renamed"},
                    ],
                    "unstaged": [
                        {"path": "d", "status": "deleted"},
                        {"path": "e", "status": "untracked"},
                        {"path": "f", "status": "unmerged"},
                    ],
                },
            }),
        );
    }

    #[test]
    fn context_machine_status_leaves_absent_dimensions_null() {
        let info = WorkspaceInfo {
            git_status: subspace::git::GitStatus::default(),
            parent: None,
            remote: None,
            operation: None,
        };
        let value = to_value(&results::workspace_status(
            &info,
            &ProjectMeta::default(),
            "root",
        ));
        assert_eq!(value["branch"], serde_json::Value::Null);
        assert_eq!(value["parent"], serde_json::Value::Null);
        assert_eq!(value["remote"], serde_json::Value::Null);
        assert_eq!(value["operation"], serde_json::Value::Null);
        assert_eq!(value["files"]["added"], 0);
        assert_eq!(value["files"]["staged"], json!([]));
        assert_eq!(value["files"]["unstaged"], json!([]));
    }

    #[test]
    fn context_machine_tree_nests_children_in_name_order() {
        let meta = two_workspace_meta();
        let mut info_map = HashMap::new();
        info_map.insert("child".to_string(), full_info());
        let mut children_of: HashMap<&str, Vec<&str>> = HashMap::new();
        children_of.insert("root", vec!["zeta", "child"]);
        let node =
            results::workspace_tree_node("root", &children_of, &info_map, &meta, Some("child"));
        let value = to_value(&node);
        assert_eq!(value["name"], "root");
        assert_eq!(value["current"], false);
        assert_eq!(value["status"], serde_json::Value::Null);
        let children = value["children"].as_array().unwrap();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0]["name"], "child");
        assert_eq!(children[0]["current"], true);
        assert_eq!(children[0]["status"]["parent"]["name"], "root");
        assert_eq!(children[1]["name"], "zeta");
        assert!(children[1]["children"].as_array().unwrap().is_empty());
    }

    #[test]
    fn context_machine_tree_nodes_json_over_a_temporary_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::with_dirs(
            "proj".to_string(),
            dir.path().join("proj"),
            dir.path().join("proj").join("config"),
            dir.path().join("state"),
        );
        let worktrees = project.worktrees_path();
        std::fs::create_dir_all(&worktrees).unwrap();

        let root_path = worktrees.join("root");
        std::fs::create_dir(&root_path).unwrap();
        git(&root_path, &["init", "-q"]);
        git(
            &root_path,
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        );
        let fork_output = process::Command::new("git")
            .arg("-C")
            .arg(&root_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let fork = String::from_utf8(fork_output.stdout)
            .unwrap()
            .trim()
            .to_string();

        let child_path = worktrees.join("child");
        git(
            &root_path,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "child",
                child_path.to_str().unwrap(),
                "HEAD",
            ],
        );

        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                meta.workspaces
                    .insert("root".to_string(), WorkspaceMeta::default());
                meta.workspaces.insert(
                    "child".to_string(),
                    WorkspaceMeta {
                        parent: Some(subspace::metadata::ParentEdge {
                            name: "root".to_string(),
                            base: Sha::from_hex(&fork).unwrap(),
                        }),
                        branch: None,
                        integration: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        drop(lock);

        let meta = project.metadata().read().unwrap();
        let trees = WorkspaceTree::roots(&project).unwrap();
        let mut info_map = HashMap::new();
        for tree in &trees {
            for node in tree.nodes() {
                if let Ok(info) = node.info(&meta) {
                    info_map.insert(node.name().to_string(), info);
                }
            }
        }

        let nodes = results::workspace_tree(&trees, &info_map, &meta, Some("child"));
        let value = to_value(&nodes);
        let roots = value.as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["name"], "root");
        assert_eq!(roots[0]["current"], false);
        let children = roots[0]["children"].as_array().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0]["name"], "child");
        assert_eq!(children[0]["current"], true);
        assert_eq!(children[0]["status"]["parent"]["name"], "root");
    }

    #[test]
    fn workspace_machine_gate_covers_every_workspace_lifecycle_command() {
        for argv in [
            vec!["subspace", "add", "work"],
            vec!["subspace", "add", "work", "--parent", "root"],
            vec!["subspace", "add", "work", "--parent-of", "child"],
            vec!["subspace", "branch", "work"],
            vec!["subspace", "remove", "work"],
            vec!["subspace", "remove", "work", "--keep-branch", "--force"],
            vec!["subspace", "rename", "work", "next"],
            vec!["subspace", "repair"],
            vec!["subspace", "repair", "--dry-run"],
            vec!["subspace", "repair", "tide", "--dry-run"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    fn workspace_remove_rejects_recursive_flags() {
        for flag in ["--recursive", "-r"] {
            let result = Cli::try_parse_from(["subspace", "remove", "work", flag]);
            assert!(
                matches!(result, Err(error) if error.kind() == clap::error::ErrorKind::UnknownArgument)
            );
        }
    }

    #[test]
    /// A declined removal prompt writes a `declined` failure document and exits with status 1.
    fn workspace_machine_remove_reports_a_declined_prompt() {
        let mut buffer = Vec::new();
        {
            let mut channel = output::Channel::new(
                Vec::new(),
                Vec::new(),
                &mut buffer,
                true,
                subspace::client::Verbosity::Normal,
            );
            let stopped = report_declined(false, "tide/work was not removed", &mut channel);
            assert!(stopped);
            assert_eq!(channel.finish(), 1);
        }
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8(buffer).unwrap().trim()).unwrap();
        assert_eq!(value["error"]["code"], "declined");
        assert_eq!(value["error"]["message"], "tide/work was not removed");
    }

    #[test]
    fn workspace_machine_add_names_the_workspace_the_branch_and_the_parent() {
        assert_eq!(
            to_value(&results::WorkspaceCreationResult {
                project: "tide",
                workspace: "work",
                path: "/p/tide/work".to_string(),
                branch: Some("work".to_string()),
                parent: Some("root".to_string()),
                reparented: Vec::new(),
                worktree_created: true,
                metadata_updated: true,
                hooks: HookReports::default(),
            }),
            json!({
                "project": "tide",
                "workspace": "work",
                "path": "/p/tide/work",
                "branch": "work",
                "parent": "root",
                "reparented": [],
                "worktree_created": true,
                "metadata_updated": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    /// A detached root workspace has no branch and no parent, and both stay null.
    fn workspace_machine_add_leaves_a_detached_root_null() {
        let value = to_value(&results::WorkspaceCreationResult {
            project: "tide",
            workspace: "work",
            path: "/p/tide/work".to_string(),
            branch: None,
            parent: None,
            reparented: Vec::new(),
            worktree_created: true,
            metadata_updated: false,
            hooks: HookReports::default(),
        });
        assert_eq!(value["branch"], json!(null));
        assert_eq!(value["parent"], json!(null));
    }

    #[test]
    /// `--parent-of` moves the child onto the new workspace, so the result names that change.
    fn workspace_machine_add_names_the_reparented_child() {
        let value = to_value(&results::WorkspaceCreationResult {
            project: "tide",
            workspace: "mid",
            path: "/p/tide/mid".to_string(),
            branch: Some("mid".to_string()),
            parent: Some("root".to_string()),
            reparented: vec![results::ParentChange {
                workspace: "child".to_string(),
                parent: Some("mid".to_string()),
            }],
            worktree_created: true,
            metadata_updated: true,
            hooks: HookReports::default(),
        });
        assert_eq!(
            value["reparented"],
            json!([{"workspace": "child", "parent": "mid"}]),
        );
    }

    #[test]
    /// Each unrepairable reason keeps one stable code, and only the branch reasons carry a branch.
    fn workspace_machine_repair_gives_each_unrepairable_reason_a_stable_code() {
        let cases = [
            (Unrepairable::NotAWorktree, "not_a_worktree"),
            (Unrepairable::NoBranch, "no_branch"),
            (
                Unrepairable::MissingBranch("work".to_string()),
                "missing_branch",
            ),
            (
                Unrepairable::BranchInUse {
                    branch: "work".to_string(),
                    holder: "/p/tide/other".to_string(),
                },
                "branch_in_use",
            ),
            (
                Unrepairable::RebuildFailed("boom".to_string()),
                "rebuild_failed",
            ),
        ];
        for (why, code) in &cases {
            let value = to_value(&results::unrepairable_link("work", why));
            assert_eq!(value["workspace"], "work");
            assert_eq!(value["reason"], *code);
            assert!(!value["message"].as_str().unwrap().is_empty());
        }
        let in_use = to_value(&results::unrepairable_link("work", &cases[3].0));
        assert_eq!(in_use["branch"], "work");
        assert_eq!(in_use["holder"], "/p/tide/other");
        let no_branch = to_value(&results::unrepairable_link("work", &cases[1].0));
        assert_eq!(no_branch["branch"], json!(null));
        assert_eq!(no_branch["holder"], json!(null));
    }

    #[test]
    /// The repair result records the mode, whether the link half ran, and every repair record.
    fn workspace_machine_repair_records_both_modes_and_every_record() {
        let value = to_value(&results::RepairResult {
            project: "tide",
            dry_run: true,
            links_checked: true,
            relinked: vec![results::RebuiltLink {
                workspace: "work".to_string(),
                branch: "work".to_string(),
            }],
            unrepairable: vec![results::unrepairable_link("other", &Unrepairable::NoBranch)],
            pruned: vec!["dead".to_string()],
            reparented: vec![results::ParentChange {
                workspace: "child".to_string(),
                parent: Some("root".to_string()),
            }],
            cleared_default: Some("dead".to_string()),
            hooks: HookReports::default(),
        });
        assert_eq!(value["project"], "tide");
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["links_checked"], true);
        assert_eq!(
            value["relinked"],
            json!([{"workspace": "work", "branch": "work"}]),
        );
        assert_eq!(value["unrepairable"][0]["reason"], "no_branch");
        assert_eq!(value["pruned"], json!(["dead"]));
        assert_eq!(
            value["reparented"],
            json!([{"workspace": "child", "parent": "root"}]),
        );
        assert_eq!(value["cleared_default"], "dead");
    }

    #[test]
    /// A clean repair pass that could not open the repository reports empty records and says that
    /// the link half did not run.
    fn workspace_machine_repair_says_when_the_link_half_did_not_run() {
        let value = to_value(&results::RepairResult {
            project: "tide",
            dry_run: false,
            links_checked: false,
            relinked: Vec::new(),
            unrepairable: Vec::new(),
            pruned: Vec::new(),
            reparented: Vec::new(),
            cleared_default: None,
            hooks: HookReports::default(),
        });
        assert_eq!(
            value,
            json!({
                "project": "tide",
                "dry_run": false,
                "links_checked": false,
                "relinked": [],
                "unrepairable": [],
                "pruned": [],
                "reparented": [],
                "cleared_default": null,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    fn machine_gate_covers_the_setting_reads_and_writes() {
        for argv in [
            vec!["subspace", "default"],
            vec!["subspace", "default", "--set", "child"],
            vec!["subspace", "branch-prefix"],
            vec!["subspace", "branch-prefix", "--set", "work/"],
            vec!["subspace", "branch-prefix", "--unset"],
            vec!["subspace", "workspace-branch"],
            vec!["subspace", "workspace-branch", "--set", "work"],
            vec!["subspace", "workspace-branch", "--unset"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    fn settings_read_without_a_flag_and_write_with_set() {
        for command in ["default", "branch-prefix", "workspace-branch"] {
            assert!(Cli::try_parse_from(["subspace", command]).is_ok());
            assert!(Cli::try_parse_from(["subspace", command, "--set", "work"]).is_ok());
            assert!(Cli::try_parse_from(["subspace", command, "--set"]).is_err());
            assert!(Cli::try_parse_from(["subspace", command, "--set", ""]).is_err());
            assert!(Cli::try_parse_from(["subspace", command, "work"]).is_err());
        }
        for command in ["branch-prefix", "workspace-branch"] {
            assert!(Cli::try_parse_from(["subspace", command, "--unset"]).is_ok());
            assert!(
                Cli::try_parse_from(["subspace", command, "--set", "work", "--unset"]).is_err()
            );
        }
    }

    #[test]
    fn machine_rejected_action_gives_the_unsupported_error_document() {
        let cli = Cli::parse_from(["subspace", "rebase", "-i"]);
        assert!(!json_supported(&cli.command));
        let mut buffer = Vec::new();
        {
            let mut channel = output::Channel::new(
                Vec::new(),
                Vec::new(),
                &mut buffer,
                true,
                subspace::client::Verbosity::Normal,
            );
            channel.failure("unsupported", "the command has no JSON result");
            assert_eq!(channel.finish(), 1);
        }
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8(buffer).unwrap().trim()).unwrap();
        assert_eq!(value["error"]["code"], "unsupported");
    }

    #[test]
    fn machine_setting_results_name_the_project_and_the_value() {
        assert_eq!(
            to_value(&results::ProjectSettingResult {
                project: "tide",
                setting: "default",
                value: Some("root".to_string()),
            }),
            json!({"project": "tide", "setting": "default", "value": "root"}),
        );
        assert_eq!(
            to_value(&results::ProjectSettingResult {
                project: "tide",
                setting: "branch_prefix",
                value: Some("work/".to_string()),
            }),
            json!({"project": "tide", "setting": "branch_prefix", "value": "work/"}),
        );
    }

    #[test]
    /// An unset prefix, and a removal, both leave the value null.
    fn machine_an_absent_setting_leaves_the_value_null() {
        assert_eq!(
            to_value(&results::ProjectSettingResult {
                project: "tide",
                setting: "branch_prefix",
                value: None,
            }),
            json!({"project": "tide", "setting": "branch_prefix", "value": null}),
        );
    }

    #[test]
    /// Project mutation previews resolve without a current project or workspace.
    fn project_mutation_preview_works_outside_a_registered_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry_at(dir.path());
        let source = project_root_with_a_worktree(dir.path(), "source");
        let destination = dir.path().join("destination");
        std::fs::create_dir_all(&destination).unwrap();
        registry
            .update(|state| state.insert("source", source.clone()))
            .unwrap();
        let state = registry.read().unwrap();
        let init_path = destination.join("created");
        let commands = [
            vec![
                "subspace",
                "project",
                "clone",
                "origin/repo",
                destination.to_str().unwrap(),
            ],
            vec!["subspace", "project", "init", init_path.to_str().unwrap()],
            vec!["subspace", "project", "remove", "source"],
            vec![
                "subspace",
                "project",
                "rename",
                "source",
                "renamed",
                "--no-move",
            ],
            vec![
                "subspace",
                "project",
                "move",
                "source",
                destination.to_str().unwrap(),
            ],
        ];
        for argv in commands {
            let cli = Cli::parse_from(argv);
            let effect = to_value(&mutation_effects(&state, &cli).unwrap());
            if matches!(
                cli.command,
                Cmd::Project {
                    action: ProjectAction::Clone { .. }
                }
            ) {
                assert_eq!(
                    effect["project"]["path"],
                    json!(destination.canonicalize().unwrap())
                );
            }
        }
    }

    #[test]
    fn project_machine_gate_covers_every_project_lifecycle_command() {
        for argv in [
            vec!["subspace", "project", "current"],
            vec!["subspace", "project", "list"],
            vec!["subspace", "project", "remove", "tide"],
            vec![
                "subspace",
                "project",
                "remove",
                "tide",
                "--remove-directory",
            ],
            vec!["subspace", "project", "rename", "tide", "flow"],
            vec!["subspace", "project", "move", "tide", "/p"],
            vec!["subspace", "project", "clone", "git@host:tide.git"],
            vec!["subspace", "project", "init", "/p/tide"],
            vec!["subspace", "project", "init", "/p/tide", "--name", "flow"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    fn project_machine_current_names_the_project_and_the_path() {
        assert_eq!(
            to_value(&results::CurrentProjectResult {
                project: "tide",
                path: "/p/tide".to_string(),
            }),
            json!({"project": "tide", "path": "/p/tide"}),
        );
    }

    #[test]
    /// A declined removal writes a `declined` failure document and exits with status 1.
    fn project_machine_remove_reports_a_declined_prompt() {
        let mut buffer = Vec::new();
        {
            let mut channel = output::Channel::new(
                Vec::new(),
                Vec::new(),
                &mut buffer,
                true,
                subspace::client::Verbosity::Normal,
            );
            let stopped = report_declined(false, "tide was not deregistered", &mut channel);
            assert!(stopped);
            assert_eq!(channel.finish(), 1);
        }
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8(buffer).unwrap().trim()).unwrap();
        assert_eq!(value["error"]["code"], "declined");
        assert!(value["error"]["message"].as_str().unwrap().contains("tide"));
    }

    #[test]
    /// A plain deregistration deletes nothing, so its removal list is empty.
    fn project_machine_remove_lists_every_deleted_resource() {
        assert_eq!(
            to_value(&results::ProjectRemovalResult {
                project: "tide",
                path: "/p/tide".to_string(),
                removed: Vec::new(),
                deregistered: true,
                hooks: HookReports::default(),
            }),
            json!({"project": "tide", "path": "/p/tide", "removed": [], "deregistered": true, "pre_hooks": [], "post_hooks": []}),
        );
        assert_eq!(
            to_value(&results::ProjectRemovalResult {
                project: "tide",
                path: "/p/tide".to_string(),
                removed: vec![
                    "/p/tide".to_string(),
                    "/c/tide".to_string(),
                    "/s/tide".to_string(),
                ],
                deregistered: true,
                hooks: HookReports::default(),
            }),
            json!({
                "project": "tide",
                "path": "/p/tide",
                "removed": ["/p/tide", "/c/tide", "/s/tide"],
                "deregistered": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    fn project_rename_moves_only_subspace_config_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let old_config = dir.path().join("config/projects/tide");
        let new_config = dir.path().join("config/projects/flow");
        let old_state = dir.path().join("state/projects/tide");
        let new_state = dir.path().join("state/projects/flow");
        std::fs::create_dir_all(&old_config).unwrap();
        std::fs::create_dir_all(&new_config).unwrap();
        std::fs::create_dir_all(&old_state).unwrap();
        std::fs::write(old_config.join("subspace.json"), "{}").unwrap();
        std::fs::write(old_config.join("env.json"), "old env").unwrap();
        std::fs::write(old_config.join("manifest.json"), "old manifest").unwrap();
        std::fs::write(new_config.join("env.json"), "new env").unwrap();
        std::fs::write(new_config.join("manifest.json"), "new manifest").unwrap();
        std::fs::write(old_state.join("workspaces.json"), "{}").unwrap();

        let undo = relocate_project_metadata(
            &old_config.join("subspace.json"),
            &new_config.join("subspace.json"),
            &old_state,
            &new_state,
        )
        .unwrap();

        assert!(!old_config.join("subspace.json").exists());
        assert!(old_config.join("env.json").exists());
        assert!(old_config.join("manifest.json").exists());
        assert!(new_config.join("subspace.json").exists());
        assert_eq!(
            std::fs::read_to_string(new_config.join("env.json")).unwrap(),
            "new env"
        );
        assert_eq!(
            std::fs::read_to_string(new_config.join("manifest.json")).unwrap(),
            "new manifest"
        );
        assert!(new_state.join("workspaces.json").exists());

        undo().unwrap();

        assert!(old_config.join("subspace.json").exists());
        assert!(old_state.join("workspaces.json").exists());
        assert!(!new_config.join("subspace.json").exists());
        assert!(!new_state.exists());
    }

    #[test]
    fn project_machine_rename_names_both_names_and_the_directory_move() {
        assert_eq!(
            to_value(&results::ProjectRenameResult {
                project: "flow",
                previous: "tide",
                path: "/p/flow".to_string(),
                previous_path: "/p/tide".to_string(),
                changes: results::RelocationChanges {
                    relocated: true,
                    directory_moved: true
                },
                hooks: HookReports::default(),
            }),
            json!({
                "project": "flow",
                "previous": "tide",
                "path": "/p/flow",
                "previous_path": "/p/tide",
                "relocated": true,
                "directory_moved": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
        assert_eq!(
            to_value(&results::ProjectRenameResult {
                project: "flow",
                previous: "tide",
                path: "/p/tide".to_string(),
                previous_path: "/p/tide".to_string(),
                changes: results::RelocationChanges {
                    relocated: true,
                    directory_moved: false
                },
                hooks: HookReports::default(),
            })["previous_path"],
            json!("/p/tide"),
        );
    }

    #[test]
    fn project_machine_move_names_both_directories() {
        assert_eq!(
            to_value(&results::ProjectMoveResult {
                project: "tide",
                path: "/new/tide".to_string(),
                previous_path: "/old/tide".to_string(),
                changes: results::RelocationChanges {
                    relocated: true,
                    directory_moved: true
                },
                hooks: HookReports::default(),
            }),
            json!({
                "project": "tide",
                "path": "/new/tide",
                "previous_path": "/old/tide",
                "relocated": true,
                "directory_moved": true,
                "pre_hooks": [],
                "post_hooks": [],
            }),
        );
    }

    #[test]
    fn project_machine_creation_names_the_project_and_its_root_workspace() {
        assert_eq!(
            to_value(&results::ProjectCreationResult {
                project: "tide",
                path: "/p/tide".to_string(),
                workspace: Some("main".to_string()),
                registered: true,
                cleanup_failed_paths: Vec::new(),
                hooks: HookReports::default(),
            }),
            json!({"project": "tide", "path": "/p/tide", "workspace": "main", "registered": true, "pre_hooks": [], "post_hooks": []}),
        );
    }

    #[test]
    /// The list keeps its map of project name to project directory.
    fn project_machine_list_keeps_the_name_to_path_map() {
        let map: std::collections::BTreeMap<&str, String> = [
            ("flow", "/p/flow".to_string()),
            ("tide", "/p/tide".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            to_value(&map),
            json!({"flow": "/p/flow", "tide": "/p/tide"}),
        );
    }

    /// Builds a project root with one git worktree under
    /// it.
    fn project_root_with_a_worktree(dir: &Path, name: &str) -> PathBuf {
        let root = dir.join(name);
        let work = root.join("worktrees").join("root");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        root
    }

    /// Builds a registry whose every document sits under `dir`, so a test writes nothing outside
    /// its own temporary directory.
    fn registry_at(dir: &Path) -> Registry {
        Registry::new(
            dir.join("state").join("projects.json"),
            dir.join("state").join("flat.json"),
            dir.join("config").join("config.json"),
            dir.join("legacy"),
            dir.join("legacy.json"),
        )
    }

    /// Builds a runner over `hooks` whose every command fails.
    fn failing_hook_runner(hooks: &str) -> HookRunner {
        let hooks: subspace::hook::Hooks = serde_json::from_str(hooks).unwrap();
        HookRunner::with_exec(
            hooks,
            Box::new(|_, _| HookExecution {
                status: HookStatus::Exited { code: 1 },
                stderr: String::new(),
            }),
        )
    }

    /// Builds a runner over `hooks` whose every command succeeds.
    fn passing_hook_runner(hooks: &str) -> HookRunner {
        let hooks: subspace::hook::Hooks = serde_json::from_str(hooks).unwrap();
        HookRunner::with_exec(hooks, Box::new(|_, _| HookExecution::success()))
    }

    /// A JSON channel over three buffers.
    fn json_channel() -> output::Channel<Vec<u8>, Vec<u8>, Vec<u8>> {
        output::Channel::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            true,
            subspace::client::Verbosity::Normal,
        )
    }

    #[test]
    /// The `_post` hook runs before the success document, so its failure writes the one error document.
    fn project_machine_remove_reports_a_failed_post_hook_as_the_one_document() {
        let dir = tempfile::tempdir().unwrap();
        let root = project_root_with_a_worktree(dir.path(), "tide");
        let registry = registry_at(dir.path());
        registry
            .update(|state| state.insert("tide", root.clone()))
            .unwrap();
        let state = registry.read().unwrap();
        let hooks = failing_hook_runner(r#"{"project_remove_post":"false"}"#);
        let mut channel = json_channel();
        cmd_project_remove(
            &state,
            &registry,
            &hooks,
            ClientSettings {
                color: false,
                interactive: false,
                verbosity: Verbosity::Normal,
            },
            &mut channel,
            "tide",
            false,
        )
        .unwrap();
        assert_eq!(channel.finish(), 1);
        let value = one_document(channel);
        assert_eq!(value["error"]["code"], "post_hook_failed");
        let result = &value["error"]["details"]["result"];
        assert_eq!(result["deregistered"], true);
        assert_eq!(result["removed"], json!([]));
        assert_eq!(result["post_hooks"][0]["event"], "project_remove_post");
        assert!(registry.read().unwrap().get("tide").is_none());
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("project_remove_post"),
            "{}",
            value["error"]["message"]
        );
    }

    #[test]
    /// A `_post` hook that succeeds leaves the success document of `project remove` untouched.
    fn project_machine_remove_writes_the_success_document_after_the_post_hook() {
        let dir = tempfile::tempdir().unwrap();
        let root = project_root_with_a_worktree(dir.path(), "tide");
        let registry = registry_at(dir.path());
        registry
            .update(|state| state.insert("tide", root.clone()))
            .unwrap();
        let state = registry.read().unwrap();
        let hooks = passing_hook_runner(r#"{"project_remove_post":"true"}"#);
        let mut channel = json_channel();
        cmd_project_remove(
            &state,
            &registry,
            &hooks,
            ClientSettings {
                color: false,
                interactive: false,
                verbosity: Verbosity::Normal,
            },
            &mut channel,
            "tide",
            false,
        )
        .unwrap();
        assert_eq!(channel.finish(), 0);
        let value = one_document(channel);
        assert_eq!(value["project"], "tide");
        assert_eq!(value["removed"], json!([]));
    }

    #[test]
    fn range_machine_gate_covers_diff_and_log_with_each_range_form() {
        for argv in [
            vec!["subspace", "diff"],
            vec!["subspace", "diff", "--parent"],
            vec!["subspace", "diff", "--root"],
            vec!["subspace", "diff", "--in", "child"],
            vec!["subspace", "diff", "--from", "child"],
            vec!["subspace", "diff", "--to", "child"],
            vec!["subspace", "diff", "child"],
            vec!["subspace", "diff", "a..b"],
            vec!["subspace", "diff", "a...b"],
            vec!["subspace", "log"],
            vec!["subspace", "log", "--parent"],
            vec!["subspace", "log", "--root"],
            vec!["subspace", "log", "--in", "child"],
            vec!["subspace", "log", "--from", "child"],
            vec!["subspace", "log", "--to", "child"],
            vec!["subspace", "log", "child"],
            vec!["subspace", "log", "a..b"],
            vec!["subspace", "log", "a...b"],
            vec!["subspace", "commits"],
            vec!["subspace", "commits", "--diff"],
        ] {
            assert!(
                json_supported(&Cli::parse_from(&argv).command),
                "{argv:?} has no machine result"
            );
        }
    }

    #[test]
    fn range_machine_split_target_resolves_the_range_for_each_range_form() {
        let dir = tempfile::tempdir().unwrap();

        let project = Project::with_dirs(
            "subspace-range-machine-test".to_string(),
            dir.path().join("proj"),
            dir.path().join("proj").join("config"),
            dir.path().join("state"),
        );
        let worktrees = project.worktrees_path();
        std::fs::create_dir_all(&worktrees).unwrap();

        let root_path = worktrees.join("root");
        std::fs::create_dir(&root_path).unwrap();
        git(&root_path, &["init", "-q"]);
        git(
            &root_path,
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        );
        let fork_output = process::Command::new("git")
            .arg("-C")
            .arg(&root_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let fork = String::from_utf8(fork_output.stdout)
            .unwrap()
            .trim()
            .to_string();

        let child_path = worktrees.join("child");
        git(
            &root_path,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "child",
                child_path.to_str().unwrap(),
                "HEAD",
            ],
        );

        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                meta.workspaces
                    .insert("root".to_string(), WorkspaceMeta::default());
                meta.workspaces.insert(
                    "child".to_string(),
                    WorkspaceMeta {
                        parent: Some(subspace::metadata::ParentEdge {
                            name: "root".to_string(),
                            base: Sha::from_hex(&fork).unwrap(),
                        }),
                        branch: None,
                        integration: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        drop(lock);

        let mut state = GlobalState::default();
        state
            .insert("subspace-range-machine-test", project.path().to_path_buf())
            .unwrap();

        let child = Workspace::get(&project, "child").unwrap();
        let ctx = Context::for_workspace(child);

        let no_range = || RangeArgs {
            output: None,
            paths: Vec::new(),
            parent: false,
            root: false,
            in_ws: None,
            from: None,
            to: None,
        };
        let expected = format!("{fork}...{fork}");
        let no_flags = Vec::<String>::new();

        let (rev, extra) = split_target(
            &ctx,
            &state,
            &RangeArgs {
                parent: true,
                ..no_range()
            },
            &no_flags,
        )
        .unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let (rev, extra) = split_target(
            &ctx,
            &state,
            &RangeArgs {
                root: true,
                ..no_range()
            },
            &no_flags,
        )
        .unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let (rev, extra) = split_target(
            &ctx,
            &state,
            &RangeArgs {
                in_ws: Some("child".to_string()),
                ..no_range()
            },
            &no_flags,
        )
        .unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let (rev, extra) = split_target(
            &ctx,
            &state,
            &RangeArgs {
                from: Some("child".to_string()),
                ..no_range()
            },
            &no_flags,
        )
        .unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let (rev, extra) = split_target(
            &ctx,
            &state,
            &RangeArgs {
                to: Some("child".to_string()),
                ..no_range()
            },
            &no_flags,
        )
        .unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let workspace_positional = vec!["root".to_string()];
        let (rev, extra) = split_target(&ctx, &state, &no_range(), &workspace_positional).unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let raw_range = vec!["root..child".to_string()];
        let (rev, extra) = split_target(&ctx, &state, &no_range(), &raw_range).unwrap();
        assert_eq!(rev.as_deref(), Some(expected.as_str()));
        assert!(extra.is_empty());

        let (rev, extra) = split_target(&ctx, &state, &no_range(), &no_flags).unwrap();
        assert_eq!(rev, None);
        assert!(extra.is_empty());
    }

    #[test]
    fn range_machine_result_carries_the_range_the_arguments_and_the_stdout() {
        let args = vec!["--color=never".to_string(), "--stat".to_string()];
        assert_eq!(
            to_value(&results::GitQueryResult {
                command: "diff",
                range: Some("root...child"),
                args: &args,
                stdout: "one line\n",
            }),
            json!({
                "command": "diff",
                "range": "root...child",
                "args": ["--color=never", "--stat"],
                "stdout": "one line\n",
            }),
        );
    }

    #[test]
    fn range_machine_result_leaves_an_absent_range_null() {
        let args: Vec<String> = Vec::new();
        assert_eq!(
            to_value(&results::GitQueryResult {
                command: "log",
                range: None,
                args: &args,
                stdout: "",
            })["range"],
            serde_json::Value::Null,
        );
    }

    #[test]
    fn range_machine_json_mode_resolves_automatic_color_to_never() {
        for argv in [
            vec!["subspace", "--json", "diff", "--parent"],
            vec!["subspace", "--json", "log", "--parent"],
        ] {
            let cli = Cli::parse_from(&argv);
            let out =
                output::Channel::new(Vec::new(), Vec::new(), Vec::new(), true, cli.verbosity());
            let settings = capture_settings(&cli, cli.settings(true, true), &out);
            assert_eq!(git_color_arg(settings), "--color=never", "{argv:?}");
        }
    }

    #[test]
    fn range_machine_an_explicit_color_still_wins_in_json_mode() {
        let cli = Cli::parse_from([
            "subspace", "--json", "--color", "always", "diff", "--parent",
        ]);
        let out = output::Channel::new(Vec::new(), Vec::new(), Vec::new(), true, cli.verbosity());
        let settings = capture_settings(&cli, cli.settings(false, false), &out);
        assert_eq!(git_color_arg(settings), "--color=always");
    }

    #[test]
    fn range_machine_json_mode_resolves_a_trailing_color_auto_to_never() {
        for argv in [
            vec!["subspace", "--json", "diff", "--parent", "--color=auto"],
            vec!["subspace", "--json", "log", "--parent", "--color=auto"],
        ] {
            let (color, rest) = passthrough_mode(&argv, true);
            assert_eq!(color, "--color=never", "{argv:?}");
            assert!(rest.is_empty(), "{argv:?}");
        }
    }

    #[test]
    fn range_machine_text_mode_keeps_the_resolved_terminal_color() {
        let cli = Cli::parse_from(["subspace", "diff", "--parent"]);
        let out = output::Channel::new(Vec::new(), Vec::new(), Vec::new(), false, cli.verbosity());
        let settings = capture_settings(&cli, cli.settings(true, true), &out);
        assert_eq!(git_color_arg(settings), "--color=always");
    }

    #[test]
    fn range_machine_captured_git_reads_stdout_and_a_failure_gives_an_error_document() {
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        let ok = subspace::worktree::git_capture(
            dir.path(),
            "status",
            None,
            &["--porcelain".to_string()],
        )
        .unwrap();
        assert!(ok.status.success());
        assert_eq!(ok.stdout, "");
        let bad =
            subspace::worktree::git_capture(dir.path(), "log", Some("no-such-ref"), &[]).unwrap();
        assert!(!bad.status.success());
        let mut out: output::Channel<Vec<u8>, Vec<u8>, Vec<u8>> =
            output::Channel::new(Vec::new(), Vec::new(), Vec::new(), true, Verbosity::Normal);
        report_passthrough(&mut out, "log", Some("no-such-ref"), &[], &bad).unwrap();
        assert_eq!(out.finish(), 1);
        let text = String::from_utf8(out.into_machine()).unwrap();
        let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["error"]["code"], "git");
    }

    struct InspectionFixture {
        _dir: tempfile::TempDir,
        project: Project,
        state: GlobalState,
        root: PathBuf,
        child: PathBuf,
    }

    fn inspection_fixture() -> InspectionFixture {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::with_dirs(
            "proj".to_string(),
            dir.path().join("proj"),
            dir.path().join("proj").join("config"),
            dir.path().join("state"),
        );
        let worktrees = project.worktrees_path();
        std::fs::create_dir_all(&worktrees).unwrap();
        let root = worktrees.join("root");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "base"]);
        let fork = git_head(&root);
        let child = worktrees.join("child");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "child",
                child.to_str().unwrap(),
                "HEAD",
            ],
        );
        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                meta.default = Some("child".to_string());
                meta.branch_prefix = Some("topic".to_string());
                meta.workspaces
                    .insert("root".to_string(), WorkspaceMeta::default());
                meta.workspaces.insert(
                    "child".to_string(),
                    WorkspaceMeta {
                        parent: Some(subspace::metadata::ParentEdge {
                            name: "root".to_string(),
                            base: Sha::from_hex(&fork).unwrap(),
                        }),
                        branch: Some("child".to_string()),
                        integration: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        drop(lock);
        let mut state = GlobalState::default();
        state.insert("proj", project.path().to_path_buf()).unwrap();
        InspectionFixture {
            _dir: dir,
            project,
            state,
            root,
            child,
        }
    }

    #[test]
    fn add_reuses_a_matching_branch_and_refuses_a_different_tip_without_a_prompt() {
        let fixture = inspection_fixture();
        git(&fixture.root, &["branch", "topic/matched", "HEAD"]);
        std::fs::write(fixture.child.join("change.txt"), "change\n").unwrap();
        git(&fixture.child, &["add", "change.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "change"]);
        git(&fixture.root, &["branch", "topic/different", "child"]);

        let anchor = fixture.project.anchor_worktree().unwrap();
        let settings = ClientSettings {
            color: false,
            interactive: false,
            verbosity: Verbosity::Normal,
        };
        for (name, matches_start) in [("different", false), ("matched", true)] {
            let workspace = Workspace::new(fixture.project.clone(), name.to_string());
            let mut start = StartPoint::Commit(
                Workspace::get(&fixture.project, "root")
                    .unwrap()
                    .worktree()
                    .unwrap()
                    .resolve_ref("HEAD")
                    .unwrap(),
            );
            let result = select_add_branch(
                &workspace,
                &anchor,
                &mut start,
                None,
                false,
                settings,
                |_, _| panic!("noninteractive add must not prompt"),
            );
            if matches_start {
                let branch = result.unwrap().unwrap();
                assert_eq!(branch, "topic/matched");
                assert_eq!(start.sha(), git_head(&fixture.root));
                let lock = fixture.project.lock("test").unwrap();
                workspace.checkout_branch(&lock, &anchor, &branch).unwrap();
                assert_eq!(
                    workspace.worktree().unwrap().get_branch().as_deref(),
                    Some(branch.as_str())
                );
                assert_eq!(git_head(&workspace.path()), start.sha());
            } else {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("different commit"), "{error:#}");
                assert_eq!(start.sha(), git_head(&fixture.root));
            }
        }

        let workspace = Workspace::new(fixture.project.clone(), "different".to_string());
        for accepted in [false, true] {
            let mut start = StartPoint::Commit(
                Workspace::get(&fixture.project, "root")
                    .unwrap()
                    .worktree()
                    .unwrap()
                    .resolve_ref("HEAD")
                    .unwrap(),
            );
            let settings = ClientSettings {
                interactive: true,
                ..settings
            };
            let result = select_add_branch(
                &workspace,
                &anchor,
                &mut start,
                None,
                false,
                settings,
                |_, prompt| {
                    assert!(prompt.contains("topic/different"));
                    Ok(accepted)
                },
            );
            if accepted {
                assert_eq!(result.unwrap().as_deref(), Some("topic/different"));
                assert_eq!(start.sha(), git_head(&fixture.child));
            } else {
                assert!(result.unwrap_err().to_string().contains("did not use"));
                assert_eq!(start.sha(), git_head(&fixture.root));
            }
        }
    }

    fn git_head(path: &Path) -> String {
        let output = process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn start_conflicted_rebase(fixture: &InspectionFixture, second_conflict: bool) {
        git(&fixture.child, &["config", "core.editor", "true"]);
        for (path, content) in [("first.txt", "child\n"), ("second.txt", "child\n")] {
            std::fs::write(fixture.child.join(path), content).unwrap();
            git(&fixture.child, &["add", path]);
            git(&fixture.child, &["commit", "-q", "-m", path]);
        }
        std::fs::write(fixture.root.join("first.txt"), "root\n").unwrap();
        git(&fixture.root, &["add", "first.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "first"]);
        if second_conflict {
            std::fs::write(fixture.root.join("second.txt"), "root\n").unwrap();
            git(&fixture.root, &["add", "second.txt"]);
            git(&fixture.root, &["commit", "-q", "-m", "second"]);
        }

        let target = git_head(&fixture.root);
        let status = process::Command::new("git")
            .arg("-C")
            .arg(&fixture.child)
            .args(["rebase", &target])
            .status()
            .unwrap();
        assert!(!status.success());

        let lock = fixture.project.lock("test").unwrap();
        fixture
            .project
            .metadata()
            .update(&lock, |metadata| {
                let entry = metadata.workspaces.get_mut("child").unwrap();
                entry.integration = Some(IntegrationState {
                    original_base: entry.parent.clone(),
                    target: Some(ParentEdge {
                        name: "root".to_string(),
                        base: Sha::from_hex(&target).unwrap(),
                    }),
                    mode: "rebase:interactive=false,all=false".to_string(),
                    squash: None,
                });
                Ok(())
            })
            .unwrap();
    }

    fn start_conflicted_merge(fixture: &InspectionFixture) {
        git(&fixture.root, &["config", "core.editor", "true"]);
        std::fs::write(fixture.child.join("merge.txt"), "child\n").unwrap();
        git(&fixture.child, &["add", "merge.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child"]);
        std::fs::write(fixture.root.join("merge.txt"), "root\n").unwrap();
        git(&fixture.root, &["add", "merge.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "root"]);

        let status = process::Command::new("git")
            .arg("-C")
            .arg(&fixture.root)
            .args(["cherry-pick", &git_head(&fixture.child)])
            .status()
            .unwrap();
        assert!(!status.success());

        let lock = fixture.project.lock("test").unwrap();
        fixture
            .project
            .metadata()
            .update(&lock, |metadata| {
                metadata.workspaces.get_mut("root").unwrap().integration = Some(IntegrationState {
                    original_base: None,
                    target: None,
                    mode: "merge".to_string(),
                    squash: None,
                });
                Ok(())
            })
            .unwrap();
    }

    fn integration_document(
        fixture: &InspectionFixture,
        workspace: &str,
        command: Cmd,
    ) -> serde_json::Value {
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some(workspace.to_string()),
            color: ColorChoice::Never,
            interactive: false,
            no_interactive: true,
            quiet: false,
            verbose: false,
            json: true,
            preview: true,
            command,
        };
        let ctx = Context::for_workspace(Workspace::new(
            fixture.project.clone(),
            workspace.to_string(),
        ));
        to_value(&integration_preview_in_context(&fixture.state, &cli, ctx).unwrap())
    }

    fn merge_fixture(
        fixture: &InspectionFixture,
        squash: Option<&str>,
        staged: bool,
        unstaged: bool,
        untracked: bool,
        remove: bool,
    ) -> Result<()> {
        merge_fixture_mode(
            fixture,
            squash.map(|message| SquashMode::Message(message.to_string())),
            staged,
            unstaged,
            untracked,
            remove,
        )
    }

    fn merge_fixture_mode(
        fixture: &InspectionFixture,
        squash: Option<SquashMode>,
        staged: bool,
        unstaged: bool,
        untracked: bool,
        remove: bool,
    ) -> Result<()> {
        let lock = fixture.project.lock("test")?;
        fixture.project.metadata().update(&lock, |meta| {
            meta.default = Some("root".to_string());
            Ok(())
        })?;
        drop(lock);
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("root".to_string()),
            color: ColorChoice::Never,
            interactive: false,
            no_interactive: true,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command: Cmd::Merge {
                source: Some("child".to_string()),
                squash: squash.is_some(),
                message: squash.as_ref().and_then(|mode| match mode {
                    SquashMode::Edit => None,
                    SquashMode::Message(message) => Some(message.clone()),
                }),
                all: false,
                staged,
                unstaged,
                untracked,
                remove,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        };
        let mut out = json_channel();
        cmd_merge_in_context(
            &fixture.state,
            &cli,
            &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
            ClientSettings {
                color: false,
                interactive: false,
                verbosity: Verbosity::Normal,
            },
            &mut out,
            Context::for_workspace(Workspace::new(fixture.project.clone(), "root".to_string())),
            "child",
            squash,
            false,
            staged,
            unstaged,
            untracked,
            remove,
            false,
        )?;
        if out.finish() != 0 {
            let document = one_document(out);
            bail!("{}", document["error"]["message"].as_str().unwrap());
        }
        Ok(())
    }

    fn inspection_document(fixture: &InspectionFixture, command: Cmd) -> serde_json::Value {
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("child".to_string()),
            color: ColorChoice::Never,
            interactive: false,
            no_interactive: true,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command,
        };
        let mut out = test_channel();
        let ctx =
            Context::for_workspace(Workspace::new(fixture.project.clone(), "child".to_string()));
        match &cli.command {
            Cmd::Inspect { target } => inspect_in_context(ctx, &mut out, target).unwrap(),
            _ => unreachable!(),
        }
        assert_eq!(out.finish(), 0);
        one_document(out)
    }

    #[test]
    fn workspace_branch_updates_only_the_recorded_branch() {
        let fixture = inspection_fixture();
        let ws = Workspace::new(fixture.project.clone(), "child".to_string());
        for (value, unset, expected) in [
            (Some("replacement"), false, Some("replacement")),
            (None, false, Some("replacement")),
            (None, true, None),
            (None, false, None),
        ] {
            let cli = Cli {
                project_name: Some("proj".to_string()),
                project_scope: false,
                workspace_name: Some("child".to_string()),
                color: ColorChoice::Never,
                interactive: false,
                no_interactive: true,
                quiet: false,
                verbose: false,
                json: true,
                preview: false,
                command: Cmd::WorkspaceBranch {
                    set: value.map(str::to_string),
                    unset,
                },
            };
            let mut out = test_channel();
            workspace_branch(&ws, &cli, &mut out, value, unset).unwrap();
            assert_eq!(out.finish(), 0);
            let document = one_document(out);
            assert_eq!(document["workspace"], "child");
            assert_eq!(document["value"], json!(expected));
            let meta = fixture.project.metadata().read().unwrap();
            assert_eq!(meta.workspaces["child"].branch.as_deref(), expected);
            assert_eq!(
                meta.workspaces["child"].parent.as_ref().unwrap().name,
                "root"
            );
        }
        assert_eq!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .default
                .as_deref(),
            Some("child")
        );
        assert_eq!(
            Workspace::new(fixture.project.clone(), "child".to_string())
                .worktree()
                .unwrap()
                .get_branch()
                .as_deref(),
            Some("child")
        );
    }

    #[test]
    fn squash_recovery_keeps_one_commit_after_a_conflict() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("conflict.txt"), "source\n").unwrap();
        git(&fixture.child, &["add", "conflict.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "source"]);
        std::fs::write(fixture.root.join("conflict.txt"), "dest\n").unwrap();
        git(&fixture.root, &["add", "conflict.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "dest"]);
        let starting_head = Sha::from_hex(&git_head(&fixture.root)).unwrap();
        let root = Workspace::new(fixture.project.clone(), "root".to_string());
        let wt = root.worktree().unwrap();
        let lock = fixture.project.lock("test").unwrap();
        let source = Sha::from_hex(&git_head(&fixture.child)).unwrap();
        let run = wt.stage_commits_captured(&lock, &[source]).unwrap();
        assert!(!run.status.success());
        std::fs::write(fixture.root.join("conflict.txt"), "resolved\n").unwrap();
        git(&fixture.root, &["add", "conflict.txt"]);
        let integration = IntegrationState {
            original_base: None,
            target: Some(ParentEdge {
                name: "root".to_string(),
                base: starting_head,
            }),
            mode: "merge".to_string(),
            squash: Some(SquashMode::Message("squashed".to_string())),
        };
        finish_integration_recovery(
            &fixture.project,
            &root,
            &wt,
            &lock,
            &integration,
            true,
            false,
        )
        .unwrap();
        assert_eq!(
            wt.list_revisions(&starting_head, &wt.head().unwrap())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("conflict.txt")).unwrap(),
            "resolved\n"
        );
    }

    #[test]
    fn squash_message_requires_squash_flag() {
        assert!(Cli::try_parse_from(["subspace", "merge", "child", "-m", "message"]).is_err());
        assert!(Cli::try_parse_from(["subspace", "merge", "child", "--squash"]).is_ok());
        assert!(
            Cli::try_parse_from(["subspace", "merge", "child", "--squash", "-m", "message"])
                .is_ok()
        );
    }

    #[test]
    fn squash_without_message_requires_interactive_mode() {
        let fixture = inspection_fixture();
        let cli = Cli::parse_from(["subspace", "merge", "child", "--squash", "--no-interactive"]);
        let result = cmd_merge(
            &fixture.state,
            &cli,
            &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
            cli.settings(false, false),
            &mut output::Stdio::stdio(true, Verbosity::Normal),
            "child",
            Some(SquashMode::Edit),
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "--squash requires -m in noninteractive mode"
        );
    }

    #[test]
    fn squash_editor_uses_git_commit_and_can_resume_after_failure() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("change.txt"), "source\n").unwrap();
        git(&fixture.child, &["add", "change.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "source"]);
        git(&fixture.root, &["config", "core.editor", "false"]);

        let error =
            merge_fixture_mode(&fixture, Some(SquashMode::Edit), false, false, false, false)
                .expect_err("the editor must stop the squash commit");
        assert!(error.to_string().contains("git exited"));
        assert!(
            fixture.project.metadata().read().unwrap().workspaces["root"]
                .integration
                .is_some()
        );

        let editor = fixture._dir.path().join("editor.sh");
        std::fs::write(&editor, "printf 'edited squash\\n' > \"$1\"\n").unwrap();
        git(
            &fixture.root,
            &["config", "core.editor", &format!("sh {}", editor.display())],
        );
        let project = fixture.project.clone();
        let root = Workspace::new(project.clone(), "root".to_string());
        let wt = root.worktree().unwrap();
        let lock = project.lock("test").unwrap();
        let integration = project.metadata().read().unwrap().workspaces["root"]
            .integration
            .clone()
            .unwrap();
        finish_integration_recovery(&project, &root, &wt, &lock, &integration, true, false)
            .unwrap();

        assert_eq!(
            wt.get_commit_summary(&wt.head().unwrap()).unwrap(),
            "edited squash"
        );
        assert!(
            project.metadata().read().unwrap().workspaces["root"]
                .integration
                .is_none()
        );
    }

    #[test]
    fn squash_merge_includes_commits_tracked_changes_and_untracked_files() {
        let fixture = inspection_fixture();
        let starting_head = Sha::from_hex(&git_head(&fixture.root)).unwrap();
        std::fs::write(fixture.child.join("committed.txt"), "commit\n").unwrap();
        git(&fixture.child, &["add", "committed.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child"]);
        std::fs::write(fixture.child.join("base.txt"), "tracked\n").unwrap();
        std::fs::write(fixture.child.join("staged.txt"), "staged\n").unwrap();
        git(&fixture.child, &["add", "staged.txt"]);
        std::fs::write(fixture.child.join("new.txt"), "untracked\n").unwrap();

        merge_fixture(&fixture, Some("combined"), true, true, true, true).unwrap();

        let wt = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap();
        assert_eq!(
            wt.list_revisions(&starting_head, &wt.head().unwrap())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "tracked\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("new.txt")).unwrap(),
            "untracked\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("committed.txt")).unwrap(),
            "commit\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("staged.txt")).unwrap(),
            "staged\n"
        );
        assert!(wt.status().unwrap().worktree.is_empty());
        assert!(!fixture.child.exists());
    }

    #[test]
    fn squash_merge_keeps_destination_changes_outside_its_commit() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("committed.txt"), "source\n").unwrap();
        git(&fixture.child, &["add", "committed.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "source"]);
        std::fs::write(fixture.root.join("base.txt"), "destination\n").unwrap();
        std::fs::write(fixture.root.join("staged.txt"), "staged\n").unwrap();
        git(&fixture.root, &["add", "staged.txt"]);
        std::fs::write(fixture.root.join("untracked.txt"), "untracked\n").unwrap();

        merge_fixture(&fixture, Some("combined"), false, false, false, false).unwrap_or_else(
            |error| {
                panic!(
                    "{error:#}; root={}; child={}",
                    git_head(&fixture.root),
                    git_head(&fixture.child)
                )
            },
        );

        let wt = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("committed.txt")).unwrap(),
            "source\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "destination\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("staged.txt")).unwrap(),
            "staged\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert!(wt.status().unwrap().index.is_empty());
        assert_eq!(
            wt.tracked_paths(&wt.head().unwrap()).unwrap(),
            vec!["base.txt", "committed.txt"]
        );
    }

    #[test]
    fn squash_merge_restores_conflicts_as_unstaged_markers() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "source\n").unwrap();
        git(&fixture.child, &["add", "base.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "source"]);
        std::fs::write(fixture.root.join("base.txt"), "destination\n").unwrap();

        let result = merge_fixture(&fixture, Some("combined"), false, false, false, true);

        assert!(result.is_err());
        let contents = std::fs::read_to_string(fixture.root.join("base.txt")).unwrap();
        assert!(contents.contains("<<<<<<<"), "{contents}");
        assert!(contents.contains("source"), "{contents}");
        assert!(contents.contains("destination"), "{contents}");
        let wt = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap();
        assert!(wt.status().unwrap().index.is_empty());
        assert!(fixture.child.exists());
        assert!(
            process::Command::new("git")
                .arg("-C")
                .arg(&fixture.root)
                .args(["rev-parse", "refs/stash"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    #[test]
    fn squash_abort_restores_destination_changes_after_a_commit_conflict() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "source\n").unwrap();
        git(&fixture.child, &["add", "base.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "source"]);
        std::fs::write(fixture.root.join("base.txt"), "destination\n").unwrap();
        git(&fixture.root, &["add", "base.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "destination"]);
        std::fs::write(fixture.root.join("pending.txt"), "pending\n").unwrap();
        let error = merge_fixture(&fixture, Some("combined"), false, false, false, false)
            .expect_err("source commits must conflict");

        let project = fixture.project.clone();
        let root = Workspace::new(project.clone(), "root".to_string());
        let wt = root.worktree().unwrap();
        let lock = project.lock("test").unwrap();
        let integration = project.metadata().read().unwrap().workspaces["root"]
            .integration
            .clone()
            .unwrap_or_else(|| panic!("merge stopped before recovery state: {error:#}"));
        assert!(integration.mode.starts_with("merge:stash:"));
        finish_integration_recovery(&project, &root, &wt, &lock, &integration, false, false)
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "destination\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("pending.txt")).unwrap(),
            "pending\n"
        );
        assert!(
            project.metadata().read().unwrap().workspaces["root"]
                .integration
                .is_none()
        );
    }

    #[test]
    fn squash_merge_replays_staged_and_unstaged_changes_to_one_file() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "staged\n").unwrap();
        git(&fixture.child, &["add", "base.txt"]);
        std::fs::write(fixture.child.join("base.txt"), "unstaged\n").unwrap();

        merge_fixture(&fixture, Some("combined"), true, true, false, false).unwrap();

        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "unstaged\n"
        );
        let wt = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap();
        assert!(wt.status().unwrap().index.is_empty());
        assert!(wt.status().unwrap().worktree.is_empty());
    }

    #[test]
    fn squash_merge_can_commit_only_untracked_files() {
        let fixture = inspection_fixture();
        let starting_head = git_head(&fixture.root);
        std::fs::write(fixture.child.join("new.txt"), "untracked\n").unwrap();

        merge_fixture(&fixture, Some("untracked"), false, false, true, false).unwrap();

        assert_ne!(git_head(&fixture.root), starting_head);
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("new.txt")).unwrap(),
            "untracked\n"
        );
        assert!(fixture.child.join("new.txt").exists());
    }

    #[test]
    fn merge_staged_leaves_source_index_changes_unstaged_in_destination() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "staged\n").unwrap();
        git(&fixture.child, &["add", "base.txt"]);
        std::fs::write(fixture.child.join("base.txt"), "unstaged\n").unwrap();

        merge_fixture(&fixture, None, true, false, false, false).unwrap();

        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "staged\n"
        );
        let wt = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap();
        assert!(wt.status().unwrap().index.is_empty());
        assert!(
            wt.status()
                .unwrap()
                .worktree
                .iter()
                .any(|(path, _)| path == std::path::Path::new("base.txt"))
        );
    }

    #[test]
    fn merge_unstaged_does_not_copy_untracked_files() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "tracked\n").unwrap();
        std::fs::write(fixture.child.join("new.txt"), "untracked\n").unwrap();

        merge_fixture(&fixture, None, false, true, false, false).unwrap();

        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "tracked\n"
        );
        assert!(!fixture.root.join("new.txt").exists());
        let status = Workspace::new(fixture.project.clone(), "root".to_string())
            .worktree()
            .unwrap()
            .status()
            .unwrap();
        assert!(status.index.is_empty());
        assert!(
            status
                .worktree
                .iter()
                .any(|(path, _)| path == std::path::Path::new("base.txt"))
        );
    }

    #[test]
    fn merge_remove_rejects_unselected_source_changes_before_committing() {
        let fixture = inspection_fixture();
        let starting_head = git_head(&fixture.root);
        std::fs::write(fixture.child.join("new.txt"), "untracked\n").unwrap();

        assert!(merge_fixture(&fixture, Some("combined"), false, true, false, true).is_err());

        assert_eq!(git_head(&fixture.root), starting_head);
        assert!(fixture.child.join("new.txt").exists());
    }

    #[test]
    fn interactive_merge_includes_unstaged_only_changes() {
        if std::env::var_os("SUBSPACE_UNSTAGED_MERGE_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let mut child = process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::interactive_merge_includes_unstaged_only_changes",
                ])
                .env("SUBSPACE_UNSTAGED_MERGE_TEST", "1")
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .stdin(process::Stdio::piped())
                .stdout(process::Stdio::piped())
                .stderr(process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"y\n").unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("base.txt"), "unstaged\n").unwrap();
        let project =
            Project::new("proj".to_string(), fixture.project.path().to_path_buf()).unwrap();
        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                *meta = fixture.project.metadata().read()?;
                Ok(())
            })
            .unwrap();
        drop(lock);
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("root".to_string()),
            color: ColorChoice::Never,
            interactive: true,
            no_interactive: false,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command: Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: false,
                staged: false,
                unstaged: true,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        };
        let mut out = output::Stdio::stdio(true, Verbosity::Normal);
        cmd_merge(
            &fixture.state,
            &cli,
            &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
            ClientSettings {
                color: false,
                interactive: true,
                verbosity: Verbosity::Normal,
            },
            &mut out,
            "child",
            None,
            false,
            false,
            true,
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("base.txt")).unwrap(),
            "unstaged\n"
        );
    }

    #[test]
    fn interactive_merge_does_not_prompt_to_remove_without_flag() {
        if std::env::var_os("SUBSPACE_MERGE_REMOVAL_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let mut child = process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::interactive_merge_does_not_prompt_to_remove_without_flag",
                ])
                .env("SUBSPACE_MERGE_REMOVAL_TEST", "1")
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .stdin(process::Stdio::piped())
                .stdout(process::Stdio::piped())
                .stderr(process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"y\ny\n").unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("remove proj/child?"));
            return;
        }
        let fixture = inspection_fixture();
        let lock = fixture.project.lock("test").unwrap();
        fixture
            .project
            .metadata()
            .update(&lock, |meta| {
                meta.default = Some("root".to_string());
                Ok(())
            })
            .unwrap();
        drop(lock);
        std::fs::write(fixture.child.join("new.txt"), "new\n").unwrap();
        git(&fixture.child, &["add", "new.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "new"]);
        let project =
            Project::new("proj".to_string(), fixture.project.path().to_path_buf()).unwrap();
        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                *meta = fixture.project.metadata().read()?;
                Ok(())
            })
            .unwrap();
        drop(lock);
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("root".to_string()),
            color: ColorChoice::Never,
            interactive: true,
            no_interactive: false,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command: Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: false,
                staged: false,
                unstaged: false,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        };
        let mut out = output::Stdio::stdio(true, Verbosity::Normal);
        cmd_merge(
            &fixture.state,
            &cli,
            &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
            ClientSettings {
                color: false,
                interactive: true,
                verbosity: Verbosity::Normal,
            },
            &mut out,
            "child",
            None,
            false,
            false,
            false,
            false,
            false,
            false,
        )
        .unwrap();
        assert!(fixture.child.exists());
        assert!(
            project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .contains_key("child")
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("new.txt")).unwrap(),
            "new\n"
        );
    }

    #[test]
    fn empty_squash_of_commits_creates_one_commit_and_clears_recovery_state() {
        if std::env::var_os("SUBSPACE_EMPTY_SQUASH_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::empty_squash_of_commits_creates_one_commit_and_clears_recovery_state",
                ])
                .env("SUBSPACE_EMPTY_SQUASH_TEST", "1")
                .env("HOME", home.path())
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("temporary.txt"), "temporary\n").unwrap();
        git(&fixture.root, &["add", "temporary.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "add temporary"]);
        git(&fixture.root, &["rm", "-q", "temporary.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "remove temporary"]);
        let original_head = git_head(&fixture.child);
        let project =
            Project::new("proj".to_string(), fixture.project.path().to_path_buf()).unwrap();
        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                *meta = fixture.project.metadata().read()?;
                Ok(())
            })
            .unwrap();
        drop(lock);
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("child".to_string()),
            color: ColorChoice::Never,
            interactive: false,
            no_interactive: true,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command: Cmd::Merge {
                source: Some("root".to_string()),
                squash: true,
                message: Some("squashed".to_string()),
                all: true,
                staged: false,
                unstaged: false,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        };
        let mut out = output::Stdio::stdio(true, Verbosity::Normal);
        let result = cmd_merge(
            &fixture.state,
            &cli,
            &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
            ClientSettings {
                color: false,
                interactive: false,
                verbosity: Verbosity::Normal,
            },
            &mut out,
            "root",
            Some(SquashMode::Message("squashed".to_string())),
            true,
            false,
            false,
            false,
            false,
            false,
        );
        result.unwrap();
        assert_ne!(git_head(&fixture.child), original_head);
        git(&fixture.child, &["diff", "--quiet", &original_head, "HEAD"]);
        assert!(
            project.metadata().read().unwrap().workspaces["child"]
                .integration
                .is_none()
        );
        assert!(
            Workspace::new(fixture.project.clone(), "child".to_string())
                .worktree()
                .unwrap()
                .operation_in_progress()
                .is_none()
        );
    }

    #[test]
    fn merge_refuses_to_replace_unfinished_integration() {
        if std::env::var_os("SUBSPACE_INTEGRATION_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::merge_refuses_to_replace_unfinished_integration",
                ])
                .env("SUBSPACE_INTEGRATION_TEST", "1")
                .env("HOME", home.path())
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("new.txt"), "new\n").unwrap();
        git(&fixture.root, &["add", "new.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "new"]);
        let project =
            Project::new("proj".to_string(), fixture.project.path().to_path_buf()).unwrap();
        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                *meta = fixture.project.metadata().read()?;
                meta.workspaces.get_mut("child").unwrap().integration = Some(IntegrationState {
                    original_base: None,
                    target: None,
                    mode: "merge".to_string(),
                    squash: Some(SquashMode::Message("unfinished".to_string())),
                });
                Ok(())
            })
            .unwrap();
        drop(lock);
        let cli = Cli {
            project_name: Some("proj".to_string()),
            project_scope: false,
            workspace_name: Some("child".to_string()),
            color: ColorChoice::Never,
            interactive: false,
            no_interactive: true,
            quiet: false,
            verbose: false,
            json: true,
            preview: false,
            command: Cmd::Merge {
                source: Some("root".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: false,
                unstaged: false,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        };
        let mut out = output::Stdio::stdio(true, Verbosity::Normal);
        assert!(
            cmd_merge(
                &fixture.state,
                &cli,
                &HookRunner::new(Default::default(), subspace::hook::Stdout::Diagnostic),
                ClientSettings {
                    color: false,
                    interactive: false,
                    verbosity: Verbosity::Normal
                },
                &mut out,
                "root",
                None,
                true,
                false,
                false,
                false,
                false,
                false
            )
            .is_err()
        );
        assert_eq!(
            project.metadata().read().unwrap().workspaces["child"]
                .integration
                .as_ref()
                .unwrap()
                .squash
                .as_ref(),
            Some(&SquashMode::Message("unfinished".to_string()))
        );
        assert!(!fixture.child.join("new.txt").exists());
    }

    #[test]
    fn merge_selects_the_source_stack_or_the_common_ancestor() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("parent.txt"), "parent\n").unwrap();
        git(&fixture.root, &["add", "parent.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "parent"]);
        let parent_tip = git_head(&fixture.root);
        let stacked = fixture.project.worktrees_path().join("stacked");
        git(
            &fixture.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "stacked",
                stacked.to_str().unwrap(),
            ],
        );
        std::fs::write(stacked.join("source.txt"), "source\n").unwrap();
        git(&stacked, &["add", "source.txt"]);
        git(&stacked, &["commit", "-q", "-m", "source"]);
        let source_tip = git_head(&stacked);
        let lock = fixture.project.lock("test").unwrap();
        fixture
            .project
            .metadata()
            .update(&lock, |meta| {
                meta.workspaces.insert(
                    "stacked".to_string(),
                    WorkspaceMeta {
                        parent: Some(ParentEdge {
                            name: "root".to_string(),
                            base: Sha::from_hex(&parent_tip).unwrap(),
                        }),
                        branch: Some("stacked".to_string()),
                        integration: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        drop(lock);
        let child = Workspace::new(fixture.project.clone(), "child".to_string());
        let wt = child.worktree().unwrap();
        let source = Sha::from_hex(&source_tip).unwrap();
        let edge = fixture.project.metadata().read().unwrap().workspaces["stacked"]
            .parent
            .clone()
            .unwrap();
        let missing = merge_commits(&wt, &wt.head().unwrap(), &source, None, false).unwrap_err();
        assert!(missing.to_string().contains("use --all"));
        let (full, _, common) =
            merge_commits(&wt, &wt.head().unwrap(), &source, Some(&edge), true).unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(full[1], source);
        assert_ne!(common, edge.base);
        let (selected, _, anchor) =
            merge_commits(&wt, &wt.head().unwrap(), &source, Some(&edge), false).unwrap();
        assert_eq!(selected, vec![source]);
        assert_eq!(anchor, edge.base);
        let lock = fixture.project.lock("test").unwrap();
        let result = wt.stage_commits_captured(&lock, &selected).unwrap();
        assert!(result.status.success());
        let result = wt.create_commit_captured(&lock, "squash").unwrap();
        assert!(result.status.success());
        assert!(fixture.child.join("source.txt").exists());
        assert!(!fixture.child.join("parent.txt").exists());
    }

    #[test]
    fn integration_preview_reports_a_clean_merge_and_requested_unstaged_paths() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("dirty.txt"), "dirty\n").unwrap();
        let value = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: false,
                unstaged: true,
                untracked: true,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert!(value["plan"]["effects"].is_object());
        assert!(value["plan"]["warnings"].is_array());
        assert!(value["plan"]["confirmation"].is_string());
        assert!(value["plan"].get("token").is_none());
        assert_eq!(value["plan"]["dropped_commits"], json!([]));
        assert_eq!(value["plan"]["overlap_paths"], json!([]));
        assert_eq!(value["plan"]["requested_unstaged_paths"], json!([]));
        assert_eq!(
            value["plan"]["requested_untracked_paths"],
            json!(["dirty.txt"])
        );
    }

    #[test]
    fn integration_preview_reports_a_clean_rebase_and_not_a_stopped_rebase() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("child.txt"), "child\n").unwrap();
        git(&fixture.child, &["add", "."]);
        git(&fixture.child, &["commit", "-q", "-m", "child"]);
        let value = integration_document(
            &fixture,
            "child",
            Cmd::Rebase {
                base: Some("root".to_string()),
                interactive: false,
                autosquash: false,
                all: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(value["plan"]["stopped"], false);
        assert_eq!(value["plan"]["effects"]["autosquash"], false);
        assert_eq!(value["plan"]["anchors"].as_array().unwrap().len(), 1);
        assert_eq!(value["plan"]["applied_commits"], json!([]));
    }

    #[test]
    fn integration_preview_autosquash_includes_local_commits_without_a_base_move() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("child.txt"), "child\n").unwrap();
        git(&fixture.child, &["add", "child.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child work"]);
        let value = integration_document(
            &fixture,
            "child",
            Cmd::Rebase {
                base: None,
                interactive: false,
                autosquash: true,
                all: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(value["plan"]["effects"]["autosquash"], true);
        assert_eq!(
            value["plan"]["applied_commits"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn integration_preview_reports_staged_and_untracked_merge_paths() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("staged.txt"), "staged\n").unwrap();
        git(&fixture.child, &["add", "staged.txt"]);
        std::fs::write(fixture.child.join("dirty.txt"), "dirty\n").unwrap();
        let value = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: true,
                unstaged: false,
                untracked: true,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(
            value["plan"]["requested_staged_paths"],
            json!(["staged.txt"])
        );
        assert_eq!(value["plan"]["requested_unstaged_paths"], json!([]));
        assert_eq!(
            value["plan"]["requested_untracked_paths"],
            json!(["dirty.txt"])
        );
    }

    #[test]
    fn integration_preview_keeps_matching_merge_patches() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("same.txt"), "same\n").unwrap();
        git(&fixture.root, &["add", "same.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "parent patch"]);
        std::fs::write(fixture.child.join("same.txt"), "same\n").unwrap();
        git(&fixture.child, &["add", "same.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child patch"]);
        let value = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: false,
                unstaged: false,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(value["plan"]["dropped_commits"], json!([]));
        assert_eq!(
            value["plan"]["applied_commits"].as_array().unwrap().len(),
            1
        );
        assert_eq!(value["plan"]["overlap_paths"], json!(["same.txt"]));
        assert_eq!(value["plan"]["requested_unstaged_paths"], json!([]));
    }

    #[test]
    fn integration_preview_selects_merge_commits_on_the_edge() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.child.join("child.txt"), "child\n").unwrap();
        git(&fixture.child, &["add", "child.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child change"]);
        std::fs::write(fixture.root.join("parent.txt"), "parent\n").unwrap();
        git(&fixture.root, &["add", "parent.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "parent change"]);
        let parent_head = git_head(&fixture.root);
        git(
            &fixture.child,
            &["merge", "--no-ff", &parent_head, "-m", "merged parent"],
        );
        let merge = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: false,
                staged: false,
                unstaged: false,
                untracked: false,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(merge["plan"]["dropped_commits"], json!([]));
        assert_eq!(
            merge["plan"]["applied_commits"].as_array().unwrap().len(),
            3
        );

        std::fs::write(fixture.root.join("next.txt"), "next\n").unwrap();
        git(&fixture.root, &["add", "next.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "next change"]);
        let rebase = integration_document(
            &fixture,
            "child",
            Cmd::Rebase {
                base: Some("root".to_string()),
                interactive: false,
                autosquash: false,
                all: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(rebase["plan"]["dropped_commits"], json!([]));
        assert_eq!(
            rebase["plan"]["applied_commits"].as_array().unwrap().len(),
            3
        );
    }

    #[test]
    fn integration_preview_reports_source_untracked_over_destination_tracked() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("collision.txt"), "tracked\n").unwrap();
        git(&fixture.root, &["add", "collision.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "tracked collision"]);
        std::fs::write(fixture.child.join("collision.txt"), "untracked\n").unwrap();
        let value = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: false,
                unstaged: false,
                untracked: true,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(
            value["plan"]["untracked_collisions"],
            json!(["collision.txt"])
        );
        assert_eq!(value["plan"]["requested_unstaged_paths"], json!([]));
        assert_eq!(
            value["plan"]["requested_untracked_paths"],
            json!(["collision.txt"])
        );
    }

    #[test]
    fn integration_preview_keeps_matching_rebase_patches_and_committed_overlap() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("same.txt"), "same\n").unwrap();
        git(&fixture.root, &["add", "same.txt"]);
        git(&fixture.root, &["commit", "-q", "-m", "parent patch"]);
        std::fs::write(fixture.child.join("same.txt"), "same\n").unwrap();
        git(&fixture.child, &["add", "same.txt"]);
        git(&fixture.child, &["commit", "-q", "-m", "child patch"]);
        let value = integration_document(
            &fixture,
            "child",
            Cmd::Rebase {
                base: Some("root".to_string()),
                interactive: false,
                autosquash: false,
                all: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(value["plan"]["dropped_commits"], json!([]));
        assert_eq!(
            value["plan"]["applied_commits"].as_array().unwrap().len(),
            1
        );
        assert_eq!(value["plan"]["changed_paths"], json!(["same.txt"]));
        assert_eq!(value["plan"]["overlap_paths"], json!(["same.txt"]));
    }

    #[test]
    fn recovery_rejects_the_wrong_operation() {
        for (mode, expected, actual) in [
            ("merge", "rebase", "merge"),
            ("rebase:interactive=false,all=false", "merge", "rebase"),
        ] {
            let integration = IntegrationState {
                original_base: None,
                target: None,
                mode: mode.to_string(),
                squash: None,
            };
            assert!(require_recovery_operation(&integration, actual).is_ok());
            let error = require_recovery_operation(&integration, expected).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("stopped operation is a {actual}"))
            );
        }
    }

    #[test]
    fn rebase_recovery_keeps_state_after_a_second_conflict() {
        let fixture = inspection_fixture();
        start_conflicted_rebase(&fixture, true);
        git(&fixture.child, &["add", "first.txt"]);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "child".to_string());
        let worktree = Worktree::get(&fixture.child).unwrap();
        let integration = fixture
            .project
            .metadata()
            .read()
            .unwrap()
            .workspaces
            .get("child")
            .unwrap()
            .integration
            .clone()
            .unwrap();
        let error = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            true,
            false,
        )
        .unwrap_err();
        drop(lock);
        assert!(error.to_string().contains("git rebase failed"), "{error:#}");
        assert!(matches!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .get("child")
                .unwrap()
                .integration,
            Some(_)
        ));
        assert!(matches!(
            Worktree::get(&fixture.child)
                .unwrap()
                .operation_in_progress(),
            Some(InProgressOperation::Rebase { .. })
        ));
    }

    #[test]
    fn rebase_recovery_keeps_state_when_abort_fails() {
        let fixture = inspection_fixture();
        start_conflicted_rebase(&fixture, false);
        git(&fixture.child, &["rebase", "--abort"]);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "child".to_string());
        let worktree = Worktree::get(&fixture.child).unwrap();
        let integration = fixture
            .project
            .metadata()
            .read()
            .unwrap()
            .workspaces
            .get("child")
            .unwrap()
            .integration
            .clone()
            .unwrap();
        let error = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            false,
            false,
        )
        .unwrap_err();
        drop(lock);
        assert!(error.to_string().contains("git rebase failed"), "{error:#}");
        assert!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .get("child")
                .unwrap()
                .integration
                .is_some()
        );
    }

    #[test]
    fn rebase_force_abort_clears_state_after_git_abort() {
        let fixture = inspection_fixture();
        start_conflicted_rebase(&fixture, false);
        git(&fixture.child, &["rebase", "--abort"]);
        let original_head = git_head(&fixture.child);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "child".to_string());
        let worktree = workspace.worktree().unwrap();
        let before = fixture.project.metadata().read().unwrap();
        let entry = before.workspaces.get("child").unwrap();
        let integration = entry.integration.clone().unwrap();
        let original_parent = entry.parent.clone();
        drop(before);
        let recovery = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            false,
            true,
        )
        .unwrap();
        assert_eq!(recovery.outcome, "aborted");
        let after = fixture.project.metadata().read().unwrap();
        let entry = after.workspaces.get("child").unwrap();
        assert!(entry.integration.is_none());
        assert_eq!(entry.parent, original_parent);
        assert_eq!(git_head(&fixture.child), original_head);
    }

    #[test]
    fn merge_recovery_continues_a_stored_merge() {
        let fixture = inspection_fixture();
        start_conflicted_merge(&fixture);
        std::fs::write(fixture.root.join("merge.txt"), "resolved\n").unwrap();
        git(&fixture.root, &["add", "merge.txt"]);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "root".to_string());
        let worktree = Worktree::get(&fixture.root).unwrap();
        let integration = fixture
            .project
            .metadata()
            .read()
            .unwrap()
            .workspaces
            .get("root")
            .unwrap()
            .integration
            .clone()
            .unwrap();
        let recovery = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            true,
            false,
        )
        .unwrap();
        assert_eq!(recovery.operation, "merge");
        assert_eq!(recovery.outcome, "continued");
        assert!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .get("root")
                .unwrap()
                .integration
                .is_none()
        );
    }

    #[test]
    fn merge_recovery_keeps_state_when_abort_fails() {
        let fixture = inspection_fixture();
        start_conflicted_merge(&fixture);
        git(&fixture.root, &["cherry-pick", "--abort"]);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "root".to_string());
        let worktree = Worktree::get(&fixture.root).unwrap();
        let integration = fixture
            .project
            .metadata()
            .read()
            .unwrap()
            .workspaces
            .get("root")
            .unwrap()
            .integration
            .clone()
            .unwrap();
        let error = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            false,
            false,
        )
        .unwrap_err();
        drop(lock);
        assert!(error.to_string().contains("git merge failed"), "{error:#}");
        assert!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .get("root")
                .unwrap()
                .integration
                .is_some()
        );
    }

    #[test]
    fn merge_force_abort_clears_state_after_git_abort() {
        let fixture = inspection_fixture();
        start_conflicted_merge(&fixture);
        git(&fixture.root, &["cherry-pick", "--abort"]);
        let original_head = git_head(&fixture.root);

        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "root".to_string());
        let worktree = workspace.worktree().unwrap();
        let integration = fixture
            .project
            .metadata()
            .read()
            .unwrap()
            .workspaces
            .get("root")
            .unwrap()
            .integration
            .clone()
            .unwrap();
        let recovery = finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            false,
            true,
        )
        .unwrap();
        assert_eq!(recovery.outcome, "aborted");
        assert!(
            fixture.project.metadata().read().unwrap().workspaces["root"]
                .integration
                .is_none()
        );
        assert_eq!(git_head(&fixture.root), original_head);
    }

    #[test]
    fn force_abort_still_aborts_an_active_merge() {
        let fixture = inspection_fixture();
        start_conflicted_merge(&fixture);
        let lock = fixture.project.lock("test").unwrap();
        let workspace = Workspace::new(fixture.project.clone(), "root".to_string());
        let worktree = workspace.worktree().unwrap();
        let integration = fixture.project.metadata().read().unwrap().workspaces["root"]
            .integration
            .clone()
            .unwrap();
        finish_integration_recovery(
            &fixture.project,
            &workspace,
            &worktree,
            &lock,
            &integration,
            false,
            true,
        )
        .unwrap();
        assert!(worktree.operation_in_progress().is_none());
        assert!(
            fixture.project.metadata().read().unwrap().workspaces["root"]
                .integration
                .is_none()
        );
    }

    #[test]
    fn force_abort_without_stored_state_is_a_noop() {
        let fixture = inspection_fixture();
        let original_head = git_head(&fixture.root);
        for operation in ["merge", "rebase"] {
            let cli = Cli::parse_from([
                "subspace",
                "--project",
                "proj",
                "--workspace",
                "root",
                operation,
                "--abort",
                "--force",
            ]);
            let mut out = output::Stdio::stdio(true, Verbosity::Normal);
            cmd_integration_recovery(
                &fixture.state,
                &cli,
                &HookRunner::new(Default::default(), HookStdout::Diagnostic),
                &mut out,
                operation,
                false,
                true,
            )
            .unwrap();
        }
        assert_eq!(git_head(&fixture.root), original_head);
    }

    #[test]
    fn integration_preview_reports_untracked_collisions() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("collision.txt"), "root\n").unwrap();
        std::fs::write(fixture.child.join("collision.txt"), "child\n").unwrap();
        let value = integration_document(
            &fixture,
            "root",
            Cmd::Merge {
                source: Some("child".to_string()),
                squash: false,
                message: None,
                all: true,
                staged: false,
                unstaged: true,
                untracked: true,
                remove: false,
                delete_branch: false,
                resume: false,
                abort: false,
                force: false,
            },
        );
        assert_eq!(
            value["plan"]["untracked_collisions"],
            json!(["collision.txt"])
        );
    }

    #[test]
    fn workspace_inspection_reports_rewritten_parent() {
        let fixture = inspection_fixture();
        std::fs::write(fixture.root.join("base.txt"), "rewritten\n").unwrap();
        git(&fixture.root, &["add", "base.txt"]);
        git(
            &fixture.root,
            &["commit", "-q", "--amend", "-m", "rewritten"],
        );
        let meta = fixture.project.metadata().read().unwrap();
        assert!(
            Workspace::get(&fixture.project, "child")
                .unwrap()
                .info(&meta)
                .unwrap()
                .parent
                .unwrap()
                .rewritten
        );
        let value = inspection_document(
            &fixture,
            Cmd::Inspect {
                target: InspectTarget::Workspace,
            },
        );
        assert_eq!(value["status"]["parent"]["rewritten"], true);
    }

    #[test]
    fn workspace_inspection_reports_identity_and_omits_content_and_patches() {
        let fixture = inspection_fixture();
        let value = inspection_document(
            &fixture,
            Cmd::Inspect {
                target: InspectTarget::Workspace,
            },
        );
        assert_eq!(value["project"], "proj");
        assert_eq!(value["name"], "child");
        assert!(value.get("parent").is_some());
        assert!(value.get("note_path").is_none());
        assert!(value.get("patch").is_none());
        assert!(value.get("diff").is_none());
    }

    #[test]
    fn project_inspection_reports_settings_and_repair_state() {
        let fixture = inspection_fixture();
        let value = inspection_document(
            &fixture,
            Cmd::Inspect {
                target: InspectTarget::Project,
            },
        );
        let meta = fixture.project.metadata().read().unwrap();
        assert_eq!(meta.default.as_deref(), Some("child"));
        assert_eq!(meta.branch_prefix.as_deref(), Some("topic"));
        assert!(value.get("repair").is_some());
        assert_eq!(value["repair"]["pruned"], json!([]));
        assert_eq!(value["repair"]["reparented"], json!([]));
    }

    #[test]
    fn machine_capabilities_report_the_action_contract() {
        let value = to_value(&machine_capabilities());
        assert_eq!(value["protocol"], "subspace-json");
        assert_eq!(value["version"], 2);
        let features = value["features"].as_array().unwrap();
        assert!(features.contains(&json!("action-contract")));
        assert!(features.contains(&json!("direct-mutation")));
        assert!(features.contains(&json!("mutation-preview")));
        assert!(value["groups"]["commands"].as_array().unwrap().is_empty());
        assert!(value["actions"]["inspectWorkspace"].is_object());
        for action in ["mergePreview", "merge"] {
            assert_eq!(
                value["actions"][action]["fields"],
                json!([
                    "mergeSource",
                    "squash",
                    "message",
                    "all",
                    "staged",
                    "unstaged",
                    "untracked",
                    "remove",
                    "deleteBranch"
                ])
            );
        }
        assert!(value["groups"].get("comments").is_none());
        for action in [
            "notePath",
            "noteShow",
            "noteCreate",
            "commentList",
            "feedbackAdd",
            "instructionAdd",
        ] {
            assert!(value["actions"].get(action).is_none());
        }
        assert!(value["actions"].get("git").is_none());
        for action in value["actions"].as_object().unwrap().values() {
            for field in [
                "description",
                "group",
                "effect",
                "fields",
                "required",
                "constraints",
                "arguments",
                "result",
            ] {
                assert!(action.get(field).is_some(), "action has no {field}");
            }
        }
    }

    #[test]
    fn machine_read_actions_cover_inspection() {
        for argv in [
            ["subspace", "inspect", "workspace"].as_slice(),
            ["subspace", "inspect", "project"].as_slice(),
        ] {
            assert!(
                json_supported(&Cli::parse_from(argv).command),
                "missing read action: {argv:?}"
            );
        }
    }

    /// Every operation the Pi tool can call, as the argv that selects it.
    const TOOL_OPERATIONS: &[&[&str]] = &[
        &["subspace", "capabilities"],
        &["subspace", "current"],
        &["subspace", "path"],
        &["subspace", "root"],
        &["subspace", "parent"],
        &["subspace", "children"],
        &["subspace", "siblings"],
        &["subspace", "default"],
        &["subspace", "branch-prefix"],
        &["subspace", "workspace-branch"],
        &["subspace", "list"],
        &["subspace", "show"],
        &["subspace", "inspect", "workspace"],
        &["subspace", "inspect", "project"],
        &["subspace", "tree"],
        &["subspace", "diff"],
        &["subspace", "log"],
        &["subspace", "commits"],
        &["subspace", "project", "current"],
        &["subspace", "project", "list"],
        &["subspace", "project", "remove", "tide"],
        &["subspace", "project", "rename", "tide", "flow"],
        &["subspace", "project", "move", "tide", "/p"],
        &["subspace", "project", "clone", "git@host:tide.git"],
        &["subspace", "project", "init", "/p/tide"],
        &["subspace", "add", "work"],
        &["subspace", "branch", "work"],
        &["subspace", "clone", "work"],
        &["subspace", "remove", "work"],
        &["subspace", "rename", "work", "next"],
        &["subspace", "repair"],
        &["subspace", "merge", "work"],
        &["subspace", "rebase"],
        &["subspace", "merge", "--continue"],
        &["subspace", "merge", "--abort"],
        &["subspace", "rebase", "--continue"],
        &["subspace", "rebase", "--abort"],
        &["subspace", "snapshot"],
        &["subspace", "snapshot", "create"],
        &["subspace", "snapshot", "list"],
        &["subspace", "snapshot", "restore", "work.tar"],
    ];

    /// Every operation the tool omits, with the rejection code that JSON mode gives it.
    const OMITTED_OPERATIONS: &[(&[&str], &str)] =
        &[(&["subspace", "rebase", "-i"], "unsupported")];

    fn recovery_form(resume: bool, abort: bool) -> &'static str {
        if resume {
            " --continue"
        } else if abort {
            " --abort"
        } else {
            ""
        }
    }

    /// The name of the operation that `cmd` selects: its subcommand path, and the flag that splits
    /// an interactive form from a plain one. The JSON matrix keys its rows on this name, so one row
    /// covers one operation and no operation gets two rows.
    fn operation_form(cmd: &Cmd) -> String {
        match cmd {
            Cmd::Capabilities => "capabilities".to_string(),
            Cmd::Current => "current".to_string(),
            Cmd::Path => "path".to_string(),
            Cmd::Root => "root".to_string(),
            Cmd::Parent => "parent".to_string(),
            Cmd::Children => "children".to_string(),
            Cmd::Siblings => "siblings".to_string(),
            Cmd::Default { .. } => "default".to_string(),
            Cmd::BranchPrefix { .. } => "branch-prefix".to_string(),
            Cmd::WorkspaceBranch { .. } => "workspace-branch".to_string(),
            Cmd::List { .. } => "list".to_string(),
            Cmd::Show => "show".to_string(),
            Cmd::Inspect { target } => format!(
                "inspect {}",
                match target {
                    InspectTarget::Workspace => "workspace",
                    InspectTarget::Project => "project",
                }
            ),
            Cmd::Tree => "tree".to_string(),
            Cmd::Diff { .. } => "diff".to_string(),
            Cmd::Log { .. } => "log".to_string(),
            Cmd::Commits { .. } => "commits".to_string(),
            Cmd::Add { .. } => "add".to_string(),
            Cmd::Branch { .. } => "branch".to_string(),
            Cmd::Clone { .. } => "clone".to_string(),
            Cmd::Remove { .. } => "remove".to_string(),
            Cmd::Rename { .. } => "rename".to_string(),
            Cmd::Repair { .. } => "repair".to_string(),
            Cmd::Merge { resume, abort, .. } => format!("merge{}", recovery_form(*resume, *abort)),
            Cmd::Rebase {
                interactive,
                resume,
                abort,
                ..
            } => {
                format!(
                    "rebase{}{}",
                    if *interactive { " -i" } else { "" },
                    recovery_form(*resume, *abort)
                )
            }
            Cmd::Project { action } => format!(
                "project {}",
                match action {
                    ProjectAction::Current => "current",
                    ProjectAction::List => "list",
                    ProjectAction::Remove { .. } => "remove",
                    ProjectAction::Rename { .. } => "rename",
                    ProjectAction::Move { .. } => "move",
                    ProjectAction::Clone { .. } => "clone",
                    ProjectAction::Init { .. } => "init",
                }
            ),
            Cmd::Snapshot { action } => match action {
                None => "snapshot".to_string(),
                Some(SnapshotAction::Create { .. }) => "snapshot create".to_string(),
                Some(SnapshotAction::List) => "snapshot list".to_string(),
                Some(SnapshotAction::Restore { .. }) => "snapshot restore".to_string(),
            },
        }
    }

    /// The matrix names that one clap leaf demands: its own path, plus the interactive form when
    /// the leaf carries an `interactive` argument.
    fn expected_forms(path: &str, leaf: &clap::Command) -> Vec<String> {
        let mut forms = vec![path.to_string()];
        if leaf
            .get_arguments()
            .any(|a| a.get_id().as_str().ends_with("interactive"))
        {
            forms.push(format!("{path} -i"));
        }
        if path == "merge" || path == "rebase" {
            forms.push(format!("{path} --continue"));
            forms.push(format!("{path} --abort"));
        }
        forms
    }

    /// Every command form that the clap tree accepts, as the matrix names it. A parent that parses
    /// on its own, such as `snapshot`, contributes its own name next to its children.
    fn clap_leaf_forms(prefix: &str, command: &clap::Command) -> Vec<String> {
        let mut forms = Vec::new();
        for sub in command.get_subcommands() {
            let path = if prefix.is_empty() {
                sub.get_name().to_string()
            } else {
                format!("{prefix} {}", sub.get_name())
            };
            if sub.get_subcommands().next().is_none() {
                forms.extend(expected_forms(&path, sub));
                continue;
            }
            if !sub.is_subcommand_required_set() {
                forms.extend(expected_forms(&path, sub));
            }
            forms.extend(clap_leaf_forms(&path, sub));
        }
        forms
    }

    #[test]
    /// The JSON matrix: each tool operation has a machine result, each omitted operation has its
    /// rejection code, and no operation sits in both lists or twice in one.
    fn json_matrix_covers_every_operation_once() {
        let mut forms: BTreeMap<String, &str> = BTreeMap::new();
        for argv in TOOL_OPERATIONS {
            let cli = Cli::parse_from(*argv);
            assert!(
                json_supported(&cli.command),
                "{argv:?} has no machine result"
            );
            let form = operation_form(&cli.command);
            assert!(
                forms.insert(form.clone(), "tool").is_none(),
                "{form} appears more than once in the matrix"
            );
        }
        for (argv, code) in OMITTED_OPERATIONS {
            let cli = Cli::parse_from(*argv);
            assert!(
                !json_supported(&cli.command),
                "{argv:?} must have no machine result"
            );
            assert_eq!(
                json_rejection(&cli.command).0,
                *code,
                "{argv:?} gives the wrong rejection code"
            );
            let form = operation_form(&cli.command);
            assert!(
                forms.insert(form.clone(), "omitted").is_none(),
                "{form} appears more than once in the matrix"
            );
        }
        for expected in clap_leaf_forms("", &Cli::command()) {
            assert!(
                forms.contains_key(&expected),
                "the matrix misses the {expected} command form"
            );
        }
    }

    #[test]
    fn cli_command_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn recovery_flags_select_an_operation_without_its_normal_arguments() {
        for operation in ["merge", "rebase"] {
            for flag in ["--continue", "--abort"] {
                assert!(Cli::try_parse_from(["subspace", operation, flag]).is_ok());
            }
            assert!(Cli::try_parse_from(["subspace", operation, "--abort", "--force"]).is_ok());
            assert!(Cli::try_parse_from(["subspace", operation, "--continue", "--force"]).is_err());
            assert!(Cli::try_parse_from(["subspace", operation, "--force"]).is_err());
        }
        for argv in [
            vec!["subspace", "merge"],
            vec!["subspace", "merge", "work", "--continue"],
            vec!["subspace", "merge", "--continue", "--abort"],
            vec!["subspace", "merge", "--abort", "--remove"],
            vec!["subspace", "rebase", "root", "--continue"],
            vec!["subspace", "rebase", "--abort", "--all"],
            vec!["subspace", "rebase", "--continue", "--abort"],
        ] {
            assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
        }
        assert!(Cli::try_parse_from(["subspace", "integration", "continue"]).is_err());
    }

    #[test]
    fn rebase_parses_an_optional_base_and_its_flags() {
        let bare = Cli::parse_from(["subspace", "rebase"]);
        match &bare.command {
            Cmd::Rebase {
                base,
                interactive,
                all,
                ..
            } => {
                assert_eq!(*base, None);
                assert!(!interactive);
                assert!(!all);
            }
            _ => panic!("expected a rebase command"),
        }

        let named = Cli::parse_from([
            "subspace",
            "rebase",
            "-i",
            "@parent",
            "--all",
            "--autosquash",
        ]);
        match &named.command {
            Cmd::Rebase {
                base,
                interactive,
                autosquash,
                all,
                ..
            } => {
                assert_eq!(base.as_deref(), Some("@parent"));
                assert!(interactive);
                assert!(*autosquash);
                assert!(all);
            }
            _ => panic!("expected a rebase command"),
        }
        assert!(Cli::try_parse_from(["subspace", "rebase", "--continue", "--autosquash"]).is_err());
    }

    #[test]
    fn removed_commands_are_rejected() {
        for command in ["note", "comment", "feedback", "instruction"] {
            assert!(Cli::try_parse_from(["subspace", command]).is_err());
        }
        for action in ["add", "import"] {
            assert!(Cli::try_parse_from(["subspace", "project", action]).is_err());
        }
        assert!(Cli::try_parse_from(["subspace", "config", "path"]).is_err());
        assert!(Cli::try_parse_from(["subspace", "config", "show", "settings"]).is_err());
        assert!(Cli::try_parse_from(["subspace", "config", "apply"]).is_err());
        assert!(Cli::try_parse_from(["subspace", "config", "show", "env"]).is_err());
        assert!(Cli::try_parse_from(["subspace", "exec", "work", "--", "true"]).is_err());
    }

    #[test]
    fn git_command_is_removed() {
        assert!(Cli::try_parse_from(["subspace", "git", "status"]).is_err());
    }

    /// Parses `argv` and returns its CLI and trailing Git arguments.
    fn trailing(argv: &[&str]) -> (Cli, Vec<String>) {
        let cli = Cli::parse_from(argv);
        let args = match &cli.command {
            Cmd::Diff { args, .. } | Cmd::Log { args, .. } | Cmd::Commits { args, .. } => {
                args.clone()
            }
            _ => panic!("expected a Git passthrough command"),
        };
        (cli, args)
    }

    /// The git color argument and the other git arguments that `argv` resolves to, as `cmd_diff`
    /// and `cmd_log` build them.
    fn passthrough(argv: &[&str]) -> (String, Vec<String>) {
        passthrough_mode(argv, false)
    }

    /// Like [`passthrough`], but resolves the color as `cmd_diff` and `cmd_log` do in JSON mode.
    fn passthrough_mode(argv: &[&str], json: bool) -> (String, Vec<String>) {
        let (cli, args) = trailing(argv);
        let (settings, rest) = take_passthrough_color(cli.settings(false, false), json, &args);
        (git_color_arg(settings), rest)
    }

    #[test]
    fn commits_passes_the_git_patch_flag_after_the_separator() {
        let (cli, args) = trailing(&["subspace", "commits", "--", "-p"]);
        assert!(!cli.project_scope);
        assert_eq!(args, ["-p"]);
    }

    #[test]
    fn clap_leaves_a_color_written_after_a_git_flag_in_the_trailing_arguments() {
        let (cli, args) = trailing(&["subspace", "diff", "--parent", "--stat", "--color", "never"]);
        assert!(matches!(cli.color, ColorChoice::Auto));
        assert_eq!(args, ["--stat", "--color", "never"]);
    }

    #[test]
    fn a_trailing_color_is_taken_in_both_forms_and_never_reaches_git() {
        let cases: [&[&str]; 4] = [
            &["subspace", "diff", "--parent", "--stat", "--color", "never"],
            &["subspace", "diff", "--parent", "--stat", "--color=never"],
            &["subspace", "log", "--parent", "--stat", "--color", "never"],
            &["subspace", "log", "--parent", "--stat", "--color=never"],
        ];
        for argv in cases {
            let (color, rest) = passthrough(argv);
            assert_eq!(color, "--color=never", "{argv:?}");
            assert_eq!(rest, ["--stat"], "{argv:?}");
        }
    }

    #[test]
    fn the_last_trailing_color_wins_over_an_earlier_one_and_the_global_flag() {
        let (color, rest) = passthrough(&[
            "subspace",
            "--color",
            "never",
            "diff",
            "--parent",
            "--stat",
            "--color",
            "never",
            "--color=always",
        ]);
        assert_eq!(color, "--color=always");
        assert_eq!(rest, ["--stat"]);
    }

    #[test]
    fn a_color_value_only_git_knows_is_left_for_git() {
        let (color, rest) = passthrough(&[
            "subspace",
            "--color",
            "always",
            "diff",
            "--parent",
            "--stat",
            "--color=true",
        ]);
        assert_eq!(color, "--color=always");
        assert_eq!(rest, ["--stat", "--color=true"]);
    }

    #[test]
    fn a_bare_color_and_the_token_after_it_are_left_for_git() {
        let (color, rest) = passthrough(&[
            "subspace", "--color", "always", "diff", "--stat", "--color", "HEAD~1",
        ]);
        assert_eq!(color, "--color=always");
        assert_eq!(rest, ["--stat", "--color", "HEAD~1"]);

        let (_, rest) = passthrough(&["subspace", "diff", "--parent", "--stat", "--color"]);
        assert_eq!(rest, ["--stat", "--color"]);
    }

    #[test]
    fn derive_clone_name_takes_the_last_segment_without_the_git_suffix() {
        assert_eq!(derive_clone_name("https://host/owner/repo.git"), "repo");
        assert_eq!(derive_clone_name("git@host:owner/repo.git"), "repo");
        assert_eq!(derive_clone_name("https://host/owner/repo/"), "repo");
        assert_eq!(derive_clone_name("repo"), "repo");
    }

    /// Runs a git command in `cwd` and asserts that it succeeds.
    fn git(cwd: &Path, args: &[&str]) {
        let status = process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.email=test@test", "-c", "user.name=test"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn test_channel() -> output::Channel<Vec<u8>, Vec<u8>, Vec<u8>> {
        output::Channel::new(Vec::new(), Vec::new(), Vec::new(), true, Verbosity::Normal)
    }

    fn one_document(channel: output::Channel<Vec<u8>, Vec<u8>, Vec<u8>>) -> serde_json::Value {
        let machine = String::from_utf8(channel.into_machine()).unwrap();
        let lines: Vec<&str> = machine.trim().lines().collect();
        assert_eq!(lines.len(), 1);
        serde_json::from_str(lines[0]).unwrap()
    }

    struct RemovalFixture {
        _dir: tempfile::TempDir,
        project: Project,
        root: PathBuf,
        parent: Workspace,
        child: Workspace,
    }

    fn removal_fixture() -> RemovalFixture {
        let dir = tempfile::tempdir().unwrap();
        let project = Project::with_dirs(
            "remove-test".to_string(),
            dir.path().join("project"),
            dir.path().join("config"),
            dir.path().join("state"),
        );
        let worktrees = project.worktrees_path();
        std::fs::create_dir_all(&worktrees).unwrap();
        let root = worktrees.join("root");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        let root_head = git_head(&root);

        let parent_path = worktrees.join("parent");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "parent",
                parent_path.to_str().unwrap(),
                "HEAD",
            ],
        );
        let parent_head = git_head(&parent_path);
        let child_path = worktrees.join("child");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "child",
                child_path.to_str().unwrap(),
                "HEAD",
            ],
        );

        let lock = project.lock("test").unwrap();
        project
            .metadata()
            .update(&lock, |meta| {
                meta.workspaces
                    .insert("root".to_string(), WorkspaceMeta::default());
                meta.workspaces.insert(
                    "parent".to_string(),
                    WorkspaceMeta {
                        parent: Some(ParentEdge {
                            name: "root".to_string(),
                            base: Sha::from_hex(&root_head).unwrap(),
                        }),
                        branch: Some("parent".to_string()),
                        integration: None,
                    },
                );
                meta.workspaces.insert(
                    "child".to_string(),
                    WorkspaceMeta {
                        parent: Some(ParentEdge {
                            name: "parent".to_string(),
                            base: Sha::from_hex(&parent_head).unwrap(),
                        }),
                        branch: Some("child".to_string()),
                        integration: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        drop(lock);

        RemovalFixture {
            _dir: dir,
            parent: Workspace::new(project.clone(), "parent".to_string()),
            child: Workspace::new(project.clone(), "child".to_string()),
            project,
            root,
        }
    }

    #[test]
    fn repair_relink_fields_name_only_rebuilt_workspaces() {
        use subspace::hook::Values;
        use subspace::workspace::Relink;

        let fixture = removal_fixture();
        let relinks = vec![Relink {
            workspace: "child".to_string(),
            branch: "child".to_string(),
        }];
        let fields = repair_relink_fields(&fixture.project, &relinks);

        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].get("workspace"), Some("child"));
        assert_eq!(
            fields[0].get("path"),
            Some(fixture.child.path().to_str().unwrap())
        );
        assert!(repair_relink_fields(&fixture.project, &[]).is_empty());
    }

    fn removal_fixture_with_submodule() -> RemovalFixture {
        let fixture = removal_fixture();
        let source = fixture._dir.path().join("submodule-source");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        git(
            &fixture.child.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                source.to_str().unwrap(),
                "deps/example",
            ],
        );
        git(
            &fixture.child.path(),
            &["commit", "-q", "-am", "add submodule"],
        );
        fixture
    }

    fn attempt_removal(
        target: &Workspace,
        delete_branch: bool,
        force: bool,
    ) -> std::result::Result<(), RemovalError<std::convert::Infallible>> {
        let RemovalOutcome::Removed(_) = remove_workspace(
            target,
            RemovalOptions {
                force,
                delete_branch,
                lock_label: "test",
            },
            &HookRunner::new(Default::default(), HookStdout::Diagnostic),
            |_| Ok::<_, std::convert::Infallible>(true),
            |warning| panic!("unexpected warning: {warning:?}"),
        )?
        else {
            panic!("removal was declined");
        };
        Ok(())
    }

    #[test]
    fn remove_accepts_a_clean_workspace_with_submodules() {
        let fixture = removal_fixture_with_submodule();
        attempt_removal(&fixture.child, false, false).unwrap();
        assert!(!fixture.child.path().exists());
        assert!(
            !fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .contains_key("child")
        );
    }

    #[test]
    fn remove_keeps_a_dirty_submodule() {
        let fixture = removal_fixture_with_submodule();
        git(
            &fixture.child.path(),
            &["config", "submodule.deps/example.ignore", "all"],
        );
        let changed = fixture.child.path().join("deps/example/untracked.txt");
        std::fs::write(&changed, "keep").unwrap();
        let result = attempt_removal(&fixture.child, false, false);
        assert!(matches!(
            result,
            Err(RemovalError::Operation(OperationError {
                failure: Failure::Operation(Error::RemoveWorktree { .. }),
                result: None,
            }))
        ));
        assert!(changed.exists());
        assert!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .contains_key("child")
        );
    }

    #[test]
    fn force_remove_discards_a_dirty_submodule() {
        let fixture = removal_fixture_with_submodule();
        std::fs::write(
            fixture.child.path().join("deps/example/untracked.txt"),
            "discard",
        )
        .unwrap();
        attempt_removal(&fixture.child, false, true).unwrap();
        assert!(!fixture.child.path().exists());
    }

    #[test]
    fn force_remove_discards_a_dirty_workspace() {
        let fixture = removal_fixture();
        std::fs::write(fixture.child.path().join("untracked.txt"), "discard").unwrap();
        attempt_removal(&fixture.child, false, true).unwrap();
        assert!(!fixture.child.path().exists());
        assert!(
            !fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .contains_key("child")
        );
    }

    #[test]
    fn remove_keeps_a_dirty_workspace() {
        let fixture = removal_fixture();
        std::fs::write(fixture.child.path().join("untracked.txt"), "keep").unwrap();
        let result = attempt_removal(&fixture.child, true, false);
        assert!(matches!(
            result,
            Err(RemovalError::Operation(OperationError {
                failure: Failure::Operation(Error::RemoveWorktree { .. }),
                result: None,
            }))
        ));
        assert!(fixture.child.path().join("untracked.txt").exists());
        assert!(
            fixture
                .project
                .metadata()
                .read()
                .unwrap()
                .workspaces
                .contains_key("child")
        );
    }

    #[test]
    fn remove_does_not_delete_a_branch_named_after_a_detached_workspace() {
        let fixture = removal_fixture();
        let root_branch = fixture.child.worktree().unwrap().get_branch().unwrap();
        git(&fixture.child.path(), &["checkout", "--detach"]);
        git(&fixture.root, &["branch", "-m", &root_branch, "other"]);
        git(&fixture.root, &["branch", "child"]);
        attempt_removal(&fixture.child, true, false).unwrap();
        assert!(
            fixture
                .project
                .anchor_worktree()
                .unwrap()
                .has_branch("child")
        );
    }

    #[test]
    fn remove_keeps_a_locked_workspace_metadata_and_state() {
        let fixture = removal_fixture();
        std::fs::create_dir_all(fixture.child.state_path()).unwrap();
        std::fs::write(
            fixture.child.state_path().join("data.json"),
            "workspace data",
        )
        .unwrap();
        git(
            &fixture.root,
            &["worktree", "lock", fixture.child.path().to_str().unwrap()],
        );
        let result = attempt_removal(&fixture.child, false, false);

        assert!(matches!(
            result,
            Err(RemovalError::Operation(OperationError {
                failure: Failure::Operation(Error::RemoveWorktree { .. }),
                result: None,
            }))
        ));
        let metadata = fixture.project.metadata().read().unwrap();
        assert!(metadata.workspaces.contains_key("child"));
        assert!(fixture.child.path().exists());
        assert!(fixture.child.state_path().join("data.json").exists());
    }

    #[test]
    fn force_remove_accepts_a_locked_workspace() {
        let fixture = removal_fixture();
        git(
            &fixture.root,
            &["worktree", "lock", fixture.child.path().to_str().unwrap()],
        );
        attempt_removal(&fixture.child, false, true).unwrap();
        assert!(!fixture.child.path().exists());
    }

    #[test]
    fn removing_a_parent_keeps_its_child_and_runs_both_post_hooks() {
        let fixture = removal_fixture();
        std::fs::create_dir_all(fixture.parent.state_path()).unwrap();
        std::fs::create_dir_all(fixture.child.state_path()).unwrap();
        std::fs::write(fixture.parent.state_path().join("data.json"), "removed").unwrap();
        std::fs::write(fixture.child.state_path().join("data.json"), "survives").unwrap();
        git(
            &fixture.root,
            &["worktree", "lock", fixture.child.path().to_str().unwrap()],
        );
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = log.clone();
        let project = fixture.project.clone();
        let hooks: subspace::hook::Hooks = serde_json::from_str(
            r#"{"workspace_remove_pre":"pre-remove {workspace}","workspace_remove_post":"post-remove {workspace}","workspace_reparent_post":"post-reparent {workspace}"}"#,
        )
        .unwrap();
        let hooks = HookRunner::with_exec(
            hooks,
            Box::new(move |command, _env| {
                let _lock = project
                    .lock("hook")
                    .expect("hooks run without the removal lock");
                recorded.borrow_mut().push(command.to_string());
                if command == "post-remove parent" {
                    HookExecution {
                        status: HookStatus::Exited { code: 1 },
                        stderr: "failed test hook".to_string(),
                    }
                } else {
                    HookExecution::success()
                }
            }),
        );
        let error = remove_workspace(
            &fixture.parent,
            RemovalOptions {
                force: false,
                delete_branch: false,
                lock_label: "test",
            },
            &hooks,
            |target| {
                assert_eq!(target.name(), fixture.parent.name());
                assert!(log.borrow().is_empty());
                let _lock = fixture.project.lock("confirm").unwrap();
                Ok::<_, std::convert::Infallible>(true)
            },
            |warning| panic!("unexpected warning: {warning:?}"),
        )
        .unwrap_err();
        let RemovalError::Operation(error) = error;
        assert!(
            matches!(error.failure, Failure::PostHook(Error::HooksFailed { events }) if events.len() == 1)
        );
        let removal = error.result.unwrap();
        assert_eq!(removal.removed.unwrap().workspace, fixture.parent.name());
        assert!(removal.state_removed);
        assert_eq!(removal.hooks.post_hooks.len(), 2);
        assert_eq!(
            removal.hooks.post_hooks[0].execution.stderr,
            "failed test hook"
        );
        let metadata = fixture.project.metadata().read().unwrap();
        assert!(!metadata.workspaces.contains_key("parent"));
        assert_eq!(
            metadata.workspaces["child"].parent.as_ref().unwrap().name,
            "root"
        );
        assert!(!fixture.parent.path().exists());
        assert!(!fixture.parent.state_path().exists());
        assert!(fixture.child.path().exists());
        assert!(fixture.child.state_path().join("data.json").exists());
        assert_eq!(
            *log.borrow(),
            [
                format!("pre-remove {}", fixture.parent.name()),
                format!("post-remove {}", fixture.parent.name()),
                format!("post-reparent {}", fixture.child.name()),
            ],
        );
        assert_eq!(removal.reparented.len(), 1);
        assert_eq!(removal.reparented[0].workspace, fixture.child.name());
        assert_eq!(
            removal.reparented[0].parent.as_deref(),
            fixture.root.file_name().and_then(|name| name.to_str()),
        );
    }

    #[test]
    fn removal_confirms_before_default_validation_or_hooks() {
        let fixture = removal_fixture();
        let lock = fixture.project.lock("default setup").unwrap();
        fixture
            .project
            .metadata()
            .update(&lock, |meta| {
                meta.default = Some(fixture.child.name().to_string());
                Ok(())
            })
            .unwrap();
        drop(lock);
        let hooks = HookRunner::with_exec(
            serde_json::from_str(r#"{"workspace_remove_pre":"unexpected"}"#).unwrap(),
            Box::new(|_, _| panic!("default workspace reached pre hook")),
        );
        let options = RemovalOptions {
            force: true,
            delete_branch: true,
            lock_label: "remove default",
        };
        for accepted in [false, true] {
            let result = remove_workspace(
                &fixture.child,
                options,
                &hooks,
                |target| {
                    assert_eq!(target.name(), fixture.child.name());
                    let _lock = fixture.project.lock("confirm default").unwrap();
                    Ok::<_, std::convert::Infallible>(accepted)
                },
                |warning| panic!("unexpected warning: {warning:?}"),
            );
            if accepted {
                assert!(matches!(
                    result,
                    Err(RemovalError::Operation(OperationError {
                        failure: Failure::Operation(Error::IsDefaultWorkspace),
                        result: None,
                    }))
                ));
            } else {
                assert!(matches!(result, Ok(RemovalOutcome::Declined)));
            }
            assert!(fixture.child.path().exists());
        }
    }

    #[test]
    fn removal_rechecks_reparent_hook_fields() {
        let fixture = removal_fixture();
        let child = fixture.child.clone();
        let hooks = HookRunner::with_exec(
            serde_json::from_str(r#"{"workspace_remove_pre":"pre"}"#).unwrap(),
            Box::new(move |_, _| {
                let lock = child.project().lock("pre hook").unwrap();
                child
                    .project()
                    .metadata()
                    .update(&lock, |meta| {
                        meta.workspaces.get_mut(child.name()).unwrap().parent = None;
                        Ok(())
                    })
                    .unwrap();
                HookExecution::success()
            }),
        );
        let result = remove_workspace(
            &fixture.parent,
            RemovalOptions {
                force: false,
                delete_branch: false,
                lock_label: "remove",
            },
            &hooks,
            |_| Ok::<_, std::convert::Infallible>(true),
            |warning| panic!("unexpected warning: {warning:?}"),
        );
        let RemovalError::Operation(error) = result.unwrap_err();
        assert!(matches!(
            error.failure,
            Failure::Operation(Error::RemovalPlanChanged)
        ));
        assert_eq!(error.result.unwrap().hooks.pre_hooks.len(), 1);
        assert!(fixture.parent.path().exists());
        assert!(fixture.child.path().exists());
    }

    #[test]
    fn removal_reports_branch_warnings_without_failing_the_removal() {
        let fixture = removal_fixture();
        git(
            &fixture.child.path(),
            &["commit", "-q", "--allow-empty", "-m", "unmerged"],
        );
        let mut warnings = Vec::new();
        let label = "warning test";
        let RemovalOutcome::Removed(report) = remove_workspace(
            &fixture.child,
            RemovalOptions {
                force: false,
                delete_branch: true,
                lock_label: label,
            },
            &HookRunner::new(Default::default(), HookStdout::Diagnostic),
            |_| Ok::<_, std::convert::Infallible>(true),
            |warning| {
                assert_eq!(
                    std::fs::read_to_string(fixture.project.lock_path()).unwrap(),
                    label
                );
                warnings.push(warning);
            },
        )
        .unwrap() else {
            panic!("removal was declined")
        };
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].workspace.name(), fixture.child.name());
        let removed = report.removed.unwrap();
        assert_eq!(removed.branch.as_deref(), Some(warnings[0].branch.as_str()));
        assert!(removed.deleted_branch.is_none());
        assert!(
            fixture
                .project
                .anchor_worktree()
                .unwrap()
                .has_branch(&warnings[0].branch)
        );
        assert!(!fixture.child.path().exists());
    }

    #[test]
    fn removal_reports_the_removed_worktree_when_cleanup_fails() {
        let fixture = removal_fixture();
        let state = fixture.child.state_path();
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, "not a state directory").unwrap();
        let hooks = HookRunner::with_exec(
            serde_json::from_str(r#"{"workspace_remove_post":"unexpected"}"#).unwrap(),
            Box::new(|_, _| panic!("cleanup failure reached post hook")),
        );
        let error = remove_workspace(
            &fixture.child,
            RemovalOptions {
                force: false,
                delete_branch: false,
                lock_label: "cleanup test",
            },
            &hooks,
            |_| Ok::<_, std::convert::Infallible>(true),
            |warning| panic!("unexpected warning: {warning:?}"),
        )
        .unwrap_err();
        let RemovalError::Operation(error) = error;
        assert!(matches!(error.failure, Failure::Cleanup(Error::Io(_))));
        let report = error.result.unwrap();
        assert_eq!(report.removed.unwrap().workspace, fixture.child.name());
        assert!(report.metadata_updated);
        assert!(!report.state_removed);
        assert!(report.hooks.post_hooks.is_empty());
        assert!(!fixture.child.path().exists());
        assert!(fixture.parent.path().exists());
    }

    #[test]
    fn removal_hooks_can_use_the_project_directory_from_a_removed_cwd() {
        const FIXTURE_DIR: &str = "SUBSPACE_REMOVAL_TEST_FIXTURE_DIR";
        if let Some(dir) = std::env::var_os(FIXTURE_DIR) {
            let dir = PathBuf::from(dir);
            let project = Project::with_dirs(
                "remove-test".to_string(),
                dir.join("project"),
                dir.join("config"),
                dir.join("state"),
            );
            let child = Workspace::get(&project, "child").unwrap();
            assert_eq!(
                std::env::current_dir().unwrap().canonicalize().unwrap(),
                child.path().canonicalize().unwrap()
            );
            let hooks = HookRunner::in_directory(
                serde_json::from_str(
                    r#"{
                    "workspace_remove_pre": "test -d {path} && touch pre-marker",
                    "workspace_remove_post": "test ! -e {path} && touch post-marker"
                }"#,
                )
                .unwrap(),
                HookStdout::Diagnostic,
                project.path().to_path_buf(),
            );
            let RemovalOutcome::Removed(report) = remove_workspace(
                &child,
                RemovalOptions {
                    force: false,
                    delete_branch: true,
                    lock_label: "cwd test",
                },
                &hooks,
                |_| Ok::<_, std::convert::Infallible>(true),
                |warning| panic!("unexpected warning: {warning:?}"),
            )
            .unwrap() else {
                panic!("removal was declined")
            };
            assert_eq!(
                report.removed.unwrap().deleted_branch.as_deref(),
                Some(child.name())
            );
            return;
        }

        let fixture = removal_fixture();
        let test_name = std::thread::current().name().unwrap().to_string();
        let output = process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test_name, "--nocapture"])
            .env(FIXTURE_DIR, fixture._dir.path())
            .current_dir(fixture.child.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!fixture.child.path().exists());
        assert!(fixture.project.path().join("pre-marker").exists());
        assert!(fixture.project.path().join("post-marker").exists());
    }

    #[test]
    fn merge_removal_keeps_failed_source_metadata_and_state() {
        let fixture = removal_fixture();
        std::fs::create_dir_all(fixture.parent.state_path()).unwrap();
        std::fs::write(
            fixture.parent.state_path().join("data.json"),
            "workspace data",
        )
        .unwrap();
        git(
            &fixture.root,
            &["worktree", "lock", fixture.parent.path().to_str().unwrap()],
        );
        let lock = fixture.project.lock("test").unwrap();
        let meta = fixture.project.metadata().read().unwrap();
        let plan = plan_reparents(std::slice::from_ref(&fixture.parent), &meta).unwrap();
        let mut out = test_channel();

        assert!(
            remove_merged_source(
                &lock,
                &fixture.project,
                &fixture.parent,
                false,
                plan,
                &mut None,
                &mut out
            )
            .is_err()
        );
        drop(lock);

        let metadata = fixture.project.metadata().read().unwrap();
        assert!(metadata.workspaces.contains_key("parent"));
        assert!(fixture.parent.state_path().join("data.json").exists());
    }

    #[test]
    fn merge_removal_clears_the_source_state_before_its_name_is_reused() {
        let fixture = removal_fixture();
        std::fs::create_dir_all(fixture.parent.state_path()).unwrap();
        std::fs::write(
            fixture.parent.state_path().join("data.json"),
            "workspace data",
        )
        .unwrap();
        let lock = fixture.project.lock("test").unwrap();
        let meta = fixture.project.metadata().read().unwrap();
        let plan = plan_reparents(std::slice::from_ref(&fixture.parent), &meta).unwrap();
        let mut out = test_channel();

        let mut removed = None;
        remove_merged_source(
            &lock,
            &fixture.project,
            &fixture.parent,
            false,
            plan,
            &mut removed,
            &mut out,
        )
        .unwrap();
        assert_eq!(removed.unwrap().workspace, "parent");
        drop(lock);

        assert!(!fixture.parent.state_path().exists());
        let metadata = fixture.project.metadata().read().unwrap();
        assert!(!metadata.workspaces.contains_key("parent"));
        git(
            &fixture.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "parent-reused",
                fixture.parent.path().to_str().unwrap(),
                "HEAD",
            ],
        );
        let reused = Workspace::new(fixture.project.clone(), "parent".to_string());
        std::fs::create_dir_all(reused.state_path()).unwrap();
        assert!(!reused.state_path().join("data.json").exists());
    }
}
