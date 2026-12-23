//! Health checks, modelled on ASP.NET Core's.
//!
//! Checks that are not healthy are logged each time they run, with their name and description.

#[cfg(feature = "axum")]
mod router;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::fmt;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, join_all};

#[cfg(feature = "axum")]
pub use router::router;

/// State of a check or of the application, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HealthStatus {
    /// Works as expected.
    Healthy,
    /// Works, but worse than expected.
    Degraded,
    /// Does not work.
    Unhealthy,
}

/// Which question a check answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckKind {
    /// Is the process alive? A failure means it should be restarted.
    Liveness,
    /// Can the application serve requests? A failure means it should get no traffic.
    Readiness,
}

/// Outcome of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CheckResult {
    /// State the check found.
    pub status: HealthStatus,
    /// Explanation for people; not part of the HTTP response.
    pub description: Option<String>,
}

impl CheckResult {
    /// A healthy result.
    #[must_use]
    pub fn healthy() -> Self {
        HealthStatus::Healthy.into()
    }

    /// A degraded result.
    #[must_use]
    pub fn degraded() -> Self {
        HealthStatus::Degraded.into()
    }

    /// An unhealthy result.
    #[must_use]
    pub fn unhealthy() -> Self {
        HealthStatus::Unhealthy.into()
    }

    /// Adds a description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

impl From<HealthStatus> for CheckResult {
    fn from(status: HealthStatus) -> Self {
        Self {
            status,
            description: None,
        }
    }
}

/// Outcome of a run of checks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HealthReport {
    /// The checks that ran, in registration order.
    pub entries: Vec<HealthReportEntry>,
}

/// One check in a [`HealthReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HealthReportEntry {
    /// Name the check was added with.
    pub name: String,
    /// What it found.
    pub result: CheckResult,
}

impl HealthReport {
    /// The worst status among the results; healthy when no check ran.
    #[must_use]
    pub fn status(&self) -> HealthStatus {
        self.entries
            .iter()
            .map(|entry| entry.result.status)
            .max()
            .unwrap_or(HealthStatus::Healthy)
    }
}

struct Check {
    name: String,
    kind: CheckKind,
    run: Box<dyn Fn() -> BoxFuture<'static, CheckResult> + Send + Sync>,
}

/// The health checks of an application.
///
/// ```
/// use aspire_service_defaults::health::{CheckKind, CheckResult, HealthChecks};
///
/// let checks = HealthChecks::new().with_check("database", CheckKind::Readiness, || async {
///     CheckResult::degraded().with_description("replica is behind")
/// });
/// ```
#[derive(Default)]
pub struct HealthChecks(Vec<Check>);

impl HealthChecks {
    /// No checks: the application is healthy as long as it answers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a check. It has no time limit, so it should bound its own waiting.
    #[must_use]
    pub fn with_check<F, Fut>(mut self, name: impl Into<String>, kind: CheckKind, check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CheckResult> + Send + 'static,
    {
        self.0.push(Check {
            name: name.into(),
            kind,
            run: Box::new(move || check().boxed()),
        });
        self
    }

    /// Runs all checks concurrently.
    pub async fn run_all(&self) -> HealthReport {
        run(self.0.iter()).await
    }

    /// Runs the liveness checks concurrently.
    pub async fn run_liveness(&self) -> HealthReport {
        run(self
            .0
            .iter()
            .filter(|check| check.kind == CheckKind::Liveness))
        .await
    }
}

impl fmt::Debug for HealthChecks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|check| (&check.name, check.kind)))
            .finish()
    }
}

async fn run(checks: impl Iterator<Item = &Check>) -> HealthReport {
    let entries = join_all(checks.map(|check| async move {
        // The closure is called inside the guarded future: it can panic before it returns one.
        // A check is never polled again after a panic, and one with shared state that it leaves
        // broken has to notice that itself, as with any other caller.
        let result = AssertUnwindSafe(async { (check.run)().await })
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| {
                CheckResult::unhealthy().with_description(panic_message(panic.as_ref()))
            });
        log(&check.name, &result);
        HealthReportEntry {
            name: check.name.clone(),
            result,
        }
    }))
    .await;
    HealthReport { entries }
}

/// The levels are those of .NET.
fn log(name: &str, result: &CheckResult) {
    let description = result.description.as_deref();
    match result.status {
        HealthStatus::Healthy => {}
        HealthStatus::Degraded => {
            tracing::warn!(check = name, description, "health check is degraded");
        }
        HealthStatus::Unhealthy => {
            tracing::error!(check = name, description, "health check is unhealthy");
        }
    }
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause");
    format!("the check panicked: {message}")
}
