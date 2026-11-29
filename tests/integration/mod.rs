use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::runtime::Runtime;
use tokio::sync::{Mutex, OnceCell};

// Tests that read or write the shared `access_token_revocation_outbox` table are
// serialized through this lock: `DurableRevocationBlacklist::flush_pending` sweeps
// the WHOLE table, so a parallel test would flush (or get caught in) another
// test's rows -- and the test harness runs ignored tests in parallel by default.
// Every outbox test in this binary holds it, regardless of which file it lives in.
static OUTBOX_TABLE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

static TEST_RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// A single tokio runtime shared by every DB test in this binary.
///
/// `#[tokio::test]` creates a fresh runtime per test and drops it when the test
/// ends; a sqlx `PgPool` created inside one of those short-lived runtimes can
/// stop handing out connections once that runtime is gone (its background reaper
/// task dies), which shows up as intermittent `PoolTimedOut`. Running the tests
/// on one long-lived runtime keeps the shared `OnceCell<PgPool>` pools (see
/// `database_test.rs` and the outbox/redis blacklist test files) on the same
/// runtime that created them.
pub(crate) fn test_runtime() -> &'static Runtime {
    TEST_RUNTIME.get_or_init(|| Runtime::new().expect("failed to build the shared test runtime"))
}

/// Acquires the outbox-table serialization lock. Returns a guard that must live
/// for the rest of the test (see `OUTBOX_TABLE_LOCK` for why).
pub(crate) async fn outbox_table_guard() -> tokio::sync::MutexGuard<'static, ()> {
    OUTBOX_TABLE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .await
}

/// Empties the outbox table so a test starts against a clean slate even when a
/// previous (possibly failing) test left rows behind.
pub(crate) async fn clean_outbox(pool: &sqlx::PgPool) {
    sqlx::query("DELETE FROM access_token_revocation_outbox")
        .execute(pool)
        .await
        .expect("clearing the outbox table for the test should succeed");
}

static POOL: OnceCell<PgPool> = OnceCell::const_new();

/// Shared Postgres pool for every DB-backed integration test in this binary
/// (durable-revocation outbox tests, Redis blacklist durable-retry tests, etc.)
/// -- opening a brand new `PgPool` per test is slow and flaky over the extra hop
/// a Podman VM on Windows adds, so every test file borrows this one instead of
/// keeping its own copy of the same `OnceCell`/`PgPoolOptions` setup.
pub(crate) async fn test_pool() -> &'static PgPool {
    POOL.get_or_init(|| async {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
        // `test_before_acquire` + a short `idle_timeout`: connections that the
        // Podman VM quietly drops while idle would otherwise be handed to the
        // next test already-dead, hanging its acquire until the 30s timeout.
        PgPoolOptions::new()
            .test_before_acquire(true)
            .idle_timeout(Duration::from_secs(30))
            .connect(&database_url)
            .await
            .expect("Failed to connect to database")
    })
    .await
}

/// How many times `run_redis_container` tries `podman run` before giving up.
const PODMAN_RUN_ATTEMPTS: u32 = 5;

/// Starts a detached, disposable Redis container called `name`, publishing its port
/// 6379 on a host port Podman picks. `image_and_command` is the image, optionally
/// followed by the command to run in it.
///
/// Retried because Podman picks the port before binding it, so containers started
/// in parallel can still fail with "address already in use". Each attempt gets a
/// new port.
pub(crate) fn run_redis_container(name: &str, image_and_command: &[&str]) {
    let remove = || {
        let _ = Command::new("podman").args(["rm", "-f", name]).output();
    };

    for _ in 0..PODMAN_RUN_ATTEMPTS {
        // Clears a leftover from a crashed run, or from the previous attempt: a
        // failed `podman run` leaves the container behind in the "Created" state.
        remove();

        let status = Command::new("podman")
            .args(["run", "-d", "--name", name, "-p", "6379"])
            .args(image_and_command)
            .status()
            .expect("failed to run `podman run` -- is podman installed and on PATH?");

        if status.success() {
            return;
        }
    }

    remove();
    panic!("`podman run` failed to start the test Redis container {name}");
}

/// Returns the host port Podman assigned to a running container's Redis port.
pub(crate) fn published_redis_port(container: &str) -> u16 {
    let output = Command::new("podman")
        .args(["port", container, "6379/tcp"])
        .output()
        .expect("failed to run `podman port`");
    let stdout = String::from_utf8_lossy(&output.stdout);

    // One `<address>:<port>` line per binding; an aliased `docker` prints both an
    // IPv4 and an IPv6 line, with the same port.
    stdout
        .lines()
        .next()
        .and_then(|line| line.trim().rsplit(':').next())
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "could not read the published Redis port of {container}: {stdout:?} {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
}

// CORS, `/metrics` reachability and security headers moved to
// `tests/router_test.rs` (see #191): they assert router-level behaviour, which
// is now testable in-process against `build_router` -- no live server, and they
// actually run in CI, which the `#[ignore]`d versions here never did.
mod access_token_revocation_outbox_test;
mod database_test;
mod health_test;
mod login_google_test;
mod login_password_test;
mod logout_test;
mod migration_recovery_test;
mod rate_limit_test;
mod redis_access_token_blacklist_test;
mod redis_auth_test;
mod redis_connection_failure_test;
mod redis_rate_limit_test;
mod redis_startup_test;
mod refresh_rate_limit_test;
mod refresh_test;
mod startup_test;
