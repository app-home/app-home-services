# Module: Infrastructure (`crates/infrastructure/`)

## Purpose

Cross-cutting infrastructure services consumed by all bounded contexts. Provides database pool creation, telemetry (logging + metrics), rate limiter setup, and the `/metrics` IP allowlist guard. Re-exports `shared::config::settings::Settings`. Has no domain logic or HTTP endpoints of its own.

## Dependencies

| Crate | Role |
|-------|------|
| `shared` | `Settings` config, `RateLimiter` trait, `net::resolve_client_ip`, `api::ErrorResponse` |
| `axum` | Middleware/extractor types for the `/metrics` guard (`metrics_guard`) |

## Modules

### `database`

```rust
pub async fn create_pool(settings: &Settings) -> Result<PgPool, sqlx::Error>
```

PostgreSQL connection pool, tuned from `Settings`' `db_*` fields (all configurable via env vars, all optional with defaults -- see Configuration below): `db_max_connections` (default 10), `db_min_connections` (default 0), `db_acquire_timeout_seconds` (default 30), `db_idle_timeout_seconds` (default 600, `0` = disabled), `db_max_lifetime_seconds` (default 1800, `0` = disabled). Called once at startup in `main.rs`; the resulting `PgPool` is cloned (cheap -- it wraps an internal `Arc`) into every bounded context's repositories, and separately into the router as an `Extension` for `/api/health`'s connectivity check.

### `config`

Re-exports `shared::config::settings::Settings` — no additional logic.

### `telemetry`

**Logging** (`telemetry::logging`):
- `init_logging()` — `tracing-subscriber` with `EnvFilter` from `RUST_LOG` (default: `info`)

**Metrics** (`telemetry::metrics`):
- `install_prometheus_recorder()` — Installs Prometheus recorder, returns `PrometheusHandle` used by `GET /metrics`
- Custom metrics: `rate_limiter_redis_errors_total{scope="login"|"refresh"}`, `access_token_blacklist_redis_errors_total`, `access_token_revocation_outbox_pending`, `db_pool_size`, `db_pool_idle` — all republished by `telemetry::pollers` (see below); full descriptions live in the README's Metrics & Alerting section.

**Pollers** (`telemetry::pollers`): the background tasks that republish in-process counters as Prometheus metrics, so `main.rs` stays a wiring file:
- `spawn_backend_error_counter_poller(rate_limiter_counters, blacklist_counter)` — every 15s, republishes both Redis-error counters
- `spawn_db_pool_metrics_poller(pool)` — every 15s, republishes `db_pool_size` / `db_pool_idle`
- `spawn_access_token_revocation_flusher(flusher, interval)` — runs the durable-revocation outbox sweep and republishes `access_token_revocation_outbox_pending`

### `metrics_guard`

IP allowlist for `GET /metrics`, applied as an Axum middleware scoped to just that route (not the whole router):

```rust
pub struct MetricsGuardConfig { pub allowed_ips: Vec<IpAddr>, pub trusted_proxy_ips: Vec<IpAddr> }
pub fn is_metrics_access_allowed(ip: IpAddr, allowed_ips: &[IpAddr]) -> bool
pub async fn metrics_ip_allowlist(...) -> Response  // the actual middleware fn
```

- `is_metrics_access_allowed` is a standalone, synchronous, unit-tested pure function -- the actual allow/deny decision, kept separate from the `axum`-specific middleware wrapper so it can be tested directly against IP addresses.
- Empty `allowed_ips` (the `METRICS_ALLOWED_IPS` default) means no restriction -- backward compatible with the endpoint's pre-existing unrestricted behavior.
- Loopback is always allowed regardless of the configured list.
- Resolves the caller's IP via `shared::net::resolve_client_ip`, the same trusted-proxy-aware logic login/refresh rate limiting uses, so this is correct behind a reverse proxy too.

### `rate_limiter`

| Adapter | Use Case |
|---------|----------|
| `MemoryRateLimiter` | In-memory, single-instance only (no shared state between instances) |
| `RedisRateLimiter` | Redis-backed, multi-instance; during a Redis outage every operation is replayed against an in-memory shadow |

