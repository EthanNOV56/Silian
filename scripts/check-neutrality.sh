#!/usr/bin/env bash
set -euo pipefail

# Silian Repository Neutrality & Leak Gate
# Scans all tracked and untracked non-ignored files (including docs/) for:
#   - Personal absolute home paths (/home/<user>, /Users/<user>)
#   - Secret / API key / private key literals & non-placeholder admin tokens
#   - Real MAC address literals
#   - Personal email addresses
#   - Forbidden private files (.env, local.toml, deploy/napcat/, deploy/qq-nt/)
#   - Forbidden third-party unofficial IM client container bundles in deploy/docker/
#   - Hardcoded local.toml references in production Rust code
#   - Required neutral persona/world examples and exclusive example/ directories
#   - Multi-stage in-container Docker build requirements
#   - Optional gitignored developer blocklist (.neutrality-local.txt)

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${REPO_ROOT}"

python3 - <<'PY'
import os
import pathlib
import re
import subprocess
import sys

REPO_ROOT = pathlib.Path.cwd()

def collect_files():
    try:
        subprocess.check_output(
            ["git", "rev-parse", "--is-inside-work-tree"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
        in_git = True
    except (subprocess.CalledProcessError, FileNotFoundError):
        in_git = False

    if in_git:
        tracked = subprocess.check_output(["git", "ls-files"], text=True).splitlines()
        untracked = subprocess.check_output(
            ["git", "ls-files", "--others", "--exclude-standard"], text=True
        ).splitlines()
        return in_git, tracked, sorted(set(tracked + untracked))

    skip_dirs = {
        ".git",
        "target",
        "node_modules",
        "dist",
        ".silian",
        ".silian-quickstart",
        ".debug",
        "__pycache__",
        "data",
    }
    found = []
    for root, dirs, files in os.walk(REPO_ROOT):
        dirs[:] = sorted(d for d in dirs if d not in skip_dirs)
        rel_root = pathlib.Path(root).relative_to(REPO_ROOT)
        for name in sorted(files):
            if name.endswith((".pyc", ".pyo")):
                continue
            rel = (rel_root / name).as_posix() if rel_root != pathlib.Path(".") else name
            found.append(rel)
    return False, found, found

in_git, tracked, all_files = collect_files()
errors = []

# 1. Structural & forbidden private file checks
FORBIDDEN_PREFIXES = (
    "deploy/napcat/",
    "deploy/qq-nt/",
)
for prefix in FORBIDDEN_PREFIXES:
    hits = [f for f in all_files if f.startswith(prefix)]
    if hits:
        errors.append(
            f"[structure] forbidden legacy/private directory present: {prefix} ({len(hits)} file(s))"
        )

FORBIDDEN_EXACT_TRACKED = (
    ".env",
    "local.toml",
    ".neutrality-local.txt",
)
if in_git:
    for forbidden in FORBIDDEN_EXACT_TRACKED:
        if forbidden in tracked:
            errors.append(f"[structure] forbidden private file tracked in git: {forbidden}")
else:
    for forbidden in (".env", "local.toml"):
        if pathlib.Path(forbidden).is_file():
            errors.append(f"[structure] forbidden private file present: {forbidden}")

# Required neutral examples
REQUIRED_EXAMPLES = (
    "personas/example/persona_origin.toml",
    "personas/example/life_profile.toml",
    "personas/example/worldbook.toml",
    "personas/example/draw_profile.toml",
    "worlds/example/world_map.toml",
)
for req in REQUIRED_EXAMPLES:
    if not pathlib.Path(req).is_file():
        errors.append(f"[structure] required neutral example missing: {req}")

persona_dirs = sorted(
    {f.split("/")[1] for f in all_files if f.startswith("personas/") and len(f.split("/")) >= 3}
)
if persona_dirs != ["example"]:
    errors.append(f"[structure] personas/ must contain only ['example'], found: {persona_dirs}")

world_dirs = sorted(
    {f.split("/")[1] for f in all_files if f.startswith("worlds/") and len(f.split("/")) >= 3}
)
if world_dirs != ["example"]:
    errors.append(f"[structure] worlds/ must contain only ['example'], found: {world_dirs}")

# Multi-stage in-container Docker build check & protocol-only deploy hygiene
dockerfile = pathlib.Path("deploy/docker/Dockerfile")
if not dockerfile.is_file():
    errors.append("[structure] deploy/docker/Dockerfile missing")
else:
    df_text = dockerfile.read_text(encoding="utf-8")
    if "COPY target/release/silian" in df_text:
        errors.append("[docker] deploy/docker/Dockerfile must not copy host-built target/release/silian")
    if "AS builder" not in df_text or "cargo build --release --locked" not in df_text:
        errors.append(
            "[docker] deploy/docker/Dockerfile must use multi-stage in-container cargo build --release --locked"
        )

FORBIDDEN_DOCKER_TERMS = ("napcat-docker", "mlikiowa")
for rel in all_files:
    if not rel.startswith("deploy/docker/"):
        continue
    dp = pathlib.Path(rel)
    if not dp.is_file():
        continue
    try:
        dtext = dp.read_text(encoding="utf-8")
    except UnicodeDecodeError:
        continue
    for lineno, line in enumerate(dtext.splitlines(), 1):
        low = line.lower()
        for term in FORBIDDEN_DOCKER_TERMS:
            if term in low:
                errors.append(
                    f"{rel}:{lineno}: [docker_protocol_only] forbidden third-party client bundle reference '{term}'"
                )

# Optional gitignored local developer blocklist (.neutrality-local.txt)
local_blocklist = []
local_blocklist_path = pathlib.Path(".neutrality-local.txt")
if local_blocklist_path.is_file():
    for raw in local_blocklist_path.read_text(encoding="utf-8").splitlines():
        entry = raw.strip()
        if not entry or entry.startswith("#"):
            continue
        local_blocklist.append(entry.lower())

# 2. Generic content scan across ALL tracked & untracked non-ignored files (including docs/)
SAFE_HOME_USERS = {
    "user",
    "silian",
    "app",
    "runner",
    "dev",
    "example",
    "ubuntu",
    "yourname",
    "username",
}
HOME_PATH_RE = re.compile(r"(?<![A-Za-z0-9._-])/(?:home|Users)/([a-zA-Z0-9._-]+)")

SECRET_PATTERNS = [
    ("api_key_sk", re.compile(r"\bsk-[A-Za-z0-9]{20,}\b")),
    ("github_pat_classic", re.compile(r"\bghp_[A-Za-z0-9]{20,}\b")),
    ("github_pat_fine", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b")),
    ("github_oauth", re.compile(r"\bgho_[A-Za-z0-9]{20,}\b")),
    (
        "private_key_pem",
        re.compile(r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----"),
    ),
]
SAFE_SECRET_MARKERS = (
    "example",
    "dummy",
    "mock",
    "test",
    "fake",
    "placeholder",
    "replace",
    "changeme",
    "your-",
    "sample",
    "xxxx",
    "12345678",
    "abcdefgh",
)

ADMIN_TOKEN_RE = re.compile(r"\bSILIAN_ADMIN_TOKEN\s*=\s*['\"]?([^'\"\s#;]+)")
ADMIN_TOKEN_SAFE_MARKERS = (
    "replace",
    "example",
    "dummy",
    "mock",
    "test",
    "changeme",
    "your",
    "sample",
    "token",
    "secret",
    "dev-",
    "${",
    "<",
    "...",
)

MAC_RE = re.compile(r"\b([0-9a-fA-F]{2}(?::[0-9a-fA-F]{2}){5})\b")
SAFE_MAC_PREFIXES = (
    "00:00:00:",
    "02:00:00:",
    "ff:ff:ff:",
    "aa:bb:cc:",
    "de:ad:be:",
)

EMAIL_RE = re.compile(r"(?<![:/\w])([A-Za-z0-9._%+-]+)@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+)\b")
SAFE_EMAIL_DOMAINS = (
    "users.noreply.github.com",
    "example.com",
    "example.org",
    "example.net",
    "localhost",
    "silian.dev",
    "test.local",
)
SYSTEMD_UNIT_SUFFIXES = (".service", ".timer", ".socket", ".target", ".mount", ".path")
SYNTHETIC_TEST_LOCALPARTS = {"alice", "bob", "charlie", "test", "user", "demo", "example", "foo", "bar"}

LOCKFILE_BASENAMES = {"Cargo.lock", "pnpm-lock.yaml"}
BINARY_SUFFIXES = {
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".ico",
    ".woff",
    ".woff2",
    ".ttf",
    ".otf",
    ".pdf",
    ".zip",
    ".gz",
    ".tar",
    ".wasm",
    ".sqlite",
    ".db",
}

def is_safe_email_domain(domain: str) -> bool:
    d = domain.lower()
    return any(d == allowed or d.endswith("." + allowed) for allowed in SAFE_EMAIL_DOMAINS)

for rel in all_files:
    if rel in ("scripts/check-neutrality.sh", ".neutrality-local.txt"):
        continue
    p = pathlib.Path(rel)
    if not p.is_file():
        continue
    if p.suffix.lower() in BINARY_SUFFIXES:
        continue
    try:
        text = p.read_text(encoding="utf-8")
    except UnicodeDecodeError:
        continue

    is_lockfile = p.name in LOCKFILE_BASENAMES
    is_test_file = (
        rel.startswith("tests/")
        or "/tests/" in rel
        or "/test/" in rel
        or rel.endswith(("_tests.rs", ".test.ts", ".spec.ts"))
    )

    in_rust_cfg_test = False
    for lineno, line in enumerate(text.splitlines(), 1):
        low = line.lower()
        if rel.endswith(".rs") and "#[cfg(test)]" in line:
            in_rust_cfg_test = True

        # Optional local blocklist
        for needle in local_blocklist:
            if needle in low:
                errors.append(f"{rel}:{lineno}: [local_blocklist] matched local neutrality pattern")

        # Personal home paths
        for m in HOME_PATH_RE.finditer(line):
            user = m.group(1)
            if user.lower() not in SAFE_HOME_USERS:
                errors.append(f"{rel}:{lineno}: [personal_home_path] found personal home path '/.../{user}'")

        if not is_lockfile:
            # Secret / API key literals
            for label, pat in SECRET_PATTERNS:
                for m in pat.finditer(line):
                    matched_low = m.group(0).lower()
                    if any(marker in matched_low for marker in SAFE_SECRET_MARKERS):
                        continue
                    if (is_test_file or in_rust_cfg_test) and label == "private_key_pem":
                        continue
                    errors.append(f"{rel}:{lineno}: [{label}] matched secret/key pattern")

            # Non-placeholder SILIAN_ADMIN_TOKEN assignments
            for m in ADMIN_TOKEN_RE.finditer(line):
                val = m.group(1)
                val_low = val.lower()
                if len(val) >= 16 and not any(marker in val_low for marker in ADMIN_TOKEN_SAFE_MARKERS):
                    errors.append(
                        f"{rel}:{lineno}: [admin_token_literal] non-placeholder SILIAN_ADMIN_TOKEN literal"
                    )

            # Real MAC addresses
            for m in MAC_RE.finditer(line):
                mac = m.group(1).lower()
                if not any(mac.startswith(pref) for pref in SAFE_MAC_PREFIXES):
                    errors.append(f"{rel}:{lineno}: [mac_address] non-dummy MAC address literal '{mac}'")

            # Personal emails
            for m in EMAIL_RE.finditer(line):
                localpart = m.group(1).lower()
                domain = m.group(2)
                domain_low = domain.lower()
                if any(domain_low.endswith(sfx) for sfx in SYSTEMD_UNIT_SUFFIXES):
                    continue
                if is_safe_email_domain(domain):
                    continue
                if (is_test_file or in_rust_cfg_test) and localpart in SYNTHETIC_TEST_LOCALPARTS:
                    continue
                errors.append(f"{rel}:{lineno}: [personal_email] non-allowlisted email domain '{domain}'")

    # Production Rust code must not hardcode "local.toml"
    if (
        rel.startswith(("src/", "crates/", "plugins/builtin/"))
        and rel.endswith(".rs")
        and not is_test_file
        and "/examples/" not in rel
    ):
        prod_part = text.split("#[cfg(test)]", 1)[0]
        for lineno, line in enumerate(prod_part.splitlines(), 1):
            if "local.toml" in line:
                errors.append(
                    f"{rel}:{lineno}: [hardcoded_local_toml] production Rust code must not reference local.toml"
                )

if errors:
    print("[FAIL] Repository neutrality & leak gate found violations:", file=sys.stderr)
    for err in errors:
        print(f"  - {err}", file=sys.stderr)
    sys.exit(1)

scope_note = "git tracked + untracked" if in_git else "workspace walk"
extra_note = f" + {len(local_blocklist)} local rule(s)" if local_blocklist else ""
print(
    f"[OK] Repository neutrality & leak gate passed (0 violations across {len(all_files)} files via {scope_note}{extra_note})"
)
PY
