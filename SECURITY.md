# Security Policy

Security, privacy isolation, and zero-trust boundaries are foundational design goals of **Silian**.

---

## Security Architecture Highlights

Silian enforces multiple defense-in-depth mechanisms across the stack:

- **Memory & Panic Safety**: `unsafe_code = "deny"`, zero `unwrap`/`expect`/`panic!`/unchecked slicing in Rust production targets, and pure-Rust TLS (`rustls` only; zero OpenSSL linkage).
- **Encrypted Secret Custody**: Provider API keys stored in SQLite are encrypted using `ChaCha20-Poly1305` AEAD with a 256-bit Master Key (`SILIAN_MASTER_KEY` or `0600` `<data_dir>/master.key`) and AAD bound to `source_id`. Secrets are excluded from default backups and redacted from all logs and API responses.
- **Admin Hardening**: Admin WebUI defaults to loopback (`127.0.0.1:8174`), requires `>= 16`-byte Bearer tokens compared in constant time (`constant_time_eq`), stores only SHA-256 hashes of session cookies (`HttpOnly; SameSite=Strict`), and enforces same-origin `Origin`/`Referer` CSRF verification on all cookie-authenticated writes.
- **SSRF / LFI / Proxy Guards**: Cloud metadata and link-local ranges (`169.254.0.0/16`, `fe80::/10`, `0.0.0.0/8`, IPv4-mapped IPv6) and URLs with embedded credentials are permanently blocked. Startup-locked local root allowlists protect file ingestion; HTTP redirects are disabled and response bodies are size-bounded.
- **Zero-Trust Sidecar Isolation**: Managed Extended MCP Sidecars run after `env_clear()` with an explicit `env_allowlist`, startup-locked executable/capability specs (`allowed_host_caps`, `allowed_kb_namespaces`), and crash circuit breakers.
- **Cross-Audience Privacy Isolation**: Private memories (`PrivateStrict`) never enter group `Express` prompts and are enforced by scope-filtered retrieval, `MembershipProof`, `Review`, and deterministic post-generation leak guards (`OutputLeakGuard` and `check_group_private_leak`).

---

## Supported Versions

Security fixes are applied to the `main` branch and the latest tagged release.

| Version | Supported |
| --- | --- |
| `main` / latest release | Yes |
| Older snapshots | Best-effort (upgrade recommended) |

---

## Reporting a Vulnerability

**Please do NOT open a public GitHub issue for security vulnerabilities.**

Instead, please report security issues privately using one of the following channels:

1. **GitHub Security Advisories (Preferred)**: Open a private vulnerability report via the repository's **Security → Advisories → Report a vulnerability** page at `https://github.com/EthanNOV56/silian/security/advisories/new`.
2. **Direct Contact**: If GitHub Security Advisories is unavailable, reach out to the repository maintainer via GitHub profile contact information with `[SECURITY]` in the subject line.

Please include:
- A clear description of the vulnerability and affected component/crate;
- Minimal reproduction steps or proof-of-concept using synthetic data only (never send real credentials or private chat logs);
- Potential impact and any suggested remediation.

We aim to acknowledge reports within **72 hours** and coordinate disclosure responsibly once a fix is verified.
