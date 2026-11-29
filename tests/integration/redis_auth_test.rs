// Integration test for issue #38: exercises RedisRateLimiter::connect against a
// password-protected Redis, covering both a successful authenticated connection and
// a rejected one (wrong/missing password), to confirm auth is actually enforced
// rather than silently ignored.
//
// To run: cargo test -- --ignored redis_auth
//
// Prerequisites:
// - `podman` (or an aliased `docker`) available on PATH and able to pull/run images
//   without sudo, matching the existing run-postgres-dev.ps1-style local setup.
//
// This test is fully self-contained: it starts its own disposable Redis container
// (configured with `--requirepass`) on a host port Podman assigns, and removes it
// when done via AuthedRedisTestContainer's Drop impl.
//
// See docs/redis-security.md for why there's no equivalent TLS test in this file --
// short version: this deployment doesn't terminate TLS at the `redis` crate today,
// so a test exercising `rediss://` wouldn't reflect how Redis is actually reached in
// production, and would need a new Cargo feature + certificate setup to mean
// anything. See that doc for the full reasoning and the trigger for revisiting it.

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use app_home_services::infrastructure::rate_limiter::redis::RedisRateLimiter;

const TEST_PASSWORD: &str = "test-password-for-apphome-redis-auth-check";

/// Container names must be unique per invocation: the three tests in this file run
/// in parallel in one process, so `std::process::id()` alone would collide and make
/// every `podman run` after the first fail with "name already in use".
static NEXT_CONTAINER_ID: AtomicU32 = AtomicU32::new(0);

/// Manages a disposable, password-protected `redis:7-alpine` container for this test
/// only, via `podman`. Names the container using this process's PID so two test runs
/// never collide, and force-removes it on drop.
struct AuthedRedisTestContainer {
    name: String,
    port: u16,
}

impl AuthedRedisTestContainer {
    fn start() -> Self {
        let name = format!(
            "apphome-redis-auth-test-{}-{}",
            std::process::id(),
            NEXT_CONTAINER_ID.fetch_add(1, Ordering::Relaxed)
        );

        crate::integration::run_redis_container(
            &name,
            &[
                "docker.io/redis:7-alpine",
                "redis-server",
                "--requirepass",
                TEST_PASSWORD,
            ],
        );

        // Built before looking up the port, so Drop removes the container even if
        // that lookup panics.
        let mut container = Self { name, port: 0 };
        container.port = crate::integration::published_redis_port(&container.name);
        container.wait_until_ready();
        container
    }

    fn url_with_password(&self, password: &str) -> String {
        // `localhost`, not `127.0.0.1`: podman's port forwarding on Windows/WSL
        // relays to the IPv6 loopback (::1), and `127.0.0.1` is unreachable there.
        format!("redis://:{password}@localhost:{}", self.port)
    }

    fn url_without_password(&self) -> String {
        format!("redis://localhost:{}", self.port)
    }

    /// Polls with a real, correctly-authenticated connection attempt until the
    /// container is actually accepting Redis commands, since `podman run -d` returns
    /// as soon as the container process starts, not once Redis inside it is ready.
    fn wait_until_ready(&self) {
        let addr = self.url_with_password(TEST_PASSWORD);
        let deadline = std::time::Instant::now() + Duration::from_secs(15);

        loop {
            let ready = std::thread::spawn({
                let addr = addr.clone();
                move || {
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    rt.block_on(async {
                        redis::Client::open(addr.as_str())
                            .ok()?
                            .get_connection_manager()
                            .await
                            .ok()
                    })
                }
            })
            .join()
            .expect("readiness check thread panicked")
            .is_some();

            if ready {
                return;
            }

            assert!(
                std::time::Instant::now() < deadline,
                "test Redis container never became ready within 15s"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

impl Drop for AuthedRedisTestContainer {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["rm", "-f", &self.name])
            .output();
    }
}

#[tokio::test]
#[ignore]
async fn connects_successfully_with_the_correct_password() {
    let container = AuthedRedisTestContainer::start();

    let result = RedisRateLimiter::connect(
        &container.url_with_password(TEST_PASSWORD),
        10,
        300,
        "auth-test-correct",
    )
    .await;

    assert!(
        result.is_ok(),
        "connecting with the correct password should succeed"
    );
}

#[tokio::test]
#[ignore]
async fn rejects_connection_with_the_wrong_password() {
    let container = AuthedRedisTestContainer::start();

    let result = RedisRateLimiter::connect(
        &container.url_with_password("definitely-the-wrong-password"),
        10,
        300,
        "auth-test-wrong",
    )
    .await;

    assert!(
        result.is_err(),
        "connecting with the wrong password must fail -- if this succeeds, auth \
         enforcement is broken (or not actually enabled on the server)"
    );
}

#[tokio::test]
#[ignore]
async fn rejects_connection_with_no_password_at_all() {
    let container = AuthedRedisTestContainer::start();

    let result =
        RedisRateLimiter::connect(&container.url_without_password(), 10, 300, "auth-test-none")
            .await;

    assert!(
        result.is_err(),
        "connecting with no password to a --requirepass server must fail"
    );
}
