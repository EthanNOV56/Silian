# Contributing to Silian

Thank you for your interest in contributing to **Silian**!

Silian is built with an AI-Native, contract-first engineering workflow and strict production-readiness gates. Whether you are a human contributor or collaborating alongside coding agents, please follow the standards below.

---

## 1. Engineering Workflow (`AGENTS.md`)

Non-trivial changes follow the four-role contract loop documented in [`AGENTS.md`](AGENTS.md) and [`docs/workflow/`](docs/workflow/):

1. **[`plan`](docs/workflow/plan.md)** — Define caller-facing contracts, invariants, acceptance criteria, and compatibility guarantees before writing code.
2. **[`dev` (`coding`)](docs/workflow/coding.md)** — Implement production code along clean crate boundaries without violating architectural invariants.
3. **[`test`](docs/workflow/test.md)** — Verify behavior with deterministic, offline-capable unit, integration, and E2E tests using synthetic fixtures only.
4. **[`review`](docs/workflow/review.md)** — Audit diff scope, security/privacy invariants, dependency hygiene, and full gate outputs before merging.

---

## 2. Production-Readiness Standards

Every pull request must satisfy [`docs/workflow/production-readiness.md`](docs/workflow/production-readiness.md):

- **Rust (Edition 2024)**:
  - `unsafe_code = "deny"` in all production targets.
  - Zero `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `unreachable!()`, raw byte/string slicing, or direct indexing in production code (enforced via `[workspace.lints]` in `Cargo.toml`).
  - Pure-Rust TLS (`rustls`) only — `openssl`, `openssl-sys`, `native-tls`, and `foreign-types` are banned via [`deny.toml`](deny.toml).
  - Centralize external crate versions in `[workspace.dependencies]`.
  - Use explicit connect/total timeouts and bounded response body reads on all outbound HTTP calls, and `silian_protocol::constant_time_eq` for secret comparisons.
- **TypeScript (`crates/admin/web` and `bridges/im-bridge`)**:
  - `strict: true` and `noUncheckedIndexedAccess: true`.
  - Zero non-null assertions (`!`) in production source files.
- **Python (`sdk/python/` and `plugins/examples/`)**:
  - Zero third-party runtime `pip` dependencies (standard library only).
  - Zero runtime `assert` statements in production code; must compile cleanly with `python3 -O -m py_compile`.
- **Neutrality & Zero-Leak Hygiene**:
  - Core crates, templates, docs, and tests must remain 100% persona-neutral and free of personal paths, real account IDs, API keys, or private credentials.
  - Never commit `.env`, `local.toml`, private persona packs, or production SQLite databases.

---

## 3. Running Local Verification Gates

Before opening a pull request, run the all-in-one production readiness check from the repository root:

```bash
# Daily development & PR gate
./scripts/prod-check.sh

# Release / migration gate (adds release build + zero libssl/libcrypto ldd check)
./scripts/prod-check.sh --release
```

Individual component commands:

```bash
# Admin WebUI v2 (must be built before compiling silian-admin)
(cd crates/admin/web && pnpm install --frozen-lockfile && pnpm run typecheck && pnpm run test:unit && pnpm run build)

# Rust workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# IM Bridge framework
(cd bridges/im-bridge && pnpm install --frozen-lockfile && pnpm run typecheck && pnpm run build && pnpm run test:unit)

# Python SDK & example sidecar
python3 -O -m py_compile sdk/python/silian_mcp/*.py plugins/examples/hello-sidecar/server.py
python3 -m unittest discover -s plugins/tests -p 'test_*.py'

# Neutrality & leak gate
./scripts/check-neutrality.sh
```

---

## 4. Submitting a Pull Request

1. Fork the repository and create a focused branch from `main`.
2. Keep commits clean, atomic, and well-described (why the change is needed and what verification was run).
3. Ensure `./scripts/prod-check.sh` passes with zero warnings.
4. Open a pull request describing the user-visible impact, architectural/schema changes (remember SQLite schema migrations are strictly additive), and verification commands executed.

By submitting a contribution, you agree that your work will be licensed under the [GNU Affero General Public License v3.0 (AGPL-3.0)](LICENSE).
