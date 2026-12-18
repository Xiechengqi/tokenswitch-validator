# 自动发现与远程执行设计（待实施）

> 用户决策已确认（2026-12-18）：① 验证运行通过**远程 SSH 执行**；② 用 **Router 管理员账号**（邮箱+密码）自动加载资源；③ 目标机约定 **root + 已配好密钥免密**。

## 三个里程碑

### M1 环境自动配置：router URL + 管理员邮箱/密码 → 自动加载全部资源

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
- `environments` 表/form 简化：只填 `router_url`、`admin_email`、`admin_password`（密码不入库——只用于首次登录拿 session？注意：session 会过期，要么存密码要么定期重登，需与用户确认存密码的接受度；密码加密存 settings）
- Target 自动创建：share → target 映射：`tunnelUrl`→base_url、`appType`→protocols/models 推导、share 的调用密钥从哪来（**未勘察**：share invoke token 如何获取，查 `user_grants`/`ShareTokenPeriod` 或 admin shares 详情 API）
- slug/name 自动派生，表单一键"连接并导入"

### M2 SSH 机器注册与 agent 自动发现

- 新表 `machines`：ip、ssh_user（默认 root）、ssh_port（默认 22）、状态、扫描结果 JSON、最后扫描时间
- 表单只填 IP；后台 `ssh -o BatchMode=yes -o ConnectTimeout=5 root@<ip>` 扫描
- **安装约定（已核实）**：`/data/<cli>/{bin,data,env,upgrade.sh}`；bin 下是二进制；`/usr/local/bin/<cli>` 多为符号链接。扫描脚本逻辑：`for d in /data/*; do` 匹配已知 cli 名（claude/codex/pi/grok/opencode/devin/agy/antigravity/omp），取 `<cli>/bin/` 下可执行文件、`--version` 输出、env 文件内容、data 目录结构
- Agent 配置改为按机器维度：`agents` 表加 `machine_id`，binary_path 是远程路径

### M3 远程 SSH 执行（最大改造）

- executor 抽象出 `ExecutionBackend` trait：`LocalBackend`（现状）+ `SshBackend`
- SshBackend 语义：远程 mktemp 沙箱目录（HOME/work/tmp）、`ssh host 'cd sandbox && env ... cli ...'`、进程组杀伤=远程 `pkill -KILL -g` 或对侧 wrapper、超时两侧都要、产物用 `ssh cat`/`scp` 或流式 tar 回收
- tap 无法跨 SSH 旁路远程 HTTP 流量——方案：远程机器也跑一个精简 tap 代理（或 ssh -R 反向隧道把远程流量引回本机 tap），**设计开放点**
- orchestrator 单元互斥/并发按机器维度重设

## 既有事实（勿重复调研）

- Router 登录**不是**裸密码 POST，必须 ed25519 设备签名；`PROTOCOL_EPOCH` 常量值需从 src/store.rs 抄
- 本机 `/data/` 已有 claude/codex/pi/grok/opencode/devin/agy/antigravity/omp/miao 等目录，可作扫描逻辑的活体样本
- `/data/claude/env` 是 bashrc 片段模板（`ANTHROPIC_BASE_URL` 等），不是 CLI 运行时实际 env 的全部
- 当前 executor 全本地假设：沙箱在 `data_dir/sandboxes`、进程组 `killpg`、产物本地文件——远程化影响面大，executor.rs/orchestrator.rs/tap.rs 都会动
