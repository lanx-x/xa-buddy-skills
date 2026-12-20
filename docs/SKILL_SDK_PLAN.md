# Rust 技能 SDK 设计

本仓库的六个 Rust 技能均使用 `#[xa_skill]`。独立示例见 [greeting.rs](../sdk/rust/xa-skill-sdk/examples/greeting.rs)。跨语言请求与响应以[技能协议](https://github.com/lanx-x/xa-buddy/blob/main/docs/PROTOCOL.md)为准。

## 技能实体

一个技能进程持有一个共享实例。把状态放在结构体中，在一个固有 `impl` 上标注 `#[xa_skill]`。方法名称由业务决定，属性决定回调种类。普通辅助方法可以写在其他模块中。

```rust
use xa_skill_sdk::prelude::*;

struct GuaSkill;

#[xa_skill]
impl GuaSkill {
    #[on_voice]
    fn answer(&self, req: Voice) -> Option<Vec<Action>> {
        match (req.in_session, req.text.as_str()) {
            (false, "这瓜保熟吗") => Some(vec![
                Action::play_audio(Audio::file("seg1.mp3")).expect_reply(),
            ]),
            (true, "我问你这瓜保熟吗") => Some(vec![
                Action::play_audio(Audio::file("seg2.mp3")),
            ]),
            _ => None,
        }
    }
}
```

Rust 技能统一在 `src/main.rs` 的固有 `impl` 上使用 `#[xa_skill]`。SDK 生成入口并负责 Tokio 运行时、HTTP 监听、鉴权、日志和退出处理。每个技能编译成独立可执行文件。Docker 镜像和开发目录都按 `skill.toml` 中的 `entrypoint` 放置文件，例如 `/app/data/custom-skills/rules/bin/xa-skill-rules`。

## 注册规则

回调可同步或异步，返回表中类型或 `Result<T>`。触发词快照使用同步方法。宏检查重复注册和参数类型，生成调用代码，参数按方法签名注入。除了初始化函数，处理方法都用 `&self`，多个请求可并发处理。业务自行保护可变状态，避免跨网络请求持有锁。

| 属性 | 典型输入 | 输出和时机 |
| --- | --- | --- |
| `#[init]` | `Config<T>`、`DataDir` 等 | `Self`，启动时执行一次。无字段的单元结构体可以省略 |
| `#[on_config_change]` | `Config<T>` | `()`，初始化后和每次配置重载时执行 |
| `#[triggers]` | 共享状态 | `CoreDynamicTriggersRequest`，健康检查返回，重载后同步 |
| `#[on_voice]` | `Voice` | `Option<Vec<Action>>`，语音请求 |
| `#[on_event]` | `Event` | `Vec<Action>`，目标为事件音箱 |
| `#[on_media]` | `MediaEvent` | `Option<Action>`，仅允许一个媒体播放动作，失去焦点时只允许 `None` |
| `#[on_audio_session]` | `AudioSession` | `()` 或 `Result<()>`；服务端连接 `/invoke/audio` 后处理双向音频会话 |
| `#[on_cron("id")]` | 可选 `Cron` | `()` 或 `Option<(String, Vec<Action>)>`，按清单中的 ID 分发，时间由 server 管理 |
| `#[get("/path")]` 等 | Axum 提取器、SDK 能力 | 业务自行定义，挂载在 `/api` 下，支持 GET、POST、PUT、PATCH、DELETE |
| `#[audio("/{id}")]` | Axum 提取器 | 业务提供私有流，挂载在 `/audio` 下 |
| `#[background]` | 可选 `Executor` | `()`，监听成功后启动，退出时取消 |
| `#[on_shutdown]` | 共享状态 | `()`，优雅退出时收尾 |

## 返回值与能力

- 语音返回 `None` 表示未接管，`Some(vec![])` 表示静默处理，`Some(vec![...])` 表示按顺序执行。SDK 负责生成 `handled` 和 `actions`。语音、事件和定时回调可接收 `MediaSession` 获取服务端预留的媒体编号。
- `.expect_reply()` 和 `.expect_reply_for(duration)` 仅适用于语音的最后一个 `speak` 或 `play_audio`。省略时结束会话，默认等待 10 秒。SDK 校验回复，server 管理播报、开麦和超时。
- `Action::speak(text).with_voice(voice)` 为单次原生 TTS 播报指定音色；目标音箱支持 `speaker_caps.native_tts.per_request_voice` 时生效，否则由服务端/音箱回退默认音色。`Action::open_audio_session()` 作为语音响应唯一动作请求双向音频会话，需要 `realtime_audio` 权限。
- 实现 `#[on_audio_session] async fn audio(&self, mut session: AudioSession) -> Result<()>` 即可接入 `GET /invoke/audio` WebSocket。`session.start()` 包含 `session_id`、`device_id`、`duplex` 与输入/输出格式；`session.recv()` 返回 `AudioSessionEvent::Pcm`（16 kHz 单声道 S16_LE 上行）、`Control` 或 `Closed`。通过 `send_pcm`、`configure_output`、`output_done`、`cancel_output`、`end` 下发音频与控制消息；`session.writer()` 可克隆后用于全双工并发下行。
- `Executor` 用于自定义 API 和后台任务。一次 `execute(device_id, Vec<Action>)` 对应一次 `POST /actions`。整组先校验，执行遇错停止，已执行的动作不回滚。需要 `proactive` 和各动作权限，遵守勿扰。
- `Config<T>` 是读取时的配置快照。业务在 `#[on_config_change]` 中校验、构造新状态，全部成功再替换。配置读写用 `ConfigStore`，写入由 SDK 串行化并原子替换。动态触发词用 `Triggers::update`，设备列表用 `Devices::list`。外部 HTTP 请求可使用 `HttpClient`，它不携带内部凭据。
- `Audio::file`、`Audio::url`、`Audio::stream(id)` 和 `Audio::pcm_stream(id, sample_rate, channels, format)` 对应协议来源。需要 SDK 临时托管时注入 `AudioStore`，使用 `bytes`、`stream`、`stream_pcm` 或 `upstream` 取得私有来源；`stream_pcm` 提供 `S16_LE` 原始 PCM（采样率 8/12/16/24/48 kHz，单声道或双声道），由服务端按元数据直推音箱。托管 ID 以 `sdk_` 开头，310 秒后回收，最多 256 项、缓存字节合计 128 MiB。一次性流的 HEAD 不消耗正文。长媒体需要持续支持重读时使用自己的私有流路由。

## 验证与技能示例

[内存 HTTP 测试](../sdk/rust/xa-skill-sdk/tests/handlers.rs)使用 `SkillTest::new::<SkillType>(dir)`，覆盖初始化、鉴权、重载、回调分发和协议校验。它不监听端口或启动后台任务。[进程集成测试](https://github.com/lanx-x/xa-buddy/blob/main/tests/integration/skill_sdk.py)运行真实 SDK 二进制与模拟音箱。

| 技能 | 回调与主动操作 |
| --- | --- |
| [规则与编排](../skills/rules/src/main.rs) | `#[triggers]` 发布启用的规则。按顺序匹配并返回有序步骤，步骤可使用内置动作、`invoke_skill` 和 `http_request`；HTTP 响应由服务端解析，不能追问或调用技能。 |
| [音乐库](../skills/music/src/main.rs) | 语音使用预留的 `MediaSession`，面板播放使用 `Executor` 返回的编号。按设备和编号处理切歌、断点恢复与焦点丢失。 |
| [电台](../skills/radio/src/main.rs) | 通过动态触发词匹配收藏。恢复时重新获取直播地址，自定义流使用 `#[audio]`。 |
| [大模型对话](../skills/llm/src/main.rs) | 对话续接用 `expect_reply_for`，默认 10 秒。面板指定音箱播报时才调用 `Executor`。 |
| [局域网唤醒](../skills/wol/src/main.rs) | 技能生成魔术包，语音返回 UDP 和播报动作，手动唤醒使用 `Executor`。 |
| [日程](../skills/schedule/src/main.rs) | 服务端按清单派发定时回调，面板试播使用 `Executor`。 |

按[开发指南](https://github.com/lanx-x/xa-buddy/blob/main/docs/SKILL_DEV_GUIDE.md#使用语音规则)配置语音规则，并按需更新授权。执行 `cargo test --workspace --locked` 测试全部 Rust 技能。