**Redis outage behaviour** (see #89): if Redis is reachable at startup but fails later, a failed Redis operation falls back to an internal `MemoryRateLimiter` shadow within a 250ms timeout (see `REDIS_TIMEOUT`) rather than stalling the request or dropping rate limiting entirely — each operation (`check`, `record_attempt`, `try_check_and_record`, `remaining_attempts`) is replayed against the shadow with the same per-IP budget, so brute-force protection stays active on *this* instance. The shadow is not synchronized with Redis: it starts cold on the first failure, so an IP that already exhausted its Redis budget gets a fresh allowance once the shadow takes over. The shadow is bounded in memory (`MAX_ENTRIES` + expired-entry cleanup) and only covers a single instance: while Redis is down, each replica enforces its own budget and cross-instance coordination is lost. Every Redis failure (and timeout) is still counted in `rate_limiter_redis_errors_total` and logged, and `ConnectionManager` reconnects automatically; once Redis is back, operations return to Redis and the shadow is ignored.

### `rate_limiter_setup`

```rust
pub async fn build_rate_limiters(settings: &Settings)
    -> Result<(Arc<dyn RateLimiter>, Arc<dyn RateLimiter>, RateLimiterErrorCounters)>
```

- Login and refresh each get their own limiter (separate key namespace)
- `REDIS_URL` unset → `MemoryRateLimiter` (single-instance safe)
- `REDIS_URL` set → `RedisRateLimiter` (startup error if Redis unreachable)
- Returns `RateLimiterErrorCounters` — shared `AtomicU64` handles for Redis error polling

### `access_token_blacklist`

The access-token revocation list (see `docs/modules/auth.md` and #88). Backends:

| Adapter | Description |
|---------|-------------|
| `memory::MemoryAccessTokenBlacklist` | In-memory `HashMap` + TTL, never errors, single-instance only |
| `redis::RedisAccessTokenBlacklist` | `SET acl:revoked:{jti} 1 EX {ttl}` / `EXISTS` on Redis, shared across instances, fail-open on errors (250ms `REDIS_TIMEOUT` per call) |
| `durable::DurableRevocationBlacklist` | Decorator over the Redis backend (see #140): when Redis rejects a revoke, the revocation is journaled in Postgres (`access_token_revocation_outbox`) and retried by a flush worker (`flush_pending`) until it lands. `is_revoked` checks an in-process pending set first, so this instance rejects a journaled-but-unflushed token immediately. |

### `access_token_blacklist_setup`

```rust
pub async fn build_access_token_blacklist(settings: &Settings, pool: &PgPool)
    -> (Arc<dyn AccessTokenBlacklist>, AccessTokenBlacklistErrorCounter,
        Option<Arc<DurableRevocationBlacklist>>)
```

- `REDIS_URL` unset → `MemoryAccessTokenBlacklist` (no flusher, `None`)
- `REDIS_URL` set → `DurableRevocationBlacklist` wrapping the Redis backend; the returned `Option<Arc<...>>` handle (when `Some`) lets `main.rs` spawn the flush worker. Unlike the rate limiters, an unreachable `REDIS_URL` is NOT a startup error: the check fails open, so it logs a warning and falls back to in-memory.
- Returns `AccessTokenBlacklistErrorCounter` — shared `AtomicU64` handle for the Redis error poller.

The flush worker (spawned from `main.rs` via `telemetry::pollers::spawn_access_token_revocation_flusher`, every `REVOCATION_FLUSH_INTERVAL_SECONDS`, first tick immediate) publishes `access_token_revocation_outbox_pending` (gauge) after each sweep.

## External Docs

- [Redis Security & TLS](../redis-security.md) — Redis password auth, TLS decision
- [Postgres SSL & TLS](../postgres-ssl.md) — `sslmode` modes, the non-loopback guard, `DB_REQUIRE_SSL`
- [Alerting](../alerting.md) — Prometheus metrics for `rate_limiter_redis_errors_total`

## Configuration

`Settings` (owned by `shared`, re-exported here):

| Env Var | Default | Description |
|---------|---------|-------------|
| `DATABASE_URL` | **required** | PostgreSQL connection string. `sslmode=disable` against a non-loopback host aborts startup (see [Postgres SSL & TLS](../postgres-ssl.md)). |
| `DB_REQUIRE_SSL` | `false` | Force `sslmode=verify-full`, replacing any `sslmode` in `DATABASE_URL` |
| `DB_MAX_CONNECTIONS` | `10` | Max pool connections per instance. `N * DB_MAX_CONNECTIONS` across N instances must stay under Postgres's own `max_connections`. |
| `DB_MIN_CONNECTIONS` | `0` | Idle connections the pool tries to keep pre-warmed |
| `DB_ACQUIRE_TIMEOUT_SECONDS` | `30` | Max wait for a pool connection before failing fast |
| `DB_IDLE_TIMEOUT_SECONDS` | `600` | Idle connection recycling; `0` disables it |
| `DB_MAX_LIFETIME_SECONDS` | `1800` | Forced connection recycling regardless of activity; `0` disables it |
| `SERVER_HOST` | `127.0.0.1` | Bind address |
| `SERVER_PORT` | `3000` | Bind port |
| `TLS_CERT_PATH` | (empty) | PEM certificate chain; set together with `TLS_KEY_PATH` to terminate HTTPS natively (only one of the two is a startup error). Empty = plain HTTP, TLS handled by a reverse proxy |
| `TLS_KEY_PATH` | (empty) | PEM private key matching `TLS_CERT_PATH` |
| `RATE_LIMIT_MAX_ATTEMPTS` | `10` | Max attempts per window |
| `RATE_LIMIT_WINDOW_SECONDS` | `300` | Window duration |
| `CORS_ALLOWED_ORIGINS` | (empty) | Comma-separated; empty = same-origin only |
| `TRUSTED_PROXY_IPS` | (empty) | Comma-separated IPs for X-Forwarded-For trust |
| `METRICS_ALLOWED_IPS` | (empty) | Comma-separated IPs allowed to reach `/metrics`; empty = no restriction; loopback always allowed |
| `ENABLE_SWAGGER` | `false` | Serve `/swagger-ui` and `/api-docs/openapi.json`; disabled by default so the API surface is not exposed (see #86) |
| `REDIS_URL` | (optional) | Selects the shared/multi-instance backend for three independent things: `RedisRateLimiter` (vs. `MemoryRateLimiter`), `RedisAccessTokenBlacklist` wrapped in `DurableRevocationBlacklist` (vs. `MemoryAccessTokenBlacklist`), and whether the durable-revocation flush worker is spawned at all (it's a no-op on the in-memory blacklist, which never journals). Unset selects the in-memory backend for all three (single instance only). |
| `REVOCATION_FLUSH_INTERVAL_SECONDS` | `5` | Flush-worker sweep interval for the durable-revocation outbox (#140); only meaningful when `REDIS_URL` is set |

## Integration

In `src/main.rs` (construction) and `src/router.rs` (`build_router`, route wiring):

```rust
// Logging
app_home_services::infrastructure::telemetry::logging::init_logging();

// Metrics
let metrics_handle = infrastructure::telemetry::metrics::install_prometheus_recorder();

// Database pool (tuned from settings' db_* fields)
let pool = infrastructure::database::create_pool(&settings).await?;

// Rate limiters
let (rate_limiter, refresh_rate_limiter, counters) =
    infrastructure::rate_limiter_setup::build_rate_limiters(&settings).await?;

// Background pollers (counters -> Prometheus, pool gauges, outbox backlog)
telemetry::pollers::spawn_backend_error_counter_poller(counters, blacklist_error_counter);
telemetry::pollers::spawn_db_pool_metrics_poller(pool.clone());
```

The `/metrics` route is built in `src/router.rs` as its own sub-router and merged
into the main app, so the IP allowlist only ever applies to that one path:

```rust
let metrics_router = Router::new()
    .route("/metrics", get(move || std::future::ready(metrics_handle.render())))
    .route_layer(middleware::from_fn(metrics_ip_allowlist))
    .route_layer(Extension(MetricsGuardConfig {
        allowed_ips: settings.metrics_allowed_ips.clone(),
        trusted_proxy_ips: settings.trusted_proxy_ips.clone(),
    }));

app.merge(metrics_router)
```

`route_layer` (not `layer`) is deliberate: `layer` also wraps the sub-router's
fallback, and merging then carries that wrapped fallback into the main router, so
the allowlist would end up gating every unrouted path too -- answering `403`
instead of `404` to any non-allowlisted caller. Covered by
`the_metrics_allowlist_does_not_leak_onto_other_routes` in `tests/router_test.rs`.

`/api/health` needs its own handle to the pool to run its connectivity check:

```rust
app.layer(Extension(pool.clone()))
```
