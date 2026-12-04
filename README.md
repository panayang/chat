# Apichat — 全栈纯 Rust 多端多模态 AI 聊天系统

Apichat 是一个全栈纯 Rust 构建的多端聊天与多模态 AI 应用，覆盖 **Web（Leptos CSR）**、**Desktop（Windows / Linux，纯 `iced 0.14`）**、**Android（纯 Rust `iced` + `android-activity` + `cargo-apk2`，零 Kotlin / 零 Java 代码）** 与 **服务端（`chat-server`，Axum + SQLx + PostgreSQL + HTTP/3 + TLS 1.3 + `X25519MLKEM768`）**。

---

## 1. 工作区结构（Workspace Crates）

| Crate | 职责 |
| :--- | :--- |
| `crates/chat-core` | 模型目录（TOML 解析与热插拔）、能力分类与 9 大用途路由、对话树（树形分支/重生成/历史编辑）、L1/L2 记忆领域模型、定制 Skill 库、明文 JSON 导入导出、定价字段 (`Pricing`) |
| `crates/chat-markdown` | 安全 Markdown / MDX AST 解析与渲染：GFM 表格、KaTeX/LaTeX 数学、代码块、媒体引用、Callout / Details / Tabs / Card / Badge 等扩展组件；提供 Web HTML 输出与原生 `RichBlock` AST 输出 |
| `crates/chat-providers` | 多厂商原生/Wasm 协议适配：OpenAI Responses / Images / Realtime WebSocket & WebRTC / Transcribe、DeepSeek Flash / Search / OCR / TTS / ASR、Gemini Interactions / Live、`Agnes` 适配等 |
| `crates/chat-local` | 本地 Argon2id + XChaCha20-Poly1305 口令加密 `.bundle` 对话与附件快照存储 |
| `crates/chat-byok-budget` | 桌面端 SQLite BYOK 本地 `$` USD 费用自动结算账本、限额检查与离线 Dreaming 任务记录 |
| `crates/chat-auth` | 邀请码注册、密码强度与泄露密码校验、8 位 SHA-512 TOTP、WebAuthn/CTAP2 Passkey、有状态多会话（Session）管理与会话轮换、安全事件审计日志 |
| `crates/chat-budget` | 服务端 PostgreSQL 全服务限额 + 单用户限额自动结算账本（可设为无上限或自定义限额） |
| `crates/chat-store` | 服务端加密会话同步、公开/私密部分及全部聊天记录分享与撤销、记忆存储 |
| `crates/chat-server` | Axum 后端、多厂商统一网关、HTTP/3 + TLS 1.3 + PQC (`X25519MLKEM768`)、PIV 客户端 mTLS 验证、服务端离线 Dreaming 调度、本地 CLI 管理 |
| `crates/chat-client` | 客户端连接池、HTTP / HTTP/3 (`h3` + `quinn`) 与 PIV mTLS 传输封装 |
| `crates/chat-desktop` | Linux / Windows 纯 Rust `iced 0.14` 客户端（支持 `wgpu`/`tiny-skia`、原生 Markdown/MDX 与 `iced_math`、Linux `/dev/hidraw*` CTAP2 FIDO2、PIV mTLS、`notify` TOML 热重载、BYOK 本地 `$` 预算） |
| `crates/chat-web` | Leptos CSR Web 客户端（模块化状态与组件、IndexedDB 本地持久化与加密快照 Worker、WebAuthn、WebRTC Realtime 语音、9 套主题与毛玻璃质感 CSS） |
| `crates/chat-android` | 纯 Rust `NativeActivity` 入口（复用 `chat-desktop` 移动视图，`android:hasCode="false"`，零 `.kt`/`.java` 文件，支持 JNI 安全剪贴板/相册与事件驱动系统边距/字体适配） |
| `vendor/iced_winit` | 针对 Android `Suspended`/`Resumed` 生命周期与表面重建的 `iced_winit` 本地补丁 |

---

## 2. 模型能力、用途路由与热插拔配置

模型配置在 [config/models.example.toml](config/models.example.toml) 中定义，按**能力（Capabilities）**与**用途路由（`[routes.*]`）**双维度管理，而非按厂商割裂：

