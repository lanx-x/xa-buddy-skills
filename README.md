# xa-buddy-skills

Official extension skills monorepo for [xa-buddy](https://github.com/lanx-x/xa-buddy).

## Rust SDK

The [Rust SDK](sdk/rust/xa-skill-sdk) and its attribute macro live here. See the [SDK guide](docs/SKILL_SDK_PLAN.md) and [example](sdk/rust/xa-skill-sdk/examples/greeting.rs). No sibling checkout is needed for builds.

The workspace uses `xa-log`, `xa-skill-protocol` and `xa-speaker-types` from the same [xa-buddy](https://github.com/lanx-x/xa-buddy) Git source. Commit `Cargo.lock` with shared dependency updates so each build uses the same core revision.

When switching from local path dependencies to Git for the first time, run `cargo metadata --format-version 1 > /dev/null` to resolve the new source. For later updates after core changes reach `main`, run the following commands.

```bash
cargo update -p xa-skill-protocol
git diff -- Cargo.lock
cargo test --workspace --locked
```

Check that all three shared packages have the same Git revision in `Cargo.lock`. Use `--locked` for routine builds.

Voice and media handlers return actions. The server owns speaker control, playback and relay URLs. Music and radio can return direct links or authenticated streams. Gua returns package files. The server must be able to read both MP3s. See the [skill development guide](https://github.com/lanx-x/xa-buddy/blob/main/docs/SKILL_DEV_GUIDE.md).

For custom installations, grant only the permissions needed by installed skills in the server's Compose `.env` and recreate the server container. Gua requires no additional grant.

```dotenv
XA_SKILL_GRANTS='{"schedule":["proactive"],"rules":["media_control","set_volume","play_media","send_udp"],"music":["proactive","media_control","play_media"],"radio":["proactive","media_control","play_media"],"llm":["proactive"],"wol":["proactive","send_udp"]}'
```

The example lists every supported grant. Use only the ones you need. Voice replies need no `proactive` grant. Panel playback, panel speech and manual wake requests use `Executor` and require `proactive` plus the permission for the requested action. Gua requires the `XA_RT=py` image.

## Voice rules

Install `rules` and recreate any old Echo or Webhook rules in its panel. The old packages and config formats are retired. The first enabled match wins. Local responses run an ordered list of actions and always end the conversation. Remote responses forward the utterance to a Webhook and may request a follow-up with `expect_reply`. Only grant `send_udp` if needed. Remote UDP also requires explicit opt-in on each trusted rule.

See [configuration and Webhook formats](https://github.com/lanx-x/xa-buddy/blob/main/docs/SKILL_DEV_GUIDE.md#使用语音规则). Use `GET` and `PUT /skills/rules/api/config` for the full rule list.

In **规则测试**, enter a phrase and click **测试** to preview the first enabled match. The panel shows local actions, a remote request, or a no-match message. Only a remote preview offers **发送请求**. Confirming sends a real HTTP request that may trigger external operations. The panel never runs the returned actions on speakers.

For the same flow, post `{"text":"早上好","dry_run":true}` to `/skills/rules/api/test`. After confirmation, post the same text with `dry_run: false` and the preview’s `rule` object as `expected_rule`. A different matched rule returns HTTP 409. No match returns `matched: false`. Neither case sends a remote request.

## Skills

| Skill | ID | Runtime | Tag Pattern |
| :--- | :--- | :--- | :--- |
| 语音规则 | `rules` | Rust (musl) | `rules-v*` |
| 日程管理 | `schedule` | Rust (musl) | `schedule-v*` |
| 大模型对话 | `llm` | Rust (musl) | `llm-v*` |
| 音乐库 | `music` | Rust (musl) | `music-v*` |
| 网络电台 | `radio` | Rust (musl) | `radio-v*` |
| 局域网唤醒 (WoL) | `wol` | Rust (musl) | `wol-v*` |
| 这瓜保熟吗 | `gua-skill` | Python 3 + `uv` | `gua-v*` |

## 华强买瓜

安装 `gua-skill` 需要 Python 和 uv（`XA_RT=py`）。说「这瓜保熟吗」播放 `seg1.mp3`。第一段的 `play_audio` 动作带有 `expect_reply: {}`，服务端在播放结束后等待 10 秒。小米云端模式需要再次唤醒音箱。

只有服务端标记为 `in_session: true` 的「我问你这瓜保熟吗」才会播放 `seg2.mp3`，第二段不请求追问。直接说第二句、回答不符或超时都不会播放第二段。

## Independent Release

The Ubuntu release matrix builds separate Rust ZIPs for Linux musl (`linux-aarch64-musl`, `linux-x86_64-musl`) and macOS 13+ (`darwin-aarch64` for Apple Silicon, `darwin-x86_64` for Intel). The macOS jobs use cargo-zigbuild with a checksum-pinned [macOS 15.5 SDK](https://github.com/joseluisq/macosx-sdks/releases/tag/15.5). The Python workflow publishes one `any` ZIP.

Declare `runtime = "python"` in skill.toml for Python 3 scripts or `runtime = "python-uv"` for Python 3 with uv. Native skills omit the field. The registry PR carries this requirement to the skill center independently of the platform.

All skills share `.github/workflows/release.yml`. New skills need no workflow changes. Put `version` and `min_server_version` at the top level of `skill.toml`. Set `entrypoint` to the packaged executable, and declare `ui_dir` for a panel. Rust skills use the Cargo package name and the executable name from the entrypoint. Python skills package tracked files from the skill directory.

Use **Release skill → Run workflow** with a directory name such as `rules` for a build without publishing. Local examples (Rust needs cargo-zigbuild, Zig, the Rust target and a matching SDK for macOS):

```bash
python3 scripts/release.py check
python3 scripts/release.py plan --tag music-v0.2.0
python3 scripts/release.py build --skill gua
python3 scripts/release.py build --skill music --platform linux-aarch64-musl
```

Each skill is released independently by pushing its own tag (e.g. `llm-v0.2.0`, `gua-v0.2.0`):

```bash
git tag llm-v0.2.0
git push origin llm-v0.2.0
```

Push each tag separately. A tag must match the skill directory and manifest version. GitHub Actions automatically builds/packages the skill, publishes a GitHub Release, and opens a PR to [`lanx-x/xa-buddy-registry`](https://github.com/lanx-x/xa-buddy-registry) (which auto-merges after validation).
