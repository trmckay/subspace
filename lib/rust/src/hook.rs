//! Commands the user configures subspace to run around a mutation.
//!
//! Subspace changes worktrees, metadata, and snapshots. Everything else that a
//! mutation should trigger, such as a terminal session, belongs to another tool. A hook is the
//! seam: one command template per event, configured in `~/.config/subspace/config.json`.
//!
//! A `_pre` hook can veto the change it describes. A `_post` hook can fail the command, but the
//! change it describes stays in place.

use std::{
    collections::BTreeMap,
    io::{self, Read},
    os::{fd::AsFd, unix::process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use serde::{
    Deserialize, Serialize, Serializer,
    de::{self, Deserializer, Visitor},
};

use crate::{
    error::Error,
    metadata::ProjectMeta,
    project::Project,
    workspace::{ReparentPlan, Workspace},
};

/// A mutation subspace reports to a configured hook command.
///
/// This is the whole kind set. Each kind carries both phases, so the config holds 18 names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A workspace is created.
    WorkspaceAdd,
    /// A workspace is removed.
    WorkspaceRemove,
    /// A workspace is renamed.
    WorkspaceRename,
    /// A workspace gets a new parent edge.
    WorkspaceReparent,
    /// A workspace worktree link is repaired.
    WorkspaceRelink,
    /// A project is created.
    ProjectAdd,
    /// A project is deregistered.
    ProjectRemove,
    /// A project is renamed.
    ProjectRename,
    /// A project directory moves.
    ProjectMove,
}

impl Kind {
    /// Returns the configured name of the kind, which is the event name without its phase.
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::WorkspaceAdd => "workspace_add",
            Kind::WorkspaceRemove => "workspace_remove",
            Kind::WorkspaceRename => "workspace_rename",
            Kind::WorkspaceReparent => "workspace_reparent",
            Kind::WorkspaceRelink => "workspace_relink",
            Kind::ProjectAdd => "project_add",
            Kind::ProjectRemove => "project_remove",
            Kind::ProjectRename => "project_rename",
            Kind::ProjectMove => "project_move",
        }
    }

    /// Returns the kind that `name` spells, or `None` when no kind carries that name.
    fn parse(name: &str) -> Option<Kind> {
        ALL_KINDS.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When a hook runs against the mutation it reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Before the change the hook reports. A failure prevents that change.
    Pre,
    /// After the change and after the project lock drops. A failure leaves the change in place.
    Post,
}

