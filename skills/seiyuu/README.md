# 百变声优

配置多个语音角色，说“我找XX”与对应角色语音对话。每个角色可选择不同 Provider，拥有独立的触发词、模型、音色、人设提示词、连续对话设置和会话上下文。

## 支持的 Provider

- **小智**：每个角色拥有独立的虚拟设备身份、云端绑定和 WebSocket 会话；聊天模型与音色在小智控制台配置，单条文本上限 16 个字符。
- **豆包 Realtime**：使用豆包 Seeduplex 全双工端到端实时语音接口，直接传输 16 kHz 麦克风 PCM 并接收 24 kHz PCM 音频；角色配置音色和人设提示词，模型固定为 Seeduplex，Provider 配置实时语音 WebSocket 地址和 API Key。实时语音 WebSocket 地址默认选择“官方”，官方地址为 `wss://openspeech.bytedance.com/api/v3/duplex/realtime/dialogue` 且不可编辑；需要代理时可切换“自定义”填写。API Key 可在[豆包语音 API Key 控制台](https://console.volcengine.com/speech/new/setting/apikeys?projectName=default)获取。还需要在火山引擎语音控制台开通 **场景化模型 → 端到端实时语音**（资源 `volc.speech.dialog`，控制台未直接显示 Seeduplex 名称；不需要开通“实时音视频通话”）；如果报 403 或 `resource not granted`，通常是该服务尚未开通或未授权给当前 API Key 所属项目。
- **OpenAI Realtime**：使用 OpenAI Realtime 协议，支持音频输入、服务端 VAD、流式 PCM 音频输出和全双工打断；角色配置模型、音色和人设提示词，Provider 配置 WebSocket 地址和 API Key。WebSocket 地址默认选择“官方”，官方地址为 `wss://api.openai.com/v1/realtime` 且不可编辑；需要代理时可切换“自定义”填写。
- **通义千问 Realtime**：使用通义千问 Realtime 协议，支持 `qwen-audio-*` 与 `qwen3.x-omni` 系列模型的音频输入、服务端轮次检测、流式 PCM 音频输出和全双工打断；角色配置模型、音色和人设提示词，Provider 配置 WebSocket 地址和 API Key。WebSocket 地址默认选择“官方”，官方地址为 `wss://dashscope.aliyuncs.com/api-ws/v1/realtime` 且不可编辑；需要代理时可切换“自定义”填写。不同模型支持的音色集合不同（例如 `qwen-audio-3.x-realtime-*` 使用 `longanqian` 等 longan 系列音色，旧模型使用 `Tina`、`Cherry` 等音色），若提示音色不支持请改选其他音色。
- **级联模式**：LLM 与 TTS 独立配置、自由组合。LLM 使用 OpenAI 兼容的流式 Chat Completions 接口，默认服务地址为 `https://api.deepseek.com`，可直接修改；TTS 支持豆包流式 TTS 与 OpenAI 兼容 `/audio/speech`。豆包 TTS 的 API Key 可在[豆包语音 API Key 控制台](https://console.volcengine.com/speech/new/setting/apikeys?projectName=default)获取，并需在控制台开通 **语音合成 3.0 / 2.0**（与豆包 Realtime 所需的“端到端实时语音”是两个独立服务）。服务端识别文本后由 LLM 生成回复，按句送入 TTS 流式播放，属于半双工轮次对话，云端模式也可使用。

## 配置

1. 在技能面板按需填写各 Provider 的地址与 API Key；API Key 保存后不会回显。
2. 点击“新增角色”，填写角色名称和触发词（例如“我找小智”“我找赵云”；触发词留空时默认使用“我找”加角色名称），选择 Provider、对话模式并填写模型（豆包模型固定）、音色与人设提示词，点击“保存配置”。实时语音角色（豆包 / OpenAI Realtime / 通义千问 Realtime）默认为「轮流对话（说完再收音，防回声）」，也可切换为「自由对话（可随时插话打断）」；小智与级联模式固定为「轮流对话」。
3. 小智角色保存后会自动生成独立的虚拟设备 MAC/UUID 和验证码；登录小智控制台添加设备并输入对应验证码，面板会自动确认绑定。其他 Provider 无需绑定。
4. 豆包、OpenAI Realtime 和通义千问 Realtime 角色需要音箱助手支持双向音频会话，并且在技能权限中授予 `realtime_audio`。
5. 说对应角色的触发词打开会话，角色会先主动打招呼作为连接就绪提示，之后直接说话即可；小智与级联模式的连续对话期间说另一个角色的触发词可以直接切换角色，豆包、OpenAI Realtime 与通义千问 Realtime 角色需要先结束当前音频会话再切换。

触发词通过动态触发词发布到 xa-buddy，同一个触发词只能属于一个角色。每个角色有自己的连续对话开关、等待时间、连接缓存和对话上下文。

## 退出对话

- 所有 Provider（豆包、OpenAI Realtime、通义千问 Realtime、小智与级联模式）均支持以「安静」结束对话（同时兼容“退出对话”“结束对话”“退出”“再见”“不聊了”等）。
- 实时语音会话（豆包、OpenAI Realtime、通义千问 Realtime）也可以在面板“当前会话”卡片中点击“停止当前会话”，或静默等待角色配置的空闲超时自动结束；小智与级联模式在“连续对话”关闭时一轮回复结束后自动退出。

## 音频与流式

- 所有 Provider 输出统一归一化为 S16_LE 单声道 PCM 流；小智与级联模式在音箱助手模式下通过实时 PCM 通道直推播放，云端模式下封装为流式 WAV。
- 小智边接收边解码 Opus 为 PCM；豆包使用 Seeduplex 全双工会话，OpenAI Realtime 与通义千问 Realtime Provider 通过各自的 WebSocket 事件流式收发音频。
- 豆包、OpenAI Realtime 与通义千问 Realtime 角色通过 `/invoke/audio` 双向音频会话工作：可在角色配置中选择「自由对话」（全双工，检测到用户说话立即打断当前播放；若音箱仅支持半双工则自动回退）或「轮流对话」（半双工，播放期间与尾音保护窗内暂停上行收音，避免回声误打断）；面板“当前会话”卡片可以查看并停止活动会话。
- 级联模式对 LLM 回复分句，并将每句 TTS 音频分片实时转发；配置修改或角色删除后清理旧会话缓存；小智绑定状态和 Provider 密钥持久保存在本机。
