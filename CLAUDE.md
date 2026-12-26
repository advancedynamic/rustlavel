# Rustlavel — notes for AI and coding agents

Rustlavel is a full-stack Rust web framework inspired by **Laravel 13**, built **from scratch** — no Axum, no SeaORM; Tokio is the only large dependency. The full vision and the order of work are in `ROADMAP.md`. Read it before starting a feature.

## Commands

The Cargo workspace is `framework/`, not the repository root. Run `cargo` from there; `framework/rust-toolchain.toml` pins the toolchain CI uses (the MSRV in `framework/Cargo.toml` is separate and lower).

```sh
cd framework
cargo test --workspace --all-features
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo fmt --all -- --check          # CI runs this first; `framework/rustfmt.toml` holds the one setting

cargo test -p rustlavel-db --all-features --lib a_pool_never_opens      # one unit test, by name substring
cargo test -p rustlavel-db --all-features --test sqlite                 # one integration test file
cargo test -p rustlavel-db --all-features --test postgres -- --nocapture  # shows skip messages

cargo build -p rustlavel-cli                       # then, to scaffold against this checkout:
# cd to a directory outside the repo; `new` takes a bare name, not a path
# <repo>/framework/target/debug/rustlavel new app --local <repo>/framework --yes
```

**Tests that need a server skip themselves and still report `ok`.** To run them for real (from the repository root):

```sh
./docker/up.sh db                  # groups: db ldap search otel secrets; no argument = all
eval "$(./docker/env.sh db)"       # only the groups that are up: set-but-unreachable fails
(cd framework && cargo test --workspace --all-features --no-fail-fast -- --nocapture) 2>&1 | tee /tmp/rustlavel-tests.log
./check-skips.sh /tmp/rustlavel-tests.log DATABASE_URL MYSQL_URL   # name each variable you set
./docker/down.sh                   # removes volumes and certificates too
```

`docker/env.sh` does not set `REDIS_URL`, or the `LEDGER_`, `BILLING_`, `PAYMENT_` and `OAUTH_TEST_DATABASE_URL` that `.github/workflows/ci.yml` sets; the compose file has no Redis at all. CI also runs the database-backed packages a second time against MySQL, which has found bugs PostgreSQL never showed. See `docker/README.md` for the fixtures.

`./check-features.sh` (repository root) checks the meta-crate with each feature alone and every crate by itself. `--all-features` cannot catch a package that only builds because another is enabled, and `default = []`.

The workspace run does not cover two things CI checks separately: `examples/blog` (`cargo build` inside it), and the starter kit templates in `rustlavel-cli/templates/`, which are only compiled once scaffolded (scaffold as above with `--with auth-kit`, then `cargo test` and clippy with `-D warnings` in the result).

## Repository layout

- `ROADMAP.md` — vision, design principles, phases, and the decisions already made.
- `framework/` — **the framework** (one Cargo workspace). Every framework crate lives here.
- `examples/blog/` — a worked example application. Its own workspace, depending on the framework by path; deliberately not a member of the framework workspace.
- Process and agent documentation (this file included) stays at the root, outside `framework/`.

## The workspace (`framework/crates/`)

- `rustlavel` — the meta-crate an application imports. Optional packages are enabled through feature flags, and what is not enabled is never compiled. The `App` builder lives here.
- `rustlavel-core` — config, a `.env` loader written here, `Json`, the typed `Context`, the instrumentation event bus, and the typed application-event dispatcher.
- `rustlavel-http` — an HTTP/1.1 server on Tokio TCP (not hyper), the `Router`, middleware, the development error page, `TestClient`, and the `Plugin` trait.
- `rustlavel-cli` — the `rustlavel` binary: `new` (with `--with`), `serve`, `make:*`, `doctor`, `build`, `key:generate`. Commands that need the application itself (`route:list`, `migrate`, `db:seed`, `queue:work`) are forwarded to the project's own binary, the way Loco does it.
- `rustlavel-macros` — `#[derive(Model)]`, a proc macro written by hand with no syn or quote.
- Everything else is an optional package, listed with its purpose in the crate table in `README.md`. One crate per package; never merge two.
- **OAuth is split in two, and the split is deliberate.** `rustlavel-oauth` holds the wire vocabulary (`Scopes`, the RFC 6749 error codes, PKCE, `TokenResponse`, percent-encoding) *and* the client half; `rustlavel-oauth-provider` depends on it for those types so both ends agree on the format by construction rather than by review. Never duplicate a wire type across the two. Note that `rustlavel-auth::tokens::Scopes` is a separate, simpler type on purpose — API tokens must not drag an OAuth dependency into the auth crate.

