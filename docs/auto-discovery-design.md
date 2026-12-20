# 自动发现与远程执行设计（M1/M2/M3 初版已实施）

> 用户决策已确认（2026-12-18）：① 验证运行通过**远程 SSH 执行**；② 用 **Router 管理员账号**（邮箱+密码）自动加载资源；③ 目标机约定 **root + 已配好密钥免密**。

## 三个里程碑

### M1 环境自动配置：router URL + 管理员邮箱/密码 → 自动加载全部资源（已实施）

实施入口在「供应商」页的「添加 Router」（底层仍复用环境表单）和「保存并连接导入」。当前行为：

- 每个环境生成并保存一对 ed25519 service 设备密钥（settings 表，按环境隔离；删除环境时清理），先注册 `POST /v1/auth/devices/register`。
- 管理员密码只用于当次 `POST /v1/auth/password/login`，**不入库**。登录后用 session 读取 `/v1/me/api-token`；旧 Router 不明文返回 token 时调用 `/v1/me/api-token/reset` 重新生成。长期保存的是用户级 API Token，写入环境的默认推理 Key 和只读 Token；同时保存 Router 返回的可旋转 refresh token，后续无需密码即可同步。
- 同时读取 `/v1/me/shares` 与 `/v1/me/model-routing`。后者是 providerType / appCapabilities / 模型映射 / providerIdentity（familyId、icon、iconColor）的主要来源，前者补充 canInvoke、shareStatus、expiresAt、tunnelUrl、用量/并发额度和在线状态；免费 share 即使不在 `/me/shares` 也可从 model-routing 导入。
- **卡片中心模型**：每个可调用 share 按 `(share_id, providerType)` 导入为 `share_cards` 表的一行卡片——导入不再自动挑选胜者，也不写 target。同一 share 的多个 app capability 若 providerType 相同合并为一张卡，不同则各出现在对应供应商的页签下。缺少 providerType、未激活/过期、app 不受支持的 share 进导入报告的跳过清单。
- **选择即 target**：「供应商」页按「供应商 logo + 名称」分页签展示卡片（logo 取自 Router 冻结 catalog 镜像 `src/provider_icons.rs`，解析链：卡片 icon → familyId → 内置 catalog → 首字母兜底）。运营者点卡片上的「用于测试」，`POST /admin/share-cards/{id}/select` 把该卡的 base_url/协议/模型写入对应 provider × environment 的 target；换选点另一张卡即可，手工调优的 api_key/min_interval 保留。覆盖手工目标前会弹确认。
- `claude` 能力映射 Messages，`codex` 能力映射 Responses + Chat Completions，`gemini` 能力映射 generateContent。模型优先取模型映射 slot；slot 为 `model`/`available` 时取 `actualModel`；同一协议使用对应 app capability 的模型。导入后可手工编辑。**passthrough 模型策略的 share 没有模型映射**（上游透传任意模型名），此时默认用**该 share 自己的测试模型**——Router 健康探测实际打通过上游的模型（capability 的 `liveModelHealthStatus.model`，缺失时回退 `modelHealthStatus.model`）；探测尚未产生模型的按 app 兜底默认（claude→`claude-sonnet-4-6`、codex→`gpt-6.2-sol`、gemini→`gemini-2.5-pro`）。导入报告/审计会标注来源，选择后可在目标编辑里改；非 passthrough 又无模型映射的 share 才跳过。
- **同步刷新语义**：再次同步时，已被目标引用的卡片消失则标记 `present=0`（UI 显示「已消失」、禁止选择、矩阵列随之暴露失败原因），无引用的消失卡片直接退役删除；仍被引用的目标其 base_url/protocols/models 静默跟随上游卡片刷新，内容不变时不写库、不推进嵌入 revision。
- 「供应商」页整合 Router 连接、供应商 Share 卡片与当前选择：Router 行显示设备 ID、同步会话、卡片/目标数量和上次同步结果；「重新获取并更新」调用 `POST /admin/environments/{id}/sync`，用 refresh token 轮换会话并重新执行导入。成功/失败摘要只存非敏感状态，详细失败留在审计日志。
- 「运行」页整合运行历史与审计日志；旧 `/admin/targets` 与 `/admin/audits` 路由保留为兼容重定向。

以下为实施前保留的协议勘察记录：

**Router 认证协议（已勘察 cc-switch-router 源码）**：

1. 生成 ed25519 设备密钥对，注册设备：`POST /v1/auth/devices/register`（`RegisterAuthDeviceRequest`，src/api.rs:378；admission 限流但不需要预先认证——核实 `RegisterAuthDeviceRequest` 字段于 src/models.rs）
2. 之后所有签名请求：`signature = ed25519_sign(private_key, payload)`，payload 格式（src/store.rs:30330 `verify_signed_payload`）：
   ```
   {PROTOCOL_EPOCH}\n{installation_id}\n{action}\n{payload_json}\n{timestamp_ms}\n{nonce}
   ```
   签名/公钥均 base64 标准编码；时间戳偏差窗口 `SIGNED_REQUEST_MAX_SKEW_MS`；nonce 一次性（`request_nonces` 表 UNIQUE）
