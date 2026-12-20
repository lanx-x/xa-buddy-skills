# xa-buddy-skills

Official extension skills monorepo for [xa-buddy](https://github.com/lanx-x/xa-buddy).

## Rust SDK

The [Rust SDK](sdk/rust/xa-skill-sdk) and its attribute macro live here. See the [SDK guide](docs/SKILL_SDK_PLAN.md) and [example](sdk/rust/xa-skill-sdk/examples/greeting.rs). No sibling checkout is needed for builds.

The workspace uses `xa-log` and `xa-skill-protocol` from the same [xa-buddy](https://github.com/lanx-x/xa-buddy) Git source. Commit `Cargo.lock` with shared dependency updates so each build uses the same core revision.

To update the shared dependencies after core changes reach `main`, run the following commands.

```bash
cargo update -p xa-skill-protocol
git diff -- Cargo.lock
cargo test --workspace --locked
```

Check that all three shared packages have the same Git revision in `Cargo.lock`. Use `--locked` for routine builds.

Voice and media handlers return actions. The server owns speaker control, playback and relay URLs. Music and radio can return direct links or authenticated streams. Gua returns package files. The server must be able to read both MP3s. See the [skill development guide](https://github.com/lanx-x/xa-buddy/blob/main/docs/SKILL_DEV_GUIDE.md).

For custom installations, grant only the permissions needed by installed skills in the server's Compose `.env` and recreate the server container. Gua requires no additional grant.

```dotenv
XA_SKILL_GRANTS='{"schedule":["proactive"],"rules":["compose","media_control","set_volume","play_media","send_udp"],"music":["proactive","media_control","play_media"],"radio":["proactive","media_control","play_media"],"llm":["proactive"],"wol":["proactive","send_udp"]}'
```

The example lists every supported grant. Use only the ones you need. Voice replies need no `proactive` grant. Panel playback, panel speech and manual wake requests use `Executor` and require `proactive` plus the permission for the requested action. Set `XA_RUNTIME=python` for Gua.

## Rules & orchestration

Use the `rules` panel (规则与编排) to configure an ordered list of steps for each rule. The first enabled match wins. Steps can call other installed skills with `invoke_skill`, call HTTP endpoints with `http_request`, or run built-in actions; `invoke_skill` and `http_request` require the `compose` grant. HTTP response actions are parsed in place as speech, actions, or audio, but cannot ask follow-up questions or call skills. Only grant `send_udp` if needed; HTTP response UDP actions also require `allow_udp` on the HTTP step.

See [configuration and HTTP step formats](https://github.com/lanx-x/xa-buddy/blob/main/docs/SKILL_DEV_GUIDE.md#使用语音规则). Use `GET` and `PUT /skills/rules/api/config` for the full rule list.

In **规则测试**, enter a phrase and click **测试** to preview the first enabled match. The panel shows the matched rule and its rendered steps, or a no-match message. Testing never runs actions on speakers and never sends HTTP requests.

For the same flow, post `{"text":"早上好"}` to `/skills/rules/api/test`. No match returns `matched: false`. The response contains the matched rule and rendered steps without executing them or sending HTTP requests.

## Skills

| Skill | ID | Runtime | Tag Pattern |
| :--- | :--- | :--- | :--- |
| 规则与编排 | `rules` | Rust (musl) | `rules-v*` |
| 日程管理 | `schedule` | Rust (musl) | `schedule-v*` |
| 大模型对话 | `llm` | Rust (musl) | `llm-v*` |
| 音乐库 | `music` | Rust (musl) | `music-v*` |
| 网络电台 | `radio` | Rust (musl) | `radio-v*` |
| 局域网唤醒 (WoL) | `wol` | Rust (musl) | `wol-v*` |
| 华强买瓜 - Python版 | `gua-python` | Python 3 | `gua-python-v*` |
| 华强买瓜 - Rust版 | `gua-rust` | Rust (musl) | `gua-rust-v*` |

## Independent Release

The Ubuntu release matrix builds separate Rust ZIPs for Linux musl (`linux-aarch64-musl`, `linux-x86_64-musl`) and macOS 13+ (`darwin-aarch64` for Apple Silicon, `darwin-x86_64` for Intel). The macOS jobs use cargo-zigbuild with a checksum-pinned [macOS 15.5 SDK](https://github.com/joseluisq/macosx-sdks/releases/tag/15.5). The Python workflow publishes one `any` ZIP.

All Python skills declare `runtime = "python"` in `skill.toml`. Native skills omit the field. The registry PR carries this requirement to the skill center independently of the platform.

All skills share `.github/workflows/release.yml`. New skills need no workflow changes. Put `version` and `min_server_version` at the top level of `skill.toml`. Set `entrypoint` to the packaged executable, and declare `ui_dir` for a panel. Rust skills use the Cargo package name and the executable name from the entrypoint. Python skills package tracked files from the skill directory.

Use **Release skill → Run workflow** with a directory name such as `rules` for a build without publishing. Local examples (Rust needs cargo-zigbuild, Zig, the Rust target and a matching SDK for macOS):

```bash
python3 scripts/release.py check
python3 scripts/release.py plan --tag music-v0.2.0
python3 scripts/release.py build --skill gua-python
python3 scripts/release.py build --skill gua-rust
python3 scripts/release.py build --skill music --platform linux-aarch64-musl
```

Each skill is released independently by pushing its own tag (e.g. `llm-v0.2.0`, `gua-python-v0.2.3`, `gua-rust-v0.1.0`):

```bash
git tag llm-v0.2.0
git push origin llm-v0.2.0
```

Push each tag separately. A tag must match the skill directory and manifest version. GitHub Actions automatically builds/packages the skill, publishes a GitHub Release, and opens a PR to [`lanx-x/xa-buddy-registry`](https://github.com/lanx-x/xa-buddy-registry) (which auto-merges after validation).
