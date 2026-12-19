#!/usr/bin/env python3
"""Open or update a PR in lanx-x/xa-buddy-registry for a released skill from xa-buddy-skills."""

from __future__ import annotations

import argparse
import base64
import json
import os
import shutil
import subprocess
import tempfile
import tomllib
from pathlib import Path


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> str:
    res = subprocess.run(cmd, cwd=cwd, env=env, check=True, text=True, capture_output=True)
    return res.stdout.strip()


def extract_version(tag: str) -> str:
    if "-v" in tag:
        return tag.split("-v", 1)[1]
    return tag.lstrip("v")


def resolve_icon(manifest: dict, skill_dir: str) -> str:
    icon = str(manifest.get("icon") or "").strip()
    if not icon:
        return "🧩"
    if icon.startswith(("http://", "https://", "data:", "/")):
        return icon
    path = Path(icon)
    if path.is_absolute() or ".." in path.parts:
        raise SystemExit(f"Invalid skill icon path: {icon}")
    source = Path(skill_dir) / path
    if not source.is_file():
        raise SystemExit(f"Skill icon file not found: {source}")
    mime = {
        ".svg": "image/svg+xml",
        ".png": "image/png",
        ".jpg": "image/jpeg",
        ".jpeg": "image/jpeg",
        ".webp": "image/webp",
        ".ico": "image/x-icon",
        ".gif": "image/gif",
    }.get(path.suffix.lower(), "application/octet-stream")
    encoded = base64.b64encode(source.read_bytes()).decode("ascii")
    return f"data:{mime};base64,{encoded}"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--skill-dir", required=True, help="e.g. skills/llm")
    ap.add_argument("--tag", required=True, help="e.g. llm-v0.1.0")
    ap.add_argument("--asset-map", required=True, help="JSON dict of platform -> filename")
    ap.add_argument("--min-server-version", default="0.1.3")
    ap.add_argument("--registry-repo", default="lanx-x/xa-buddy-registry")
    ap.add_argument("--source-repo", default=os.environ.get("GITHUB_REPOSITORY", "lanx-x/xa-buddy-skills"))
    args = ap.parse_args()

    token = os.environ.get("REGISTRY_PR_TOKEN", "").strip()
    if not token:
        raise SystemExit("REGISTRY_PR_TOKEN is not set; skipping registry PR creation")

    skill_toml_path = Path(args.skill_dir) / "skill.toml"
    manifest = tomllib.loads(skill_toml_path.read_text(encoding="utf-8"))
    skill_id = manifest["id"].strip()
    version = extract_version(args.tag)
    asset_map = json.loads(args.asset_map)

    entry = {
        "id": skill_id,
        "name": manifest["name"],
        "version": version,
        "description": manifest.get("description", ""),
        "author": "lanx-x",
        "icon": resolve_icon(manifest, args.skill_dir),
        "homepage": f"https://github.com/{args.source_repo}/tree/main/{args.skill_dir}",
        "keywords": manifest.get("triggers", {}).get("keywords", []),
        "min_server_version": args.min_server_version,
        "release": {
            "repo": args.source_repo,
            "tag": args.tag,
            "asset_map": asset_map,
        },
    }

    if "runtime" in manifest:
        entry["runtime"] = manifest["runtime"]

    branch = f"xa-buddy-skills/{skill_id}-{version}"
    tmp_dir = Path(tempfile.mkdtemp(prefix="xa-reg-pr-"))
    try:
        env = os.environ.copy()
        env["GH_TOKEN"] = token
        clone_url = f"https://x-access-token:{token}@github.com/{args.registry_repo}.git"
        run(["git", "clone", "--depth", "1", clone_url, str(tmp_dir)], env=env)
        run(["git", "config", "user.name", "xa-buddy-skills-bot"], cwd=tmp_dir, env=env)
        run(["git", "config", "user.email", "xa-buddy-skills-bot@users.noreply.github.com"], cwd=tmp_dir, env=env)
        run(["git", "checkout", "-B", branch], cwd=tmp_dir, env=env)

        target_file = tmp_dir / "skills" / f"{skill_id}.json"
        target_file.parent.mkdir(parents=True, exist_ok=True)
        target_file.write_text(
            json.dumps(entry, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )

        status = run(["git", "status", "--porcelain"], cwd=tmp_dir, env=env)
        if not status:
            print(f"skills/{skill_id}.json is already up to date; no PR needed.")
            return

        run(["git", "add", f"skills/{skill_id}.json"], cwd=tmp_dir, env=env)
        run(
            ["git", "commit", "-m", f"chore(registry): release {skill_id} v{version}"],
            cwd=tmp_dir,
            env=env,
        )
        run(["git", "push", "--force", "origin", branch], cwd=tmp_dir, env=env)

        existing = run(
            [
                "gh",
                "pr",
                "list",
                "--repo",
                args.registry_repo,
                "--head",
                branch,
                "--state",
                "open",
                "--json",
                "url",
                "--jq",
                ".[0].url // \"\"",
            ],
            cwd=tmp_dir,
            env=env,
        )
        if existing:
            print(f"Updated existing registry PR: {existing}")
        else:
            pr_url = run(
                [
                    "gh",
                    "pr",
                    "create",
                    "--repo",
                    args.registry_repo,
                    "--base",
                    "main",
                    "--head",
                    branch,
                    "--title",
                    f"chore(registry): release {skill_id} v{version}",
                    "--body",
                    (
                        f"Automated release PR from `{args.source_repo}` tag `{args.tag}`.\n\n"
                        f"- Skill ID: `{skill_id}`\n"
                        f"- Version: `{version}`\n"
                        f"- Release: https://github.com/{args.source_repo}/releases/tag/{args.tag}\n"
                    ),
                ],
                cwd=tmp_dir,
                env=env,
            )
            print(f"Opened registry PR: {pr_url}")
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