## How the pieces connect

- **Wiring is one explicit line per package.** A package that adds routes, middleware or state implements `Plugin` (`rustlavel-http/src/plugin.rs`) and the application passes it to `App::plugin`; services are read back from the typed context (`req.state::<T>()`).
- **Observability hangs off the instrumentation bus in `rustlavel-core`.** Telescope, metrics, OTel and the debug bar consume events that are already emitted rather than hooking each package.
- **The CLI is also a code distributor.** The starter kits are files under `rustlavel-cli/templates/`, embedded with `include_str!` and listed by hand (see `auth_kit.rs`). They belong to the user's project once written, and `rustlavel upgrade` (`upgrade.rs`) merges newer versions three ways, fetching the old base from crates.io.
- **Validating a request names who may submit it.** `validate_authorized` and `Validator::authorized` take an `Authorization` and there is no version without one; `validate` and `Validator::from_request` are deprecated for that reason. Generated and example code uses `Authorization::anyone()` visibly rather than leaving the question out.
- **Documentation is hand-written HTML in `docs/`.** `rustlavel-cli/tests/docs.rs` fails when a code block in the guide, cookbook or index page calls a method the framework does not define.

## Design rules (not optional)

1. **Do not add a third-party dependency for something that can be written here.** From scratch is a product decision, not a preference. Tokio is fine; Axum, hyper, SeaORM, dotenv, serde, regex and syn are not. **There are two exceptions: cryptography, and SQLite** (see below — it has no protocol to write, so the only question is whose binding to use). argon2, sha2, sha1, hmac, aes-gcm, md-5 and rustls/tokio-rustls/webpki-roots are allowed and should be used — writing your own cipher, KDF, MAC or TLS stack is a vulnerability, not an achievement. Put a comment in `Cargo.toml` saying why the exception applies. **rustls is configured with the `aws_lc_rs` provider and `prefer-post-quantum`, not `ring`** — that is what puts the X25519MLKEM768 hybrid key exchange first in the ClientHello. Do not switch it back, and do not enable two providers at once: rustls then refuses to guess and `ClientConfig::builder()` panics at runtime. `rustlavel-client` has a test that fails if the hybrid stops leading.
2. **No runtime magic.** No reflection, no auto-discovery. Everything is explicit in the user's `main.rs` or generated by the CLI (the migration registry, for instance). Laravel's facades are replaced by compile-time extractors and dependency injection.
3. **DX is a feature.** Macro and compiler errors must read like something a person wrote, and APIs are shaped to feel like Laravel: `r.get(...)`, `Schema::create(...)`, `make:controller`.
4. **Packages are opt-in.** A new feature is a new crate plus a feature flag on the `rustlavel` meta-crate — never an addition to core.
5. **Creating a crate:** write `src/lib.rs` in the same step as `Cargo.toml`, never before it. A crate directory holding a `Cargo.toml` with no target makes the entire workspace fail to load, for everyone. A new package also needs: `rust-version.workspace = true` (the MSRV is not inherited otherwise), an entry in `[workspace.dependencies]`, an optional dependency plus feature in the meta-crate (also added to `full`), an entry in `PACKAGES` in `rustlavel-cli/src/new.rs` (tests there compare it with the meta-crate's features), and a row in the README table.
6. **Tests run concurrently.** Never share a fixture directory, a fixed port, or global state between tests. Give each test its own name-spaced fixture, or serialise with a `static Mutex` when the state really is process-wide.
7. **TLS for PostgreSQL and MySQL lives in `rustlavel-db/src/tls.rs`** — `TlsMode` (the five `sslmode` values), `DbStream` (the plain-or-encrypted socket) and the handshake. Only the *asking* is protocol-specific and belongs in each driver: PostgreSQL's `SSLRequest`, MySQL's `CLIENT_SSL`. SQL Server keeps its own stream type because it tunnels the handshake inside TDS. The default is `sslmode=prefer`, which guarantees nothing on purpose — do not describe it as encrypted, and do not quietly downgrade a mode a user asked for.
8. **Credentials can rotate under a live pool.** `rustlavel-db/src/credentials.rs` holds a shared username/password plus a generation counter; every driver calls `config.resolved()` on the way into a connect, and the pool retires connections opened under a superseded generation. Measured, not assumed, and the three databases differ (`tests/revocation.rs`): PostgreSQL and MySQL let an open connection outlive its account, so rotation interrupts nothing; SQL Server refuses to drop a login that is connected at all, so revoking one means killing its sessions first. The rule for all three is the same — retire the old connections *before* the old lease is revoked. `rustlavel-db` must never depend on `rustlavel-vault`; the application does the wiring.
9. **A pool connection goes back into the idle queue before its permit is released.** `PooledConnection`'s `Drop` pushes it synchronously, which is why `rustlavel-db/src/pool.rs` guards the idle queue with a `std::sync::Mutex` rather than tokio's: `Drop` cannot `await`. It used to hand back through `tokio::spawn`, which released the permit first — the next caller won it, found the queue not yet refilled, and opened another connection. Measured: a pool allowed two opened five. Do not "simplify" the hand-back into a task. `a_pool_never_opens_more_connections_than_it_is_allowed` fails if the order is ever reversed, and no lock on that queue may be held across an `await`.
   **An idle connection is pinged on the way out, never retried after.** `acquire` asks a connection that sat idle more than a second whether it is alive (`DriverConnection::ping`), on the *bare* connection before it is wrapped in a `PooledConnection` — wrapped first, a cancelled acquire would run `Drop` and push a half-read connection back. Lost-connection retry exists in exactly one place, `Database::begin`, because nothing has run yet; a statement that fails mid-flight is never re-run, since it may already have been applied. `tests/idle_death.rs` kills a real backend to check both.
10. **The database layer is split in two.** A `Dialect` (in `rustlavel-db/src/dialect.rs`) holds what SQL databases disagree about; a `Driver` (in `driver.rs`) holds the wire protocol. Everything above that line — query builder, schema builder, migrator, ORM — is written once and must stay database-agnostic. The PostgreSQL driver is the reference implementation; a new driver should read as though the same person wrote it.
11. Verify with `cargo test --workspace --all-features` and `cargo clippy --workspace --all-features --all-targets` — zero warnings — from inside `framework/`, before claiming anything is finished.

## Releasing

- All crates share one version, written in `framework/Cargo.toml` both under `[workspace.package]` and on every `[workspace.dependencies]` entry; `Cargo.lock` changes with it.
- Add the entry to `CHANGELOG.md`, then run `python3 docs/build-changelog.py` to regenerate `docs/changelog.html` (never edit that file by hand).
- `./publish.sh --dry-run`, then `./publish.sh`: publishes in the order `publish-order.py` computes and resumes if interrupted. A published version cannot be withdrawn, only yanked.

## Project context

- Published to GitHub under `advancedynamic` (not `galihlasahido`); gh multi-account over HTTPS.
- **This machine has two GitHub accounts, and the repository pins itself to the right one.** `gh`'s credential helper only ever returns a token for whichever account is *active*, so anything that ran `gh auth switch` — including another agent — used to make the next push fail with a 403 naming the wrong user. A username in the remote URL does not help; `gh auth git-credential` ignores it. The fix is in `.git/config`: the inherited helper list is reset for `github.com`, and a repo-local helper calls `gh auth token --user advancedynamic`, which returns that account's token whatever is active. It is repo-local, so it is not in the tree and a fresh clone needs it again:

  ```sh
  git config --local --add credential.https://github.com.helper ""
  git config --local --add credential.https://github.com.helper \
    '!f() { test "$1" = get && printf "username=advancedynamic\npassword=%s\n" "$(gh auth token --user advancedynamic)"; }; f'
  ```
- References: Laravel 13 (slim skeleton, first-party AI SDK, passkeys) for the shape, and Loco.rs as the competitor to measure against.
- Supported databases: PostgreSQL, MySQL, SQL Server, and SQLite behind the `sqlite` feature. **Oracle is deliberately excluded** — its network protocol has never been published, so a driver means either wrapping the proprietary OCI library or a multi-year reverse-engineering effort. `ROADMAP.md` records the reasoning.
- **SQLite is the one driver that is not a wire protocol, and the one dependency on C.** It is not a server: the library *is* the database, so there is nothing to write from scratch in the sense the other three are. It links `rusqlite` with `bundled`, which compiles SQLite from the vendored amalgamation so every machine and CI runs the identical engine. Off by default — a build that does not enable `sqlite` compiles no C and needs no C compiler. Two things about it are load-bearing and easy to undo by accident: the driver switches **foreign keys on** for every connection (SQLite leaves them off, unlike the other three, so a migration proved here would behave differently on a server), and `:memory:` is opened through a **shared-cache URI** with a keepalive connection rather than `open_in_memory()`, so every connection addresses one database whatever the pool does — see `sqlite/connection.rs`.