- **支持预设模型家族**：
  - **OpenAI**：`GPT-6.2 Astra`、`GPT-6.2 Sol`、`GPT-6.1 Terra`、`GPT-6 Luna`、`GPT-Image-2.6 Sunburst`、`GPT-Image-2.6 Flare`、`GPT-Image-2.5 Sunburst`、`GPT-Image-2.5 Flare`、`GPT-Live-1.1`、`GPT-Realtime-2.1`、`GPT-Realtime-2.1 mini`、`GPT-Realtime-Translate`、`GPT-Transcribe`、`GPT-Live-Transcribe`、`GPT-Realtime-Whisper`
  - **DeepSeek**：`DeepSeek-V4.1-Flash-1017`、`DeepSeek SEARCH`、`DeepSeek OCR`、`DeepSeek TTS`、`DeepSeek ASR`
  - **Google Gemini**：`Gemini 4 Carbon`、`Gemini 4 Neon`、`Gemini 4 Hydrogen`、`Nano Banana 2.1`、`Gemini 4 Live`、`Gemini 4 Live Translate`、`Gemini 3.8 Flash TTS`、`Gemini 3.5 Transcribe`
  - **Agnes**：`Agnes 3.0 Pro`、`Agnes 3.0 Flash`、`Agnes 2.5 Flash`、`Agnes 2.0 Flash`、`Agnes 1.5 Flash`、`Agnes Image 2.5 Flash`
- **9 类用途路由（`[routes.*]`）**：
  - `conversation`（对话）、`memory_summary`（记忆 Dreaming 总结）、`search`（联网搜索）、`ocr`（文档/图片 OCR）、`read_aloud`（回答朗读 TTS）、`transcription`（录音转写 ASR）、`live_conversation`（实时语音 Live）、`image_generation`（图像生成/编辑）、`live_translation`（实时翻译）
- **热插拔与自动计费**：
  - Web、Desktop、Android 均内置结构化表单与 TOML 编辑器；Desktop 端还通过 `notify` 监听磁盘目录文件变化自动热重载。
  - 每个模型支持 9 项定价字段配置，请求完成后依据模型定价自动进行 `$` USD 结算（BYOK 与服务端均支持自定义限额或保持无上限）。

---

## 3. 安全架构与认证传输

- **网络与传输加密**：面向生产网关（默认 `chat.apich.org:443`）采用 **HTTP/3 + TLS 1.3** 并集成后量子混合密钥交换 **`X25519MLKEM768`**，支持自定义受信任 CA DER 或系统根证书（`new_h3_remote_system_roots`）以及 PIV 客户端证书 mTLS（`with_piv_identity`）。
- **内部邀请制与强 2FA**：
  - 仅凭服务端 CLI 生成的邀请码注册账户，注册时检验密码/PIN 强度。
  - 注册后立即强制绑定 **8 位 SHA-512 TOTP** 与/或 **FIDO2 Passkey**（Web 端 WebAuthn；Linux 桌面端纯 Rust `/dev/hidraw*` CTAPHID + CTAP2 实现）。
- **有状态多会话与最小攻击面**：
  - 不开放任何网络可访问的 Admin Web 节点或管理员账号；管理操作全部通过服务端本地环境（环境变量与 `chat-server` CLI）执行：
    `migrate` / `invite` / `revoke-invite` / `purge-expired-pending` / `serve` / `serve-h3` / `serve-h3-network` / `disable-user` / `budget-service` / `budget-user` / `budget-settle` / `budget-release`。

---

## 4. UX、主题与核心功能

