# AGENTS.md

Guidance for AI coding agents developing and releasing skills in the `xa-buddy-skills` repository.

## 1. Repository Overview

`xa-buddy-skills` is the official extension skills monorepo for [`xa-buddy`](https://github.com/lanx-x/xa-buddy). Each skill is independently versioned, built, released via GitHub Releases, and automatically submitted via PR to [`lanx-x/xa-buddy-registry`](https://github.com/lanx-x/xa-buddy-registry) (which validates and auto-merges PRs from this repo).

### Canonical Protocol & Development Docs

Do **not** duplicate or guess protocol schemas here. Always refer to the live canonical documentation:
- **Skill Development Guide (Markdown — preferred for AI agents)**:
  https://raw.githubusercontent.com/lanx-x/xa-buddy/main/docs/SKILL_DEV_GUIDE.md
  (Rendered HTML for humans: https://lanx-x.github.io/xa-buddy/skill-dev-guide)
- **Protocol Spec (`PROTOCOL.md`)**:
  https://raw.githubusercontent.com/lanx-x/xa-buddy/main/docs/PROTOCOL.md

### Shared Rust SDK

Rust skills depend on `xa-skill-sdk` from the [`lanx-x/xa-buddy`](https://github.com/lanx-x/xa-buddy) Git repository. The revision is pinned by `rev` in the root `Cargo.toml` and locked in `Cargo.lock`; no sibling `xa-companion` checkout is required. When updating the SDK, push the core change first, bump the `rev`, and run `cargo update -p xa-skill-sdk` to refresh `Cargo.lock`.

### Workspace Layout

```text
.
├── Cargo.toml                           # Rust workspace root (Rust skills + shared dependency pins)
├── skills/
│   ├── llm/                             # Rust: OpenAI-compatible LLM multi-turn chat (tag: llm-v*)
│   ├── music/                           # Rust: Jellyfin / Plex / Subsonic / 飞牛音乐 (tag: music-v*)
│   ├── radio/                           # Rust: Internet radio player (tag: radio-v*)
│   ├── wol/                             # Rust: Wake-on-LAN (tag: wol-v*)
│   └── gua/                             # Python 3 + uv: reference script skill (tag: gua-v*)
├── scripts/
│   └── open_registry_pr.py              # Opens/updates PR in lanx-x/xa-buddy-registry
└── .github/workflows/
    ├── release-rust-skill.yml           # Reusable musl cross-compile + Release + Registry PR
    ├── release-py-skill.yml             # Reusable cross-platform `any` zip + Release + Registry PR
    └── release-<skill>.yml              # Per-skill tag trigger (`<skill>-v*`)
```

---

## 2. Adding or Modifying a Skill

### Rust Skill
1. Place crate under `skills/<name>/` and register `"skills/<name>"` in root [Cargo.toml](Cargo.toml).
2. Implement `xa_skill_sdk::SkillHandler` (from the `xa-skill-sdk` Git dependency); use `..Default::default()` on `VoiceInvokeResponse` unless enabling multi-turn (`continue_session: true`).
3. Keep dependencies static-musl compatible (`rustls-tls`, no OpenSSL/glibc C deps).
4. Verify with `cargo test --workspace`.

### Python Skill (`python3` + `uv`)
The `xa-buddy` runtime image is `ghcr.io/astral-sh/uv:python3.12-alpine` (`python3` + `uv`, `UV_CACHE_DIR=/app/data/.cache/uv`). Reference implementation: [skills/gua](skills/gua).
1. Standard-library only: use `#!/usr/bin/env python3` in `bin/<name>` (`chmod +x`), no `setup` needed.
2. With third-party packages: commit `pyproject.toml` + `uv.lock` (`uv lock`), set `setup = "uv sync --frozen"` and `entrypoint = "bin/start.sh"` (`exec .venv/bin/python main.py`, `chmod +x`).
3. Prefer pure-Python or musl-compatible wheels so `uv sync --frozen` succeeds on Alpine without a C compiler.
4. Smoke-test locally in Docker:
   ```bash
   docker run --rm -v "$PWD/skills/<name>:/work:ro" ghcr.io/astral-sh/uv:python3.12-alpine sh -c '
     cp -r /work /tmp/sk && cd /tmp/sk && uv sync --frozen &&
     XA_SKILL_ID=<id> XA_SKILL_SECRET=test XA_SKILL_LISTEN_ADDR=127.0.0.1:18080 ./bin/start.sh
   '
   ```

### Web UI (`ui/index.html`)
- Self-contained HTML referencing `/controls.css` and `/panel-dialog.js` (per the online guide).
- Must work cleanly in both **Light** and **Dark** themes and handle `postMessage({ type: 'xa:context', theme })`.

---

## 3. Independent Release & Registry Auto-Merge

Each skill has its own workflow `.github/workflows/release-<name>.yml` triggered by `<name>-v*` (calling `release-rust-skill.yml` or `release-py-skill.yml`). When adding a new skill, add its `release-<name>.yml` and list it in `README.md`.

### Release Steps
1. Bump `version` in `skills/<name>/skill.toml` (and `Cargo.toml` / `pyproject.toml`) and commit to `main`.
2. Tag and push:
   ```bash
   git tag <name>-v0.1.1
   git push origin <name>-v0.1.1
   ```
   - **Gotcha**: GitHub Actions ignores tag triggers if >3 tags are pushed in one `git push`. Always push tags individually when releasing 4+ skills.
3. CI builds/packages the skill, creates the GitHub Release, and runs `scripts/open_registry_pr.py` (using repo secret `REGISTRY_PR_TOKEN`) to open branch `xa-buddy-skills/<id>-<ver>` in `lanx-x/xa-buddy-registry`, which auto-validates, squash-merges, and republishes `index.json`.

---

## 4. Invariants & Verification Checklist

- **Update shared SDK**: When `xa-buddy` updates the Rust SDK, bump the pinned `xa-skill-sdk` git `rev` in root `Cargo.toml`, run `cargo update -p xa-skill-sdk` to refresh `Cargo.lock`, and re-run `cargo test --workspace`.
- **POSIX-ERE regex**: Speaker edge hook uses musl POSIX ERE — parenthesize multi-byte UTF-8 chars before `?`/`+`/`*` (`(换)?`, not `换?`).
- **Privacy & compliance**: Never commit real API keys, tokens, LAN IPs, personal URLs, or pirated/paywall-bypassing sources.
- **Before finishing**:
  - Run `cargo test --workspace` for Rust changes.
  - Verify `uv.lock` and Alpine Docker smoke test for Python changes.
  - Check Light & Dark themes for UI changes.
  - Do not push commits or release tags unless explicitly requested.
