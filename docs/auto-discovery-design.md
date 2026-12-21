# 自动发现与远程执行设计（M1/M2/M3 初版已实施）

> 本文记录发现和远程执行的设计。运行边界与升级步骤见[运维手册](operations.md)。

## 三个里程碑

### M1 环境自动配置：router URL + 管理员邮箱/密码 → 自动加载全部资源（已实施）

实施入口在「供应商」页的「添加 Router」（底层仍复用环境表单）和「保存并连接导入」。当前行为：

- 每个环境生成并保存一对 ed25519 service 设备密钥（settings 表，按环境隔离；删除环境时清理），先注册 `POST /v1/auth/devices/register`。
- 密码只用于当次登录，保存可轮换会话。读取用户 API Token 失败会提示处理，不自动重置。
- 同时读取 `/v1/me/shares` 与 `/v1/me/model-routing`。后者是 providerType / appCapabilities / 模型映射 / providerIdentity（familyId、icon、iconColor）的主要来源，前者补充 canInvoke、shareStatus、expiresAt、tunnelUrl、用量/并发额度和在线状态；免费 share 即使不在 `/me/shares` 也可从 model-routing 导入。
- **卡片中心模型**：每个可调用 share 按 `(share_id, providerType)` 导入为 `share_cards` 表的一行卡片——导入不再自动挑选胜者，也不写 target。同一 share 的多个 app capability 若 providerType 相同合并为一张卡，不同则各出现在对应供应商的页签下。缺少 providerType、未激活/过期、app 不受支持的 share 进导入报告的跳过清单。
- 通过卡片按钮选定目标。换卡清空旧专用 Key，保留频率设置。
- `claude` 能力映射 Messages，`codex` 能力映射 Responses + Chat Completions，`gemini` 能力映射 generateContent。模型优先取模型映射 slot；slot 为 `model`/`available` 时取 `actualModel`；同一协议使用对应 app capability 的模型。导入后可手工编辑。**passthrough 模型策略的 share 没有模型映射**（上游透传任意模型名），此时默认用**该 share 自己的测试模型**——Router 健康探测实际打通过上游的模型（capability 的 `liveModelHealthStatus.model`，缺失时回退 `modelHealthStatus.model`）；探测尚未产生模型的按 app 兜底默认（claude→`claude-sonnet-4-6`、codex→`gpt-6.2-sol`、gemini→`gemini-2.5-pro`）。导入报告/审计会标注来源，选择后可在目标编辑里改；非 passthrough 又无模型映射的 share 才跳过。
- 卡片、绑定和目标在同一事务内更新。撤回目标后保留供应商与历史，等待重新选择。
- 「供应商」页整合 Router 连接、供应商 Share 卡片与当前选择：Router 行显示设备 ID、同步会话、卡片/目标数量和上次同步结果；「重新获取并更新」调用 `POST /admin/environments/{id}/sync`，用 refresh token 轮换会话并重新执行导入。成功/失败摘要只存非敏感状态，详细失败留在审计日志。
- 「运行」页整合运行历史与审计日志；旧 `/admin/targets` 与 `/admin/audits` 路由保留为兼容重定向。

### M2 SSH 机器注册与 agent 自动发现（已实施）

在 Agents CLI 页填写地址、SSH 用户和端口，保存后扫描。建议单独的低权限账户。

- `ssh -o BatchMode=yes -o ConnectTimeout=5` 非交互连接；任何密码/主机确认提示都不会交互式阻塞
- 扫描 `/data/<cli>/bin` 下第一个可执行文件，覆盖 `claude/codex/opencode/pi/codebuddy/grok/freehand` 七个当前预设
- 读取 `--version` 与 `sha256sum`，把远程二进制路径、版本和哈希写回对应 preset agent
- `agent_machines` 固定首次绑定，其他机器扫描不会抢占，手工禁用优先。
- 扫描、版本检查、升级、执行和清理共用 SSH 策略。设置 `TSV_STRICT_SSH=1` 后，先通过可信渠道核验并录入主机密钥。
- v9 为每台机器分配独立随机标识。更换连接信息或重新绑定会使旧结果退出当前矩阵。删除机器会清空远程路径并停用关联 Agent。
- 「停用并解绑」保留结果。重新扫描后需手动启用。「补回缺失预置」仅补齐被旧版删除的模板，保留现有自定义配置。

Freehand 按 OpenAI Responses 协议接入：`freehand --json --provider openai-responses --api-base {{openai_base_url}} --api-key-env TOKENSWITCH_API_KEY --model {{model}} -p {{prompt}}`；续聊使用 `--continue`。`FREEHAND_HOME` 固定指向 sandbox HOME，避免读取宿主机登录态。

### M3 远程 SSH 执行（初版已实施）

executor 现在按 agent 是否有 machine 选择本地/远程后端：

- 远程沙箱固定为 `/tmp/tokenswitch-validator-sandboxes/<run>/<scenario>-<attempt_uuid>/{home,work,tmp,cache}`，两轮续聊仍共享同一 sandbox
- 渲染出的文件用 base64 over SSH 写入远程 sandbox；stdout/stderr 直接经 SSH 回流并沿用现有本地 artifact/redaction 管线
- 远程脚本通过 SSH stdin 传输，不出现在本机 `ssh` 进程 argv；环境变量用 shell builtin `export` 注入，避免作为 `env KEY=value` 中间进程 argv 泄露
- 每次调用两侧都有超时：validator 本地 kill SSH，远程用 `timeout <agent timeout>s` 包住 CLI
- 远程版本探测同样通过 SSH 执行 `--version` 与 `sha256sum`，并受 15 秒版本探测超时限制
- 矩阵格子停止按钮会移除未开始队列项，或对运行中 executor 发送协作式取消；远程进程最坏仍受远程 `timeout` 约束

当前明确限制：

- **tap 不参与远程执行**：远程机器无法把 `127.0.0.1` 解析到 validator 本机 tap；远程 agent 目前直连目标 Share。HTTP 交换细粒度对账需要后续做远程 tap 或 SSH 反向隧道
- 取消时尝试通过独立 SSH 会话停止远端进程组。网络中断时需要复核远端，超时作为最后保护。
- orchestrator 并发互斥仍按格子而不是按机器聚合；同一机器上的多个格子可以并行

### 矩阵执行控制（已实施）

新安装默认手工触发。打开自动调度后仅原生组合参与，资源同步使用独立开关。
