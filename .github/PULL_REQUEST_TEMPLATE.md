## Summary

<!-- Briefly describe the motivation, caller-facing behavior change, and affected crates/modules. -->

- **Related Issue / Milestone**:
- **Affected Scope**: (e.g. `crates/kernel`, `crates/admin/web`, `bridges/im-bridge`, `docs/`)

## Contract & Compatibility

- [ ] Followed the `plan → dev → test → review` workflow in [`AGENTS.md`](AGENTS.md)
- [ ] Any SQLite schema changes are strictly additive (zero destructive `ALTER TABLE` / `DROP TABLE`) and preserve replay/backup compatibility
- [ ] Cross-audience privacy boundaries (`PrivateStrict` / `ShareableProfile` / `PublicRoom`, `MembershipProof`, output leak guards) remain intact
- [ ] Core crates, templates, and docs remain 100% persona-neutral and account-neutral

## Verification Evidence

<!-- Paste the exact commands run and observed pass/fail results. -->

```bash
./scripts/prod-check.sh
./scripts/check-neutrality.sh
```

- [ ] `./scripts/prod-check.sh` passed with zero warnings (Rust fmt, strict clippy, pure-Rust TLS, workspace tests, Admin WebUI, `@silian/im-bridge`, Python `-O` & zero `assert`, neutrality gate)
- [ ] `./scripts/check-neutrality.sh` passed with 0 violations (zero secrets, personal paths, emails, or real IDs)
- [ ] Added or updated offline deterministic unit/integration tests covering the change
- [ ] Updated relevant documentation (`README.md`, `README_CN.md`, `docs/architecture/`, etc.) if public behavior changed
