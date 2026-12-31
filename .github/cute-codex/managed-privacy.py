#!/usr/bin/env python3
"""The managed-privacy declaration of a cute-codex Native package (`x-cutex-managed-privacy-v1`).

cutex reports a Native build's managed telemetry as `off` only when the protocol schema shipped next to the
app-server (StockBundle.schema / the archive's codex_app_server_protocol.schemas.json) carries, at its top
level, exactly:

    "x-cutex-managed-privacy-v1": {"appServerSha256": "<sha256 of that app-server>",
                                   "profileInstallationId": true, "telemetry": "off"}

Only a build whose source passed the managed-account review gets it: the selected --auth-file plus
CODEX_PROFILE_INSTALLATION_ID=1 keep a per-account installation id, and analytics, Statsig, OpenTelemetry,
feedback and the startup update check stay off after every config merge and reload. `check-source` looks
for those code paths (a guard against packaging an unrelated tree, not a substitute for the review); the
caller says the review passed by asking for `declare` at all.

Write it after every step that changes the app-server's bytes (strip, signing) and before anything hashes
or archives the schema. The generated schema is otherwise kept as generated: only this top-level key is
added. Output is UTF-8, LF, no BOM, two-space indent, at most 8 MiB.

  managed-privacy.py check-source <source-root>
  managed-privacy.py declare --schema <file> --server <codex-app-server[.exe]> [--source <root>]
  managed-privacy.py verify --schema <file> --server <codex-app-server[.exe]> [--absent]
  managed-privacy.py mode --requested omit|declare [--reviewed <full commit id>] [--root <checkout>]

Each prints one JSON line, except `mode`: it prints `declare` or `omit` (and why on stderr). `mode` is for
tag builds: they declare only when the reviewed commit named by the caller (its full 40-character id; a tag name
is refused, as a tag can be moved) is exactly the commit being built; a by-hand `--requested declare` stays.

Runs on the Python a CI runner ships (3.9 and later): no newer syntax or library calls.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

KEY = "x-cutex-managed-privacy-v1"
MAX_SCHEMA_BYTES = 8 * 1024 * 1024

# (file under the source root, text that must be in it): the managed-account code paths the review covers.
SOURCE_CHECKS = (
    ("codex-rs/login/src/auth/selected_file.rs", 'std::env::var("CODEX_PROFILE_INSTALLATION_ID").as_deref() == Ok("1")'),
    ("codex-rs/core/src/config/mod.rs", "fn disable_profile_telemetry(&mut self)"),
    ("codex-rs/core/src/config/mod.rs", "config.disable_profile_telemetry();"),
    ("codex-rs/core/src/config/mod.rs", "self.analytics_enabled = Some(false);"),
    ("codex-rs/core/src/config/mod.rs", "self.feedback_enabled = false;"),
    ("codex-rs/core/src/config/mod.rs", "self.check_for_update_on_startup = false;"),
    ("codex-rs/core/src/config/mod.rs", "metrics_exporter: codex_config::types::OtelExporterKind::None"),
    ("codex-rs/core/src/statsig.rs", "codex_login::profile_installation_enabled()"),
)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def canonical(value: object) -> str:
    """Strict comparison text: `true` and `1` (or `1.0`) differ, key order does not matter."""
    return json.dumps(value, sort_keys=True, ensure_ascii=False)


def missing_source_checks(root: Path) -> list[str]:
    """The review's code paths this tree lacks (empty: all present)."""
    missing = []
    for name, text in SOURCE_CHECKS:
        path = root / name
        content = path.read_text(encoding="utf-8") if path.is_file() else ""
        if text not in content:
            missing.append(f"{name}: {text}")
    return missing


def declaration(server: Path) -> dict:
    return {"appServerSha256": sha256(server), "profileInstallationId": True, "telemetry": "off"}