- **Zed 极简风格 UI 与 9 套主题**：`System`（跟随系统）、`Light`（极简亮色）、`Dark`（极简暗色）、`Macaron`（马卡龙）、`Morandi`（莫兰迪）、`Monet`（莫奈）、`Earth`（大地）、`Candy`（糖果）、`Retro`（复古），结合圆角、阴影与毛玻璃层次、可调字号、全应用中英双语界面、默认回答语言与默认朗读语言设置。
- **树形对话与完整富文本**：支持编辑历史 Prompt、任意消息分支重新生成（树形结构保留全部历史分支），以及含数学公式、表格、代码高亮、交互卡片与媒体的 `.markdown` / `.mdx` 渲染。
- **L1 / L2 两级记忆与离线 Dreaming**：在线对话可由模型写入 L2 结构化检索索引（原始 Transcript 可追踪），L1 不可直接写入，由离线/定期 Dreaming 任务调用配置的文本模型压缩总结生成并注入上下文开头；支持单对话与单条 Prompt 维度的读写授权控制、手动查看/编辑 L2 与手动触发总结。
- **定制 Skills**：支持针对特定功能或工作流编写、复用自定义注入提示词。
- **存储、同步与分享**：支持 C-S 同步、仅本地存储（IndexedDB / 本地加密 `.bundle`）、以及无痕临时对话（Incognito）；支持选择部分或全部对话分支创建公开或私密分享链接并随时撤销，支持 JSON 与加密 `.bundle` 导入/导出。

---

## 5. 本地构建与运行

### 5.1 启动本地开发数据库与服务端

本地开发可使用 [compose.dev.yaml](compose.dev.yaml) 启动 PostgreSQL 18（仅绑定 `127.0.0.1`）：

```sh
mkdir -p .local && chmod 700 .local && umask 077
if [ ! -e .local/postgres-password ]; then openssl rand -hex 32 > .local/postgres-password; fi
export CHAT_POSTGRES_PASSWORD_FILE="$PWD/.local/postgres-password"
docker compose -f compose.dev.yaml up -d --wait

export CHAT_DATABASE_URL="postgres://chat:$(cat "$CHAT_POSTGRES_PASSWORD_FILE")@127.0.0.1:55432/chat"
export CHAT_TOTP_KEY_BASE64="$(openssl rand -base64 32)"
export CHAT_DATA_KEY_BASE64="$(openssl rand -base64 32)"

# 初始化数据库并生成首个邀请码
cargo run -p chat-server -- migrate
cargo run -p chat-server -- invite
cargo run -p chat-server -- serve
```

> 生产/外网 HTTP/3 模式请使用 `serve-h3` 或 `serve-h3-network` 并配置 TLS 证书及 `CHAT_PASSWORD_BLOCKLIST_PATH`。

### 5.2 运行 Web 客户端（Leptos + Trunk）

```sh
cd crates/chat-web
trunk serve
# 默认监听 http://127.0.0.1:8080/
```

### 5.3 构建与运行 Desktop 客户端（Linux / Windows）

```sh
cargo build -p chat-desktop
cargo run -p chat-desktop
```

### 5.4 构建纯 Rust Android APK（`cargo-apk2`）

需要安装 `cargo-apk2`、Android SDK（Platform 35）及 NDK，以及 Rust Android 目标（`aarch64-linux-android` / `x86_64-linux-android`）：

```sh
cd crates/chat-android
ANDROID_HOME=/path/to/Android/Sdk \
ANDROID_NDK_ROOT=/path/to/Android/Sdk/ndk/<version> \
cargo apk2 build --target aarch64-linux-android

# 模拟器（x86_64）
ANDROID_HOME=/path/to/Android/Sdk \
ANDROID_NDK_ROOT=/path/to/Android/Sdk/ndk/<version> \
cargo apk2 build --target x86_64-linux-android
```

---

## 6. 当前验证范围说明

- **已验证项**：工作区全量 Rust 编译检查（`cargo check --workspace`）、Web Wasm 编译（`cargo check -p chat-web --target wasm32-unknown-unknown`）及本地浏览器 DOM 启动渲染、Desktop 二进制与测试编译检查（`cargo build -p chat-desktop` / `cargo check -p chat-desktop --tests`）、Android `aarch64-linux-android` 与 `x86_64-linux-android` 签名 APK 构建与零 Kotlin/Java 验证。
- **待联调/专项验证项**：真实第三方付费模型 API 密钥端到端调用（除离线编译与本地模拟测试外）、物理 FIDO2 安全密钥与 PIV 智能卡硬件握手、真实 Android 设备运行与专项安全团队深度安全审计。
