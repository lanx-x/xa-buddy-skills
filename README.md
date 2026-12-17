# xa-buddy-skills

Official extension skills monorepo for [xa-buddy](https://github.com/lanx-x/xa-buddy).

## Rust SDK

Rust skills depend on the shared `xa-skill-sdk` directly from the [`lanx-x/xa-buddy`](https://github.com/lanx-x/xa-buddy) Git repository, pinned by `rev` in the root `Cargo.toml` (and locked in `Cargo.lock`). No sibling `xa-companion` checkout is required. The SDK re-exports the skill HTTP types.

When the SDK changes in `xa-buddy`, push the core change first, then bump the `xa-skill-sdk` `rev` in `Cargo.toml` and refresh `Cargo.lock` with `cargo update -p xa-skill-sdk` before tagging skills that use it.

## Skills

| Skill | ID | Runtime | Tag Pattern |
| :--- | :--- | :--- | :--- |
| 大模型对话 | `llm` | Rust (musl) | `llm-v*` |
| 音乐库 | `music` | Rust (musl) | `music-v*` |
| 网络电台 | `radio` | Rust (musl) | `radio-v*` |
| 局域网唤醒 (WoL) | `wol` | Rust (musl) | `wol-v*` |
| 这瓜保熟吗 | `gua-skill` | Python 3 + `uv` | `gua-v*` |

## Independent Release

Each skill is released independently by pushing its own tag (e.g. `llm-v0.1.0`, `gua-v0.1.0`):

```bash
git tag llm-v0.1.0
git push origin llm-v0.1.0
```

GitHub Actions automatically builds/packages the skill, publishes a GitHub Release, and opens a PR to [`lanx-x/xa-buddy-registry`](https://github.com/lanx-x/xa-buddy-registry) (which auto-merges after validation).
