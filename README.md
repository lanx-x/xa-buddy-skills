# xa-buddy-skills

Official extension skills monorepo for [xa-buddy](https://github.com/lanx-x/xa-buddy).

## Rust SDK

Clone the xa-buddy core into `../xa-companion` alongside this repository. Rust skills use its `sdk/rust/xa-skill-sdk` directly. The SDK re-exports the skill HTTP types. Release builds check out the core separately. Publish changes to core before tagging skills that use them.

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