impl Phase {
    /// Returns the configured suffix of the phase.
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Pre => "pre",
            Phase::Post => "post",
        }
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One configured hook name: a kind and a phase, spelled `<kind>_<phase>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Event {
    kind: Kind,
    phase: Phase,
}

impl Event {
    /// Creates the event of `kind` in `phase`.
    pub fn new(kind: Kind, phase: Phase) -> Event {
        Event { kind, phase }
    }

    /// Returns the event that `name` spells, or `None` when no event carries that name.
    fn parse(name: &str) -> Option<Event> {
        for phase in [Phase::Pre, Phase::Post] {
            let suffix = format!("_{phase}");
            if let Some(kind) = name.strip_suffix(&suffix).and_then(Kind::parse) {
                return Some(Event::new(kind, phase));
            }
        }
        None
    }
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}_{}", self.kind, self.phase)
    }
}

/// Every kind, in the order the events are documented.
const ALL_KINDS: [Kind; 9] = [
    Kind::WorkspaceAdd,
    Kind::WorkspaceRemove,
    Kind::WorkspaceRename,
    Kind::WorkspaceReparent,
    Kind::WorkspaceRelink,
    Kind::ProjectAdd,
    Kind::ProjectRemove,
    Kind::ProjectRename,
    Kind::ProjectMove,
];

/// Every configured event name, which a rejected key lists as the names it accepts.
const EVENT_NAMES: [&str; 18] = [
    "workspace_add_pre",
    "workspace_add_post",
    "workspace_remove_pre",
    "workspace_remove_post",
    "workspace_rename_pre",
    "workspace_rename_post",
    "workspace_reparent_pre",
    "workspace_reparent_post",
    "workspace_relink_pre",
    "workspace_relink_post",
    "project_add_pre",
    "project_add_post",
    "project_remove_pre",
    "project_remove_post",
    "project_rename_pre",
    "project_rename_post",
    "project_move_pre",
    "project_move_post",
];

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Event, D::Error> {
        struct EventVisitor;

        impl Visitor<'_> for EventVisitor {
            type Value = Event;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a hook event name")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Event, E> {
                Event::parse(value).ok_or_else(|| de::Error::unknown_variant(value, &EVENT_NAMES))
            }
        }

        deserializer.deserialize_str(EventVisitor)
    }
}

/// A source of placeholder values for [`expand_placeholders`].
pub trait Values {
    /// Returns the value for `name`, or `None` when the source defines no such placeholder.
    fn get(&self, name: &str) -> Option<&str>;
}

/// The values a hook command's placeholders expand to.
///
/// Every field is a string, and a field an event does not carry is empty. So a template always
/// expands, and a command that reads an empty argument decides what to do about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fields {
    project: String,
    workspace: String,
    path: String,
    parent: String,
    previous: String,
    previous_path: String,
    env: Vec<(String, String)>,
}

impl Fields {
    /// Creates the fields for an event in `project` at `path`.
    pub fn new(project: impl Into<String>, path: impl Into<String>) -> Fields {
        Fields {
            project: project.into(),
            path: path.into(),
            ..Fields::default()
        }
    }

    /// Returns the same fields with `env` as the environment the hook command runs with, on top of
    /// the process environment. A workspace event's env carries PROJECT_NAME, PROJECT_PATH,
    /// PROJECT_CONFIG, and WORKSPACE_NAME.
    pub fn env(mut self, env: Vec<(String, String)>) -> Fields {
        self.env = env;
        self
    }

    /// Returns the same fields with `workspace` as the workspace name.
    pub fn workspace(mut self, workspace: impl Into<String>) -> Fields {
        self.workspace = workspace.into();
        self
    }

    /// Returns the same fields with `parent` as the parent workspace name.
    pub fn parent(mut self, parent: impl Into<String>) -> Fields {
        self.parent = parent.into();
        self
    }

    /// Returns the same fields with `previous` as the name the subject carried before a rename, or
    /// the parent it had before a reparent.
    pub fn previous(mut self, previous: impl Into<String>) -> Fields {
        self.previous = previous.into();
        self
    }

    /// Returns the same fields with `previous_path` as the path the subject sat at before.
    pub fn previous_path(mut self, previous_path: impl Into<String>) -> Fields {
        self.previous_path = previous_path.into();
        self
    }
}

impl Values for Fields {
    fn get(&self, name: &str) -> Option<&str> {
        match name {
            "project" => Some(&self.project),
            "workspace" => Some(&self.workspace),
            "path" => Some(&self.path),
            "parent" => Some(&self.parent),
            "previous" => Some(&self.previous),
            "previous_path" => Some(&self.previous_path),
            _ => None,
        }
    }
}

/// Subspace hook commands keyed by event. Config apply hook commands in the shared map are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hooks {
    commands: BTreeMap<Event, String>,
}

impl<'de> Deserialize<'de> for Hooks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Hooks, D::Error> {
        let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
        let mut commands = BTreeMap::new();
        for (name, command) in raw {
            if matches!(name.as_str(), "config_apply_pre" | "config_apply_post") {
                continue;
            }
            let event = Event::parse(&name)
                .ok_or_else(|| de::Error::unknown_variant(&name, &EVENT_NAMES))?;
            commands.insert(event, command);
        }
        Ok(Hooks { commands })
    }
}

impl Hooks {
    /// Returns the command template configured for `event`, if any.
    pub fn command(&self, event: Event) -> Option<&str> {
        self.commands.get(&event).map(String::as_str)
    }

    /// Validates every configured template against the placeholder scanner, so a malformed or
    /// unknown placeholder is reported when `~/.config/subspace/config.json` is read.
    pub fn validate(&self) -> Result<(), Error> {
        for (event, template) in &self.commands {
            expand_placeholders(template, &Fields::default())
                .map_err(|e| Error::Setting(format!("hooks.{event}: {e}")))?;
        }
        Ok(())
    }
}

/// How a runner executes one expanded command and collects its status and stderr.
pub type HookExec = Box<dyn Fn(&str, &[(String, String)]) -> HookExecution>;

/// The outcome of a hook command, independent of its diagnostic output.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookStatus {
    /// The command returned exit status zero.
    Succeeded,
    /// The command returned a nonzero exit status.
    Exited {
        /// The command's exit code.
        code: i32,
    },
    /// A signal terminated the command.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// The runner could not run the command or collect its output.
    Error {
        /// The reason the runner failed.
        message: String,
    },
}

/// The status and stderr from a hook executor.
#[derive(Debug, Serialize)]
pub struct HookExecution {
    /// The outcome of the command.
    pub status: HookStatus,
    /// The command's stderr as UTF-8, with invalid bytes replaced.
    pub stderr: String,
}

impl HookExecution {
    /// A successful command that wrote nothing to stderr.
    pub fn success() -> Self {
        Self {
            status: HookStatus::Succeeded,
            stderr: String::new(),
        }
    }

    fn error(message: String) -> Self {
        Self {
            status: HookStatus::Error { message },
            stderr: String::new(),
        }
    }
}

/// The result of one configured hook invocation, including failures before the shell starts.
#[derive(Debug, Serialize)]
pub struct HookReport {
    /// The configured event name.
    pub event: Event,
    /// Which workspace the event concerns, if any.
    pub workspace: Option<String>,
    /// The command's status and stderr.
    #[serde(flatten)]
    pub execution: HookExecution,
}

impl HookReport {
    /// Returns the hook failure, if any, without including stderr in the message.
    pub fn failure(&self) -> Option<Error> {
        let message = match &self.execution.status {
            HookStatus::Succeeded => return None,
            HookStatus::Exited { code } => format!("exit {code}"),
            HookStatus::Signaled { signal } => format!("terminated by signal {signal}"),
            HookStatus::Error { message } => message.clone(),
        };
        Some(Error::HookFailed {
            event: self.event.to_string(),
            message: match &self.workspace {
                Some(workspace) => format!("{workspace}: {message}"),
                None => message,
            },
        })
    }
}

/// The hooks an operation attempted, in execution order within each phase.
#[derive(Debug, Default, Serialize)]
pub struct HookReports {
    /// Configured pre-hooks reached before the operation stopped or began applying changes.
    pub pre_hooks: Vec<HookReport>,
    /// Configured post-hooks reached after the operation applied its changes.
    pub post_hooks: Vec<HookReport>,
}

impl HookReports {
    /// Whether the runner attempted any configured hooks.
    pub fn is_empty(&self) -> bool {
        self.pre_hooks.is_empty() && self.post_hooks.is_empty()
    }

    /// Runs pre-hooks in order and stops at the first failure.
    pub fn run_pre(&mut self, hooks: &HookRunner, pending: &[(Kind, Fields)]) -> Result<(), Error> {
        for (kind, fields) in pending {
            if let Some(report) = hooks.run(*kind, Phase::Pre, fields) {
                let failure = report.failure();
                self.pre_hooks.push(report);
                if let Some(error) = failure {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Runs every post-hook in order and returns an error if any failed.
    pub fn run_post(
        &mut self,
        hooks: &HookRunner,
        pending: &[(Kind, Fields)],
    ) -> Result<(), Error> {
        let mut failures = Vec::new();
        for (kind, fields) in pending {
            if let Some(report) = hooks.run(*kind, Phase::Post, fields) {
                if let Some(error) = report.failure() {
                    failures.push(error.to_string());
                }
                self.post_hooks.push(report);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(Error::HooksFailed { events: failures })
        }
    }
}

/// Which stream of the caller a hook command writes its stdout to.
///
/// A hook writes for the human reader, so its output belongs on the human stream. Text mode keeps
/// stdout, because stdout is that stream. JSON mode holds stdout for the one machine document, so
/// it moves the hook to stderr. Without the move, a hook that prints anything corrupts the
/// document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdout {
    /// The stdout of the caller, which text mode uses.
    Inherit,
    /// The stderr of the caller, which JSON mode uses.
    Diagnostic,
}

/// Runs the configured command for an event.
///
/// An event with no configured command produces no report. A configured command produces a
/// report even if it fails to expand, fails to spawn, or exits nonzero.
pub struct HookRunner {
    hooks: Hooks,
    exec: HookExec,
}

impl HookRunner {
    /// Creates a runner that runs each command under `sh -c`, captures stderr, and sends stdout to `stdout`.
    ///
    /// The shell is fixed. A hook is one line of shell glue that the user authors, so it needs a
    /// shell every machine has, not the interactive shell of the user.
    pub fn new(hooks: Hooks, stdout: Stdout) -> HookRunner {
        HookRunner::with_exec(
            hooks,
            Box::new(move |command, env| shell_exec(command, env, stdout, None, None)),
        )
    }

    /// Like [`Self::new`], but forwards stderr as the hook runs and also keeps it in the report.
    pub fn with_live_stderr(hooks: Hooks, stdout: Stdout, emit: impl Fn(&[u8]) + 'static) -> Self {
        Self::with_exec(
            hooks,
            Box::new(move |command, env| shell_exec(command, env, stdout, None, Some(&emit))),
        )
    }

    /// Like [`Self::new`], but starts each hook subprocess in `cwd` without changing the caller's
    /// working directory. Use a directory that will still exist after the mutation.
    pub fn in_directory(hooks: Hooks, stdout: Stdout, cwd: PathBuf) -> HookRunner {
        HookRunner::with_exec(
            hooks,
            Box::new(move |command, env| shell_exec(command, env, stdout, Some(&cwd), None)),
        )
    }

    /// Creates a runner that runs each command through `exec`.
    pub fn with_exec(hooks: Hooks, exec: HookExec) -> HookRunner {
        HookRunner { hooks, exec }
    }

    /// Runs the command configured for `kind` in `phase`, with `fields` expanded into it.
    pub fn run(&self, kind: Kind, phase: Phase, fields: &Fields) -> Option<HookReport> {
        let event = Event::new(kind, phase);
        let template = self.hooks.command(event)?;
        let execution = match expand_placeholders(template, fields) {
            Ok(command) => (self.exec)(&command, &fields.env),
            Err(error) => HookExecution::error(error.to_string()),
        };
        Some(HookReport {
            event,
            workspace: (!fields.workspace.is_empty()).then(|| fields.workspace.clone()),
            execution,
        })
    }
}

/// The project identity and environment a project hook receives.
pub fn project_fields(project: &Project) -> Fields {
    Fields::new(project.name(), project.path().to_string_lossy()).env(project.identity_env())
}

/// The hook fields for `workspace`: its project, its path, its name, and the env a hook gets
/// (PROJECT_NAME, PROJECT_PATH, PROJECT_CONFIG, and WORKSPACE_NAME).
pub fn workspace_fields(workspace: &Workspace) -> Fields {
    let mut env = workspace.project().identity_env();
    env.push(("WORKSPACE_NAME".to_string(), workspace.name().to_string()));
    Fields::new(
        workspace.project().name(),
        workspace.path().to_string_lossy(),
    )
    .workspace(workspace.name())
    .env(env)
}

/// Builds the remove hook and a reparent hook for each child the removal moves.
///
/// Both phases use fields from before the change. The removed workspace carries its old parent.
/// A moved child carries its new parent and the parent it leaves.
pub fn removal_hooks(
    target: &Workspace,
    meta: &ProjectMeta,
    plan: &ReparentPlan,
) -> Vec<(Kind, Fields)> {
    let mut removed = workspace_fields(target);
    if let Some(parent) = target.parent_workspace(meta) {
        removed = removed.parent(parent.name());
    }
    let mut pending = vec![(Kind::WorkspaceRemove, removed)];
    pending.extend(plan.reparented().map(|(child, parent)| {
        let child_ws = Workspace::new(target.project().clone(), child.to_string());
        let mut fields = workspace_fields(&child_ws);
        if let Some(parent) = parent {
            fields = fields.parent(parent);
        }
        if let Some(previous) = child_ws.parent_workspace(meta) {
            fields = fields.previous(previous.name());
        }
        (Kind::WorkspaceReparent, fields)
    }));
    pending
}

type LiveStderr<'a> = &'a dyn Fn(&[u8]);

fn shell_exec(
    command: &str,
    env: &[(String, String)],
    stdout: Stdout,
    cwd: Option<&Path>,
    emit: Option<LiveStderr<'_>>,
) -> HookExecution {
    capture_shell(command, env, stdout, cwd, emit)
        .unwrap_or_else(|error| HookExecution::error(error.to_string()))
}

/// Captures stderr to a file so a background process holding stderr open cannot delay the result.
fn capture_shell(
    command: &str,
    env: &[(String, String)],
    stdout: Stdout,
    cwd: Option<&Path>,
    emit: Option<LiveStderr<'_>>,
) -> io::Result<HookExecution> {
    let capture = tempfile::NamedTempFile::new()?;
    let mut shell = Command::new("sh");
    shell
        .args(["-c", command])
        .envs(env.iter().cloned())
        .stderr(capture.as_file().try_clone()?);
    if stdout == Stdout::Diagnostic {
        shell.stdout(io::stderr().as_fd().try_clone_to_owned()?);
    }
    if let Some(cwd) = cwd {
        shell.current_dir(cwd);
    }
    let mut reader = capture.reopen()?;
    let mut stderr = Vec::new();
    let status = if let Some(emit) = emit {
        let mut child = shell.spawn()?;
        loop {
            let status = child.try_wait()?;
            let unread = reader.metadata()?.len().saturating_sub(stderr.len() as u64);
            let start = stderr.len();
            (&mut reader).take(unread).read_to_end(&mut stderr)?;
            if stderr.len() > start {
                emit(&stderr[start..]);
            }
            if let Some(status) = status {
                break status;
            }
            thread::sleep(Duration::from_millis(10));
        }
    } else {
        let status = shell.status()?;
        let len = reader.metadata()?.len();
        reader.take(len).read_to_end(&mut stderr)?;
        status
    };
    let status = if status.success() {
        HookStatus::Succeeded
    } else if let Some(code) = status.code() {
        HookStatus::Exited { code }
    } else {
        match status.signal() {
            Some(signal) => HookStatus::Signaled { signal },
            None => HookStatus::Error {
                message: status.to_string(),
            },
        }
    };
    Ok(HookExecution {
        status,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value.chars().all(|c| {
        c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '=' | ',' | '+')
    }) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Expands `{...}` placeholders in `template` against `values`.
///
/// Each value becomes one shell-quoted word. A `{` immediately preceded by `$` is never a
/// placeholder. `${...}` always stays literal text, so a shell parameter expansion like `${path}`
/// passes through untouched, even though `path` is a real placeholder name. Otherwise a `{...}`
/// counts as a placeholder attempt only when its contents form a placeholder-shaped name
/// (lowercase ASCII letters and underscores, non-empty) immediately followed by `}`. An unknown
/// name is an error, so a typo in configuration fails instead of silently doing nothing. Anything
/// else, such as an `awk '{print $1}'` program or an unterminated `{`, is copied through as literal
/// text, because a hook is one line of shell glue that can carry either.
pub fn expand_placeholders(template: &str, values: &dyn Values) -> Result<String, Error> {
    let mut result = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        result.push_str(&rest[..open]);
        if open > 0 && rest.as_bytes()[open - 1] == b'$' {
            result.push('{');
            rest = &rest[open + 1..];
            continue;
        }
        let tail = &rest[open + 1..];
        let name_len = tail
            .find(|c: char| !(c.is_ascii_lowercase() || c == '_'))
            .unwrap_or(tail.len());
        let name = &tail[..name_len];
        if !name.is_empty() && tail[name_len..].starts_with('}') {
            let value = values
                .get(name)
                .ok_or_else(|| Error::Placeholder(format!("unknown placeholder {{{name}}}")))?;
            result.push_str(&shell_quote(value));
            rest = &tail[name_len + 1..];
        } else {
            result.push('{');
            rest = tail;
        }
    }
    result.push_str(rest);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use super::*;

    fn fields() -> Fields {
        Fields::new("config", "/w/terminal")
            .workspace("terminal")
            .parent("main")
            .previous("old")
            .previous_path("/old/config")
    }

    /// Builds a runner that records each command it is given instead of running it.
    fn recording(hooks: Hooks) -> (HookRunner, Rc<RefCell<Vec<String>>>) {
        let (runner, log, _envs) = recording_with_env(hooks);
        (runner, log)
    }

    /// Builds a runner that records each command and the environment it was given, instead of
    /// running it.
    fn recording_with_env(
        hooks: Hooks,
    ) -> (
        HookRunner,
        Rc<RefCell<Vec<String>>>,
        Rc<RefCell<Vec<Vec<(String, String)>>>>,
    ) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let envs = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&log);
        let env_sink = Rc::clone(&envs);
        let runner = HookRunner::with_exec(
            hooks,
            Box::new(move |command: &str, env: &[(String, String)]| {
                sink.borrow_mut().push(command.to_string());
                env_sink.borrow_mut().push(env.to_vec());
                HookExecution::success()
            }),
        );
        (runner, log, envs)
    }

    /// Builds a runner whose commands always fail.
    fn failing(hooks: Hooks) -> (HookRunner, Rc<RefCell<Vec<String>>>) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&log);
        let runner = HookRunner::with_exec(
            hooks,
            Box::new(move |command: &str, _env: &[(String, String)]| {
                sink.borrow_mut().push(command.to_string());
                HookExecution {
                    status: HookStatus::Exited { code: 1 },
                    stderr: String::new(),
                }
            }),
        );
        (runner, log)
    }

    fn parse(json: &str) -> Hooks {
        serde_json::from_str(json).unwrap()
    }

    /// Every event, built from the kind list and both phases.
    fn all_events() -> Vec<Event> {
        ALL_KINDS
            .into_iter()
            .flat_map(|kind| [Event::new(kind, Phase::Pre), Event::new(kind, Phase::Post)])
            .collect()
    }

    #[test]
    fn hook_names_every_event_once() {
        let mut names: Vec<String> = all_events().iter().map(Event::to_string).collect();
        names.sort();
        let mut expected: Vec<String> = EVENT_NAMES.iter().map(|n| n.to_string()).collect();
        expected.sort();
        assert_eq!(names, expected);
    }

    #[test]
    fn hook_event_names_round_trip_through_serde() {
        for event in all_events() {
            let json = format!("\"{event}\"");
            let parsed: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, event);
        }
    }

    #[test]
    fn hook_expands_every_placeholder() {
        let expanded = expand_placeholders(
            "run {project} {workspace} {path} {parent} {previous} {previous_path}",
            &fields(),
        )
        .unwrap();
        assert_eq!(
            expanded,
            "run config terminal /w/terminal main old /old/config"
        );
    }

    #[test]
    fn hook_expands_a_template_without_placeholders() {
        assert_eq!(expand_placeholders("plain", &fields()).unwrap(), "plain");
    }

    #[test]
    fn hook_expands_repeated_and_adjacent_placeholders() {
        let expanded = expand_placeholders("{project}{project}/{workspace}", &fields()).unwrap();
        assert_eq!(expanded, "configconfig/terminal");
    }

    #[test]
    fn hook_expands_an_absent_field_to_nothing() {
        let fields = Fields::new("config", "/p");
        assert_eq!(
            expand_placeholders("[{workspace}]", &fields).unwrap(),
            "['']"
        );
    }

    #[test]
    fn hook_shell_quotes_unsafe_placeholder_text() {
        let fields = Fields::new("config", "/tmp/a'b; touch injected");
        assert_eq!(
            expand_placeholders("run {path}", &fields).unwrap(),
            "run '/tmp/a'\\''b; touch injected'"
        );
    }

    #[test]
    fn hook_rejects_an_unknown_placeholder() {
        assert!(matches!(
            expand_placeholders("{porject}", &fields()),
            Err(Error::Placeholder(_))
        ));
    }

    #[test]
    fn hook_keeps_an_unterminated_placeholder_verbatim() {
        assert_eq!(
            expand_placeholders("{project", &fields()).unwrap(),
            "{project"
        );
    }

    #[test]
    fn hook_keeps_a_dollar_brace_reference_verbatim() {
        assert_eq!(
            expand_placeholders("echo ${HOME}", &fields()).unwrap(),
            "echo ${HOME}"
        );
        assert_eq!(
            expand_placeholders("echo ${path}", &fields()).unwrap(),
            "echo ${path}"
        );
        assert_eq!(
            expand_placeholders("echo ${foo}", &fields()).unwrap(),
            "echo ${foo}"
        );
    }

    #[test]
    fn hook_keeps_a_dollar_before_other_text_verbatim() {
        assert_eq!(
            expand_placeholders("cost is $5 for {project}", &fields()).unwrap(),
            "cost is $5 for config"
        );
    }

    #[test]
    fn hook_keeps_an_awk_program_verbatim() {
        assert_eq!(
            expand_placeholders("awk '{print $1}'", &fields()).unwrap(),
            "awk '{print $1}'"
        );
    }

    #[test]
    fn hook_reads_every_event_name() {
        let entries: Vec<String> = EVENT_NAMES
            .iter()
            .map(|name| format!("\"{name}\": \"run {name}\""))
            .collect();
        let hooks = parse(&format!("{{{}}}", entries.join(",")));
        for event in all_events() {
            assert_eq!(hooks.command(event), Some(format!("run {event}").as_str()));
        }
    }

    #[test]
    fn hook_rejects_an_unknown_event_name() {
        let err = serde_json::from_str::<Hooks>(r#"{"workspace_create_post":"x"}"#).unwrap_err();
        assert!(
            err.to_string().contains("unknown variant"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn hook_rejects_an_event_name_without_a_phase() {
        let err = serde_json::from_str::<Hooks>(r#"{"workspace_add":"x"}"#).unwrap_err();
        assert!(
            err.to_string().contains("unknown variant"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn hook_leaves_an_unconfigured_event_unset() {
        let hooks = parse(r#"{"workspace_add_post":"a"}"#);
        assert_eq!(
            hooks.command(Event::new(Kind::WorkspaceAdd, Phase::Pre)),
            None
        );
        assert_eq!(
            hooks.command(Event::new(Kind::WorkspaceRemove, Phase::Post)),
            None
        );
        assert_eq!(
            Hooks::default().command(Event::new(Kind::WorkspaceAdd, Phase::Post)),
            None
        );
    }

    #[test]
    fn hook_validate_rejects_an_unknown_placeholder() {
        let hooks = parse(r#"{"workspace_add_post":"run {porject}"}"#);
        let err = hooks.validate().unwrap_err().to_string();
        assert!(
            err.contains("workspace_add_post") && err.contains("porject"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn hook_validate_accepts_every_known_placeholder() {
        let hooks = parse(
            r#"{"workspace_add_pre":"run {project} {workspace} {path} {parent} {previous} {previous_path}"}"#,
        );
        assert!(hooks.validate().is_ok());
    }

    #[test]
    fn hook_runs_the_command_of_its_event_expanded() {
        let (runner, log) = recording(parse(
            r#"{"workspace_add_post":"add {project}/{workspace}","workspace_remove_post":"rm {workspace}"}"#,
        ));
        runner
            .run(Kind::WorkspaceAdd, Phase::Post, &fields())
            .unwrap();
        assert_eq!(log.borrow().as_slice(), ["add config/terminal"]);
    }

    #[test]
    fn hook_runs_each_phase_of_a_kind_separately() {
        let (runner, log) = recording(parse(
            r#"{"workspace_add_pre":"before {workspace}","workspace_add_post":"after {workspace}"}"#,
        ));
        runner
            .run(Kind::WorkspaceAdd, Phase::Pre, &fields())
            .unwrap();
        runner
            .run(Kind::WorkspaceAdd, Phase::Post, &fields())
            .unwrap();
        assert_eq!(
            log.borrow().as_slice(),
            ["before terminal", "after terminal"]
        );
    }

    #[test]
    fn hook_runs_nothing_for_an_unconfigured_event() {
        let (runner, log) = recording(parse(r#"{"workspace_add_post":"add"}"#));
        assert!(
            runner
                .run(Kind::WorkspaceRemove, Phase::Post, &fields())
                .is_none()
        );
        assert!(
            runner
                .run(Kind::WorkspaceAdd, Phase::Pre, &fields())
                .is_none()
        );
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn hook_runs_the_command_with_its_env() {
        let (runner, _log, envs) =
            recording_with_env(parse(r#"{"workspace_add_post":"add {workspace}"}"#));
        let fields = fields().env(vec![("PROJECT_NAME".to_string(), "config".to_string())]);
        runner
            .run(Kind::WorkspaceAdd, Phase::Post, &fields)
            .unwrap();
        assert_eq!(
            envs.borrow().as_slice(),
            [[("PROJECT_NAME".to_string(), "config".to_string())]]
        );
    }

    #[test]
    fn hook_fails_the_command_when_a_pre_command_fails() {
        let (runner, log) = failing(parse(r#"{"workspace_add_pre":"false"}"#));
        let err = runner
            .run(Kind::WorkspaceAdd, Phase::Pre, &fields())
            .unwrap()
            .failure()
            .unwrap();
        assert_eq!(log.borrow().as_slice(), ["false"]);
        assert!(
            matches!(&err, Error::HookFailed { event, .. } if event == "workspace_add_pre"),
            "unclear error: {err}"
        );
        assert!(
            err.to_string().contains("workspace_add_pre"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn hook_fails_the_command_when_a_post_command_fails() {
        let (runner, log) = failing(parse(r#"{"workspace_remove_post":"false"}"#));
        let err = runner
            .run(Kind::WorkspaceRemove, Phase::Post, &fields())
            .unwrap()
            .failure()
            .unwrap();
        assert_eq!(log.borrow().as_slice(), ["false"]);
        assert!(
            matches!(&err, Error::HookFailed { event, .. } if event == "workspace_remove_post"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn run_post_hooks_runs_every_pending_hook_even_after_one_fails() {
        let (runner, log) = failing(parse(
            r#"{"workspace_remove_post":"rm {workspace}","workspace_reparent_post":"mv {workspace}"}"#,
        ));
        let pending = vec![
            (Kind::WorkspaceRemove, fields().workspace("a")),
            (Kind::WorkspaceReparent, fields().workspace("b")),
        ];
        let mut reports = HookReports::default();
        let err = reports.run_post(&runner, &pending).unwrap_err();
        assert_eq!(log.borrow().as_slice(), ["rm a", "mv b"]);
        assert_eq!(
            reports
                .post_hooks
                .iter()
                .map(|report| report.workspace.as_deref())
                .collect::<Vec<_>>(),
            [Some("a"), Some("b")],
        );
        assert!(
            matches!(&err, Error::HooksFailed { events } if events.len() == 2),
            "unclear error: {err}"
        );
    }

    #[test]
    fn run_post_hooks_names_every_failure_in_the_error() {
        let (runner, _log) = failing(parse(
            r#"{"workspace_remove_post":"rm {workspace}","workspace_reparent_post":"mv {workspace}"}"#,
        ));
        let pending = vec![
            (Kind::WorkspaceRemove, fields().workspace("a")),
            (Kind::WorkspaceReparent, fields().workspace("b")),
        ];
        let err = HookReports::default()
            .run_post(&runner, &pending)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("workspace_remove_post") && err.contains("workspace_reparent_post"),
            "unclear error: {err}"
        );
    }

    #[test]
    fn run_post_hooks_succeeds_when_every_hook_succeeds() {
        let (runner, log) = recording(parse(
            r#"{"workspace_remove_post":"rm {workspace}","workspace_reparent_post":"mv {workspace}"}"#,
        ));
        let pending = vec![
            (Kind::WorkspaceRemove, fields().workspace("a")),
            (Kind::WorkspaceReparent, fields().workspace("b")),
        ];
        HookReports::default().run_post(&runner, &pending).unwrap();
        assert_eq!(log.borrow().as_slice(), ["rm a", "mv b"]);
    }

    #[test]
    fn pre_hooks_keep_the_reports_through_the_first_failure() {
        let (runner, log) = failing(parse(
            r#"{"workspace_remove_pre":"rm {workspace}","workspace_reparent_pre":"mv {workspace}"}"#,
        ));
        let pending = vec![
            (Kind::WorkspaceRemove, fields().workspace("a")),
            (Kind::WorkspaceReparent, fields().workspace("b")),
        ];
        let mut reports = HookReports::default();
        assert!(reports.run_pre(&runner, &pending).is_err());
        assert_eq!(log.borrow().as_slice(), ["rm a"]);
        assert_eq!(reports.pre_hooks.len(), 1);
        assert_eq!(reports.pre_hooks[0].workspace.as_deref(), Some("a"));
    }

    #[test]
    fn shell_exec_captures_stderr_separately_from_the_exit_status() {
        for stdout in [Stdout::Inherit, Stdout::Diagnostic] {
            let env = vec![("HOOK_TEST".to_string(), "hook diagnostic".to_string())];
            for code in [0, 3] {
                let command = format!("printf '%s' \"$HOOK_TEST\" >&2; exit {code}");
                let execution = shell_exec(&command, &env, stdout, None, None);
                match execution.status {
                    HookStatus::Succeeded => assert_eq!(code, 0),
                    HookStatus::Exited { code: actual } => assert_eq!(actual, code),
                    other => panic!("unexpected status: {other:?}"),
                }
                assert_eq!(execution.stderr, env[0].1);
            }
        }
    }
}