3. 登录：`POST /v1/auth/password/login`，body `{"email","password","authDeviceId","timestampMs","nonce","signature"}`，action 串为 `auth_password_login`，被签 payload_json 为 `{"email":...,"password":...}`（src/store/password_auth.rs:405）。成功 → session cookie（`with_session_cookie`）
4. 列资源：`GET /v1/me/shares` 带 session → `UserSharesResponse.shares: Vec<UserShareView>`（src/models.rs:789）。关键字段：`shareId/subdomain/tunnelUrl/appType/canInvoke/shareStatus/isOnline/expiresAt`
5. 管理员面：`/v1/admin/*`（Session+admin），如需全量而非自有 share 走这里（src/api.rs 路由表自查）

**validator 侧改动**：
- 新模块 `src/router_client.rs`：ed25519 签名 + 设备注册 + 登录 + shares 拉取（设备密钥存 settings 表，一个环境一对）
- `environments` 表/form 简化：填 `router_url`、`admin_email`，`admin_password` 只在连接导入表单提交时使用且不入库（用户已确认：长期凭据只存用户 API Token）
- Target 自动创建：share/capability → target 映射：`tunnelUrl`→base_url、app capability→protocols/models；调用密钥使用 Router 默认用户 API Token（scopes 含 `share:read/share:invoke/share:write`）
- slug/name 自动派生，表单一键"连接并导入"

### M2 SSH 机器注册与 agent 自动发现（已实施）

实施入口在「Agents CLI」页。操作者只填机器 IP；当前固定 `root@<ip>:22`，要求目标机预先配置密钥免密。保存后立即执行：

- `ssh -o BatchMode=yes -o ConnectTimeout=5` 非交互连接；任何密码/主机确认提示都不会交互式阻塞
- 扫描 `/data/<cli>/bin` 下第一个可执行文件，覆盖 `claude/codex/opencode/pi/codebuddy/grok/freehand` 七个当前预设
- 读取 `--version` 与 `sha256sum`，把远程二进制路径、版本和哈希写回对应 preset agent
- `agent_machines` 表记录 agent → machine 归属；重复扫描会更新归属和版本。重新扫描以结果为准，机器上消失的 preset CLI 会被停用
- 删除机器会同时停用关联 agent，避免远程路径被当作 validator 本机路径误执行

Freehand 按 OpenAI Responses 协议接入：`freehand --json --provider openai-responses --api-base {{openai_base_url}} --api-key-env TOKENSWITCH_API_KEY --model {{model}} -p {{prompt}}`；续聊使用 `--continue`。`FREEHAND_HOME` 固定指向 sandbox HOME，避免读取宿主机登录态。

### M3 远程 SSH 执行（初版已实施）

executor 现在按 agent 是否有 machine 选择本地/远程后端：

- 远程沙箱固定为 `/tmp/tokenswitch-validator-sandboxes/<run>/<scenario>/{home,work,tmp,cache}`，两轮续聊仍共享同一 sandbox
- 渲染出的文件用 base64 over SSH 写入远程 sandbox；stdout/stderr 直接经 SSH 回流并沿用现有本地 artifact/redaction 管线
- 远程脚本通过 SSH stdin 传输，不出现在本机 `ssh` 进程 argv；环境变量用 shell builtin `export` 注入，避免作为 `env KEY=value` 中间进程 argv 泄露
- 每次调用两侧都有超时：validator 本地 kill SSH，远程用 `timeout <agent timeout>s` 包住 CLI
- 远程版本探测同样通过 SSH 执行 `--version` 与 `sha256sum`，并受 15 秒版本探测超时限制
- 矩阵格子停止按钮会移除未开始队列项，或对运行中 executor 发送协作式取消；远程进程最坏仍受远程 `timeout` 约束

当前明确限制：

- **tap 不参与远程执行**：远程机器无法把 `127.0.0.1` 解析到 validator 本机 tap；远程 agent 目前直连目标 Share。HTTP 交换细粒度对账需要后续做远程 tap 或 SSH 反向隧道
- 取消首先断开/结束 SSH 侧等待，远程子孙进程依赖远程 `timeout` 最终回收；尚未实现远程进程组精确 `pkill`
- orchestrator 并发互斥仍按格子而不是按机器聚合；同一机器上的多个格子可以并行

### 矩阵执行控制（已实施）

自动执行默认完全关闭，迁移也会把既有安装切到手工模式。自动调度需要两道显式开关：矩阵顶部全局开关 + 每个格子的「自动」开关。手工启动不受全局开关影响。悬停格子会出现「启动/停止」和「自动开/关」控制。

## 既有事实（勿重复调研）

- Router 登录**不是**裸密码 POST，必须 ed25519 设备签名；`PROTOCOL_EPOCH` 常量值需从 src/store.rs 抄
- 本机 `/data/` 已有 claude/codex/pi/grok/opencode/freehand/devin/agy/antigravity/omp/miao 等目录，可作扫描逻辑的活体样本
- `/data/claude/env` 是 bashrc 片段模板（`ANTHROPIC_BASE_URL` 等），不是 CLI 运行时实际 env 的全部
- 当前 executor 全本地假设：沙箱在 `data_dir/sandboxes`、进程组 `killpg`、产物本地文件——远程化影响面大，executor.rs/orchestrator.rs/tap.rs 都会动
