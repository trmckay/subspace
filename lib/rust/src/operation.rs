use crate::{
    error::Error,
    hook::{Fields, HookReports, HookRunner, Kind, Phase},
};

/// Shared integration state and recovery helpers.
pub mod integration;

/// Typed effects returned by operation previews.
pub mod preview;

/// Project creation and deregistration operations.
pub mod project;

/// Workspace and project queries.
pub mod query;

/// Serializable records returned by workspace and project operations.
pub mod results;

/// Project and workspace setting operations.
pub mod setting;

/// Workspace creation and merge operations.
pub mod workspace;

/// The stage that prevented an operation from succeeding.
#[derive(Debug, thiserror::Error)]
pub enum Failure<E = Error> {
    /// The operation could not start or apply its primary change.
    #[error(transparent)]
    Operation(#[from] E),
    /// A pre-hook prevented the operation from applying its primary change.
    #[error(transparent)]
    PreHook(E),
    /// The primary change landed, but a later operation step failed before the post-hooks.
    #[error(transparent)]
    Cleanup(E),
    /// The operation applied its changes, but one or more post-hooks failed.
    #[error(transparent)]
    PostHook(E),
}

impl<E> Failure<E> {
    /// The machine protocol code for this stage.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Operation(_) => "failed",
            Self::PreHook(_) => "pre_hook_failed",
            Self::Cleanup(_) => "cleanup_failed",
            Self::PostHook(_) => "post_hook_failed",
        }
    }
}

/// A failure that also carries the operation's result if any hooks ran or changes landed.
#[derive(Debug, thiserror::Error)]
#[error("{failure}")]
pub struct OperationError<T, E = Error> {
    /// What failed and when it failed.
    #[source]
    pub failure: Failure<E>,
    /// The same result type as on success, limited to the facts known at failure.
    pub result: Option<Box<T>>,
}

impl<T, E> OperationError<T, E> {
    /// Builds an operation error with any result earned before the failure.
    pub fn new(failure: Failure<E>, result: Option<T>) -> Self {
        Self {
            failure,
            result: result.map(Box::new),
        }
    }
}

impl<T, E> From<E> for OperationError<T, E> {
    fn from(error: E) -> Self {
        Self::new(error.into(), None)
    }
}

/// The typed result of an operation, with any facts earned before a failure.
pub type OperationResult<T, E = Error> = std::result::Result<T, OperationError<T, E>>;

/// Tracks the failure stage and when an operation has facts to return on failure.
#[derive(Default)]
pub struct MutationProgress {
    applied: bool,
    has_result: bool,
    hook_failure: Option<Phase>,
}

impl MutationProgress {
    /// Records that the primary change landed and that subsequent failures are cleanup failures.
    pub fn applied(&mut self) {
        self.applied = true;
        self.observed();
    }

    /// Keeps a report on failure without marking the primary change complete.
    pub fn observed(&mut self) {
        self.has_result = true;
    }

    /// Runs pre-hooks and keeps their reports even when one vetoes the operation.
    pub fn pre(
        &mut self,
        runner: &HookRunner,
        pending: &[(Kind, Fields)],
        reports: &mut HookReports,
    ) -> Result<(), Error> {
        let result = reports.run_pre(runner, pending);
        self.has_result |= !reports.is_empty();
        if result.is_err() {
            self.hook_failure = Some(Phase::Pre);
        }
        result
    }

    /// Runs every post-hook and keeps their reports even when some fail.
    pub fn post(
        &mut self,
        runner: &HookRunner,
        pending: &[(Kind, Fields)],
        reports: &mut HookReports,
    ) -> Result<(), Error> {
        let result = reports.run_post(runner, pending);
        self.has_result |= !reports.is_empty();
        if result.is_err() {
            self.hook_failure = Some(Phase::Post);
        }
        result
    }

    /// Finishes the operation, attaching the result to a failure when it contains facts.
    pub fn finish<T, E>(self, report: T, outcome: Result<(), E>) -> OperationResult<T, E> {
        match outcome {
            Ok(()) => Ok(report),
            Err(error) => {
                let failure = match self.hook_failure {
                    Some(Phase::Pre) => Failure::PreHook(error),
                    Some(Phase::Post) => Failure::PostHook(error),
                    None if self.applied => Failure::Cleanup(error),
                    None => Failure::Operation(error),
                };
                Err(OperationError::new(
                    failure,
                    self.has_result.then_some(report),
                ))
            }
        }
    }
}