def declare(schema: Path, server: Path) -> dict:
    """Add the declaration for `server` to `schema` in place; returns the receipt."""
    original = schema.read_bytes()
    payload = json.loads(original)
    if not isinstance(payload, dict):
        raise ValueError("the protocol schema is not a JSON object")
    if KEY in payload:
        raise ValueError(f"{schema} already has {KEY}: declare on a freshly generated schema only")
    value = declaration(server)
    payload[KEY] = value
    raw = (json.dumps(payload, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    if len(raw) > MAX_SCHEMA_BYTES:
        raise ValueError(f"declared schema is {len(raw)} bytes (limit {MAX_SCHEMA_BYTES})")
    schema.write_bytes(raw)
    return {"declared": True, "declaration": value, "schemaSha256": hashlib.sha256(raw).hexdigest(),
            "schemaBytes": len(raw), "generatedSchemaSha256": hashlib.sha256(original).hexdigest()}


def verify(schema: Path, server: Path, absent: bool = False) -> dict:
    """The schema declares exactly this server (or, with `absent`, declares nothing)."""
    raw = schema.read_bytes()
    payload = json.loads(raw)
    found = payload.get(KEY)
    if absent:
        if found is not None:
            raise ValueError(f"{schema} declares {KEY} but the build was not reviewed")
        return {"declared": False, "schemaSha256": hashlib.sha256(raw).hexdigest()}
    if raw.startswith(b"\xef\xbb\xbf") or b"\r\n" in raw:
        raise ValueError("a declared schema must be UTF-8 without BOM, LF line ends")
    expected = declaration(server)
    if canonical(found) != canonical(expected):
        raise ValueError(f"{KEY} is {found!r}, expected {expected!r}")
    return {"declared": True, "declaration": found, "schemaSha256": hashlib.sha256(raw).hexdigest(), "schemaBytes": len(raw)}


def build_mode(requested: str, reviewed: str, commit: str) -> tuple[str, str]:
    """Whether this build declares: `declare` asked by hand stays; otherwise only the reviewed commit, named by its
    full 40-character id, declares when it is exactly `commit`. A tag name, a short or upper-case id omits: a tag can
    be moved to a commit nobody reviewed."""
    if requested == "declare":
        return "declare", "declare was requested for this build"
    reviewed = reviewed.strip()
    if not reviewed:
        return "omit", "no reviewed commit named"
    if not re.fullmatch(r"[0-9a-f]{40}", reviewed):
        return "omit", f"the reviewed release must be a full 40-character lower-case commit id, not {reviewed!r}"
    if reviewed == commit:
        return "declare", f"the reviewed commit {reviewed} is this commit"
    return "omit", f"the reviewed commit {reviewed} is not this commit {commit}"


def git_commit(root: Path, rev: str) -> str | None:
    result = subprocess.run(["git", "-C", str(root), "rev-parse", "--verify", "--quiet", rev], capture_output=True, text=True)
    value = result.stdout.strip()
    return value if result.returncode == 0 and re.fullmatch(r"[0-9a-f]{40}", value) else None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("check-source")
    check.add_argument("root", type=Path)
    mode = sub.add_parser("mode")
    mode.add_argument("--requested", choices=("omit", "declare"), required=True)
    mode.add_argument("--reviewed", default="", help="the reviewed commit: its full 40-character id")
    mode.add_argument("--root", type=Path, default=Path("."), help="the checkout being built")
    for name in ("declare", "verify"):
        command = sub.add_parser(name)
        command.add_argument("--schema", type=Path, required=True)
        command.add_argument("--server", type=Path, required=True)
        if name == "declare":
            command.add_argument("--source", type=Path, help="refuse unless this source tree has the reviewed code paths")
        else:
            command.add_argument("--absent", action="store_true", help="the build was not reviewed: no declaration")
    args = parser.parse_args(argv)
    if args.command == "mode":
        commit = git_commit(args.root, "HEAD") or ""
        chosen, why = build_mode(args.requested, args.reviewed, commit)
        sys.stdout.write(chosen)  # no line end: Windows' text stdout would add a CR to what bash captures
        print(f"managed privacy: {chosen} ({why})", file=sys.stderr)
        return 0
    try:
        if args.command == "check-source":
            missing = missing_source_checks(args.root)
            print(json.dumps({"ok": not missing, "missing": missing}))
            return 0 if not missing else 1
        if args.command == "declare":
            if args.source is not None:
                missing = missing_source_checks(args.source)
                if missing:
                    raise ValueError("source lacks the reviewed managed-account code paths: " + "; ".join(missing))
            print(json.dumps(declare(args.schema, args.server)))
        else:
            print(json.dumps(verify(args.schema, args.server, args.absent)))
        return 0
    except (OSError, ValueError) as error:
        print(json.dumps({"ok": False, "error": str(error)}))
        return 1


if __name__ == "__main__":
    sys.exit(main())
