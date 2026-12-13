<!-- SPECKIT START -->
The active work is a documentation audit: every user-facing doc (`README.md`,
`docs/modules/*.md`, `docs/adr/`, `docs/alerting.md`) and the agent context file
are being verified against the actual code layout after the modular monolith
crate split (#191) and the composition-root split. Stale references being fixed
include rate limiters/blacklists attributed to `crates/auth/` instead of
`crates/infrastructure/`, the "nightly toolchain" requirement (CI is stable),
CORS/`/metrics` listed as ignored integration tests (they are in-process in
`tests/router_test.rs`), and the `.layer` vs `.route_layer` `/metrics` wiring.
See the "Active" section below for the current step.
<!-- SPECKIT END -->

## Project State (auto-updated by opencode)

### Architecture
Modular monolith with DDD + hexagonal architecture. Bounded contexts: `crates/auth/`, `crates/profiles/`, `crates/admin/`, `crates/shared/`, `crates/infrastructure/`. Main crate `src/` acts as composition root. Each context owns its domain, application ports/use-cases, adapters, and config. Infrastructure crate (`crates/infrastructure/`) provides db pool, telemetry/logging/metrics, rate limiter setup — shared by all bounded contexts. `src/api_doc.rs` contains the combined OpenAPI spec across all bounded contexts.

### Completed
- **DDD**: `UserAggregate` with domain events, aggregate methods (`add_session`, `invalidate_session`, `rotate_session`, etc.), `User::new()` with `validate_invariants()`.
- **Use cases**: `login_with_password`, `login_with_google`, `logout`, `refresh_token` — each returns `Vec<Event>`, published via `EventBus`.
- **Rate limiters in `crates/infrastructure/`**: `RateLimiter` trait in `shared::ports`, `memory.rs`/`redis.rs` implementations + `build_rate_limiters` under `crates/infrastructure/`.
- **Outbound adapters in `crates/auth/src/adapters/`**: postgres repos, JWT (`jwt_service.rs`), GoogleAuth, audit event handler.
- **Settings modular**: `auth::config::auth_settings::AuthSettings` + `shared::config::settings::Settings` (infra-only) + `infrastructure::config::Settings` (re-export from shared).
- **Infrastructure crate extracted**: `crates/infrastructure/` with `database::create_pool`, `telemetry::logging::init_logging`, `telemetry::metrics::install_prometheus_recorder`, `rate_limiter_setup::build_rate_limiters` + tests. `run_migrations` kept in `src/main.rs` due to `sqlx::migrate!` path resolution.
- **Inbound HTTP handlers moved into `crates/auth/`**: `login_routes.rs`, `logout_routes.rs`, `refresh_routes.rs`, `oauth_callback.rs`, `responses.rs` under `crates/auth/src/adapters/inbound/`; JWT extraction middleware (`AuthenticatedUser`/`JwtVerification`) in `crates/shared/src/auth.rs`; `health_check` in `src/health.rs`; combined OpenAPI spec in `src/api_doc.rs`. `AppState` now lives in `auth::state::AppState` (no longer depends on `Settings`; takes `trusted_proxy_ips: Vec<IpAddr>` directly). `src/lib.rs` is a thin re-export layer.
- **All tests pass** (111 non-ignored + 7 admin crate tests + 49 ignored integration), 0 clippy warnings, fmt clean.
- **HTTP security headers (#90)**: HSTS, X-Content-Type-Options, X-Frame-Options, Referrer-Policy applied to every response via `tower-http` (`SetResponseHeaderLayer::overriding`). CSP deliberately omitted (JSON API; Swagger UI incompatible). In-process test `security_headers_are_applied_to_every_response_including_404s` in `tests/router_test.rs` validates all four.
- **CI dependency security (#91)**: `cargo-audit` + `cargo-deny` jobs in CI; `deny.toml` with license allow-list, private workspace crates, `publish=false` on all 6 packages.
- **New bounded context: `crates/profiles/`**: User profiles context with `user_profiles` table, `ProfileRepository` port, Postgres implementation, value objects (`AvatarUrl`, `Bio`), use cases (`get_profile`, `update_profile`). HTTP handlers with JWT extraction (no base64 dep). Combined OpenAPI spec in `src/api_doc.rs` (replaces `auth::api_doc::ApiDoc`). Contracts at `specs/005-user-profiles/contracts/`.
- **New bounded context: `crates/admin/`**: Admin user management context. Extends `users` table with `role` column (migration 007). `Role` value object (user/admin), `AdminUser` entity, `AdminRepository` port, Postgres implementation, use cases (`list_users`, `get_user`, `update_user_role`). Admin guard checks JWT + DB role. Contracts at `specs/006-admin/contracts/`. Routes: `GET /api/admin/users`, `GET /api/admin/users/{id}`, `PUT /api/admin/users/{id}/role`. Admin self-demotion blocked (#92): `update_user_role` takes `actor_id` and returns `CannotChangeOwnRole` (403) when `actor_id == user_id`.
- **Dependency graph**: `shared` is the leaf; `auth`, `infrastructure`, `profiles` and `admin` each depend only on `shared` (no context depends on another, and none depends on `infrastructure`); the root crate `src/` (composition root) depends on all of them.
- **Bcrypt cost 12 (OWASP) (#94)**: centralized `DEFAULT_BCRYPT_COST = 12` + fail-fast `BCRYPT_COST` override (`validate_bcrypt_cost`, `12..=31`); timing-safe not-found path uses a per-cost precomputed dummy hash cache.
- **Bounded bcrypt concurrency (#175)**: `BcryptLimiter` (`bcrypt_task.rs`) routes every hash/verify through `spawn_blocking` with a `BCRYPT_MAX_CONCURRENT` semaphore (max 512, Tokio's blocking-pool ceiling).
- **Composition root split (#191)**: `build_router` (in `src/router.rs`) and `build_cors_layer` (in `src/cors.rs`) extracted out of `main` so the app is constructible/testable in-process; background pollers/flusher moved to `infrastructure::telemetry::pollers`.
- **Spec plans synced with code layout (#194)**: `specs/{001,002,003,004,008,010}/plan.md` (+ 003's data-model/research/maintenance/quickstart) updated from the pre-split flat `src/` tree to the current `crates/` + composition-root layout; stale test names corrected (`openapi_spec_served`, `openapi_coverage`, `markdown_contract_consistency`); `tests/integration/security_headers_test.rs` → in-process `tests/router_test.rs` assertions.
- **Documentation audit**: README, `docs/modules/*.md`, `docs/adr/0001`, `docs/alerting.md` and this file verified against the code. Fixed: rate limiters/blacklists listed as `auth` adapters (they live in `crates/infrastructure/`), "nightly" toolchain (CI and edition 2024 are stable), CORS/`/metrics` listed as ignored integration tests (in-process in `tests/router_test.rs`), `/metrics` wiring described with `.layer` instead of `.route_layer`, missing `BCRYPT_*`/`TLS_*`/`RUST_LOG` config rows, missing `CannotChangeOwnRole`/`actor_id` in admin, `avatar_url` type (`VARCHAR(500)`), undocumented `telemetry::pollers`, duplicate `## Ports` heading in `shared.md`, and the ADR claim that contexts depend on `infrastructure`.

### Active
- `docs/` audit: README, per-module docs, ADR and agent context verified against the current code (adapters moved to `crates/infrastructure/`, stable toolchain, in-process test suites, `/metrics` `route_layer`, `admin` self-demotion, TLS settings, `telemetry::pollers`). See the SPECKIT block above.

### Blocked
- (none)

### Next
Add admin unit tests, or start another bounded context. Optional follow-up: `specs/001|002|003/tasks.md` still carry historical pre-split paths (already covered by a "post-crate-split" note); `specs/003-openapi-docs/tasks.md` T032b references `tests/openapi_status_codes_observable.rs`, which no longer exists.
