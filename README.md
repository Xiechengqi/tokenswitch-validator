# TokenSwitch Validator

Provider × Agent client compatibility validator for TokenSwitch.

一个 Rust 单二进制 Web 应用：对「Agent CLI × 供应商」矩阵逐格实测——真实启动 CLI、真实发请求、真实判定结果——并把兼容性矩阵以可嵌入的实时 SVG 徽章发布出去。

## 它回答什么问题

「这个 Agent CLI 用这个供应商的模型，到底能不能正常工作？」不是推测，是实测：

1. 在执行机器上通过 SSH 启动真实的 CLI 二进制（claude-code、codex、opencode、pi、grok、codebuddy、freehand……），每次运行使用隔离沙箱 HOME/work/tmp
2. 本地执行时可经过旁路代理（tap）访问目标供应商的 Share 地址；远程 SSH 执行当前直连目标地址，不使用本机 tap
3. 跑三个场景：**基础对话**、**工具调用**、**多轮会话**，逐场景判定 pass/fail/error
4. 全量 HTTP 交换落库（SSE 事件计数、终止事件、request-id、错误摘录），可与 Router 请求日志对账
5. 结果汇入矩阵，公开发布为 JSON API 和可嵌入 README 的 SVG 徽章

例如 OpenCode Zen 使用固定 Chat 模型时，旧版 Client 会在本地拒绝 Claude Code 的自适应思考和 Codex 的默认缓存搜索。Codex 的模型元数据回退预警有时出现在真正的终态错误之前。判定时优先检查 CLI 终态。

## 快速开始

### 下载预编译二进制

从 [Releases](../../releases) 下载 `tokenswitch-validator-linux-amd64`（或 arm64），均为静态链接 musl 二进制，无运行时依赖：

```sh
chmod +x tokenswitch-validator-linux-amd64
sudo mv tokenswitch-validator-linux-amd64 /usr/local/bin/tokenswitch-validator
```

### 从源码构建

```sh
./build.sh          # 产出 dist/tokenswitch-validator-linux-amd64，自动冒烟验证
```

需要 Rust 1.94+；musl 静态编译需要 `cargo-zigbuild` 和 zig（缺失时脚本自动退化并提示）。缓存策略见[本地构建](#本地构建)一节。

### 启动

```sh
./tokenswitch-validator
```

零配置即可运行：默认监听 `0.0.0.0:8790`，数据写入 `./data/`。**默认没有登录认证——`/admin` 直接可用**。需要密码保护时启动加 `--admin-password`：

```sh
./tokenswitch-validator --admin-password 'your-secret-password'
```

### 访问面板

1. 浏览器打开 `http://<服务器地址>:8790/admin`——免密模式下直接进入
2. 启用认证时：用启动指定的密码登录，首次登录强制绑定 TOTP 二次认证（扫码 + 验证一次动态码）
3. 面板无任何跨域/域名限制：LAN IP、tailscale、端口转发、反向代理、iframe 嵌入，任意路径可达即可用

## 配置

全部参数都有对应环境变量，命令行优先：

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--listen` | `TSV_LISTEN` | `0.0.0.0:8790` | HTTP 监听地址 |
| `--data-dir` | `TSV_DATA_DIR` | `./data` | 数据目录（SQLite、产物、沙箱） |
| `--public-base-url` | `TSV_PUBLIC_BASE_URL` | 空 | 对外地址，如 `https://validator.example.org` |
| `--trusted-proxies` | `TSV_TRUSTED_PROXIES` | 空 | 可信代理 IP/CIDR，逗号分隔 |
| `--client-ip-header` | `TSV_CLIENT_IP_HEADER` | 空 | 可信代理传递客户端 IP 的头名 |
| `--admin-password` | `TSV_ADMIN_PASSWORD` | 空 | 管理员密码。**空 = 完全免密**；设置后每次启动以它为权威密码覆盖 |
| — | `RUST_LOG` | `info` | 日志级别 |

### 关于 `--public-base-url`

**大多数部署不需要设置**。未配置时：

- 着陆页的嵌入片段按请求的 `Host` 头推导生成（`x-forwarded-proto`  honored）
- CSRF 校验以 `Origin` 权威部分 == `Host` 头比对——这对多路径可达的自托管服务（LAN IP、tailscale、主机名、反代域名同时可用）是正确行为

需要显式设置的场景：HTTPS 反代后希望嵌入片段固定生成规范 https 地址。它是设置项 `public_base_url` 的种子值，之后可在管理后台在线修改。

## 核心概念

```
Router 连接                 一套 Router 及其自动发现的 Share 资源
  ├── Agent CLI             claude-code / codex / opencode / pi / grok / codebuddy / freehand
  └── Provider + Target     供应商及其 Share 地址/协议/模型（同一页管理）
        └── 格子 (Cell)     Agent × Provider 的一个交叉点
              └── 运行 (Run)  一次实测：逐场景执行、判定、留证；操作审计在同一页查看
```

### 配置一个矩阵的步骤

1. **Router**：在「供应商」页点「添加 Router」，只需要填 Router 地址、管理员邮箱、管理员密码，点「保存并连接导入」。密码只用于本次登录；系统注册设备密钥、取回用户 API Token，并把账号下**所有可调用的 Share 全部导入为 Share 卡片**
2. **选择 Share**：导入后「供应商」页按「供应商 logo + 名称」分页签，每个页签里是该供应商的全部 Share 卡片（在线状态、协议与模型、用量/并发/有效期）。**点击卡片上的「用于测试」选择用哪个 Share 做测试**——导入本身不再自动挑选；换选直接点另一张卡片，自定义 Key 和频率等手工调优会保留
3. **Agents CLI（执行机器）**：在「Agents CLI」页只填执行机器 IP。机器需提前配置 root SSH 密钥免密；系统通过 SSH 扫描 `/data/<cli>/bin`，自动发现 CLI（含 Freehand）、接入远程二进制并启用对应矩阵行
4. **触发**：在「矩阵」页把鼠标悬停到格子上点「启动」。默认没有任何自动执行；如需自动化，先打开矩阵顶部全局开关，再逐格打开「自动」

「供应商」页同时展示 Router 连接、供应商 Share 卡片和当前选择：每个 Router 会显示管理员邮箱、设备 ID、免密码同步会话状态、卡片/目标数量、上次同步结果；点击「重新获取并更新」会使用可旋转 refresh session 拉取最新 Share 卡片——新 Share 出现为新卡片，消失的 Share 若仍被目标引用会标记「已消失」并阻止选择，已选目标的地址/协议/模型会静默跟随上游刷新。旧的「目标」入口会重定向到这里。「运行」页同时包含运行历史与审计日志，旧的「审计」入口会重定向到该页的审计区。

高级手工 Target/Agent 模板仍保留在折叠区，正常 Router 导入 + 机器扫描流程不需要配置。

### 三个判定场景

| 场景 | 干什么 | 判 pass 要求 |
|---|---|---|
| `basic` | 单轮问答（算数题） | 回答包含正确结果 |
| `tool` | 需要读文件的问题 | 回答包含预埋的秘密字符串（证明真的调用了工具） |
| `multi_turn` | 两轮上下文 | 第二轮记得第一轮的数字 |

判定结果分为通过、失败和无法判定。已确认的 HTTP 400 记作 `fail/http_400`。认证、额度、限流、超时和上游不可用分别给出原因。单独的元数据预警或恢复后的重连不影响正确回答。续聊首轮确定失败时跳过第二轮。

### OpenCode Zen 的两种连接方式

推荐连接的 Codex 沙箱使用 `stream_max_retries=0`，长 Retry-After 也能及时显示首个失败结果。原始模板继续保留 CLI 自身的重连行为。Zen 测试遇到限流时会跳过本轮其余场景。若 Codex 终态只报告 HTTP 状态和请求 ID，Validator 用同一 ID 的 Router 日志区分免费通道要求和本地冷却，管理端只显示固定的分类提示。

1. 先更新 Client 和 Router，再启动新版 Validator。启动前备份数据库。迁移 0007 保留已有判定和自定义模板。重新同步测试环境的 Share，获取每个 App 的远端绑定。
2. 在管理矩阵打开 OpenCode Zen 的 Codex 或 Claude Code 格子。默认执行原始配置，继续使用数据库中的模板。切到「推荐连接」后单独运行三个场景。两组分别显示最近结果和历史，调度及公开 JSON、SVG 只用原始配置。
3. 推荐连接只识别未修改的内置模板。它从已导入的 HTTPS Share 查询带 `expectedShareId`、`expectedProviderId` 的当前目录，核对工具、推理档位、模型与目录时间。绑定变化、目录过期、缺少模型或模板被修改时显示预检原因，不改写模板或用户的全局配置。
4. Codex 使用该 Share 的原生模型清单，预检时带检测到的 `client_version`，在隔离配置中设置顶层 `web_search = "disabled"`。Claude Code 使用目录档位，输出上限最多 32,000，在沙箱中关闭原生思考和延迟工具发现，保留本地 Read。首轮与续聊采用同一份配置。

在「运行」中打开相应编号，点击 Agent 详情即可查看当次模型和判定。旧记录仅在已脱敏的输出摘录含有终态时显示 v2 复核。对已完成的 Zen 旧记录，可点击「只读复核 Router 日志」，用当前环境的读取权限重新核对请求数。只读复核不启动 CLI，不修改原判定和计数。只有同一请求 ID 确认的 HTTP 错误才会补充到终态诊断。

尝试次数、进程数与 Router 日志条数分别计算。对账按场景时间、Share、App、操作、客户端及版本核对请求 ID，去重并排除健康检查。重叠运行缺少 ID 或日志不完整时保持未确认。匹配表示观测到相应请求，HTTP 400 也可匹配。若出现 `free_lane_gate`，应遵守上游免费模型使用条件和重试时间，暂停真实通道验收。诊断仅在管理端展示，请按部署环境限制管理端访问。

### 调度与执行控制

**默认严格手工：服务启动后不会自动运行任何矩阵格子。** 自动执行需要两道显式开关同时成立：

1. 矩阵顶部的全局「自动调度」开关打开
2. 该格子自己的「自动」开关打开（鼠标悬停格子可见）

手工「启动」永远可用，不受自动调度开关影响。格子运行/排队时悬停可点「停止」：未开始的队列项直接移除，正在执行的 CLI 收到协作式取消。自动模式打开后，调度器仍保留原有的每日定时、过期复验、版本变化复验、24h 冷却、预算和磁盘护栏。

## 嵌入徽章

着陆页（`/`）给出三种即拷即用的嵌入代码。Markdown 示例：

```markdown
[![TokenSwitch compatibility matrix](https://你的地址/embed/matrix.svg?env=default&theme=auto)](https://你的地址/)
```

- `theme=auto|light|dark`：auto 跟随 `prefers-color-scheme`，GitHub 深浅色都好看
- SVG 带 ETag，客户端条件请求返回 304，缓存友好
- `camo` 代理（GitHub 图片缓存）兼容

### 公开端点

| 端点 | 内容 |
|---|---|
| `/` | 着陆页 + 嵌入代码（无公开环境时显示说明） |
| `/embed/matrix.svg?env=<slug>&theme=<t>` | 实时 SVG 徽章 |
| `/api/v1/matrix?env=<slug>` | 矩阵 JSON（仅公开环境、脱敏） |
| `/api/v1/status` | 服务状态 JSON |
| `/healthz` | 健康检查 |

公开面只读、不泄露密钥；非公开环境的数据不出现在任何公开端点。

## 生产部署

### 反向代理（推荐 nginx + TLS）

```nginx
server {
    listen 443 ssl;
    server_name validator.example.org;

    location / {
        proxy_pass http://127.0.0.1:8790;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Real-IP $remote_addr;
    }
}
```

注意三点：

1. **`Host` 建议透传**——嵌入片段按请求 Host 推导，透传后片段地址对访问者有效
2. 会话 Cookie 不带 `Secure`，纯 HTTP 的 LAN/内网访问可正常登录
3. 启动参数 `--trusted-proxies` 填代理 IP、`--client-ip-header X-Real-IP`，登录限速才能按真实客户端 IP 分组

### systemd 单元示例

```ini
[Unit]
Description=TokenSwitch Validator
After=network.target

[Service]
Type=simple
User=validator
WorkingDirectory=/var/lib/tokenswitch-validator
ExecStart=/usr/local/bin/tokenswitch-validator --data-dir /var/lib/tokenswitch-validator/data
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

## 安全模型速览

**认证是显式选择加入的**：默认完全免密，任何能访问端口的人都能操作面板——请只在内网/可信网络这样跑，或用 `--admin-password` 启用认证。启用后：

- 密码 argon2id 哈希存储；启动参数是权威来源，每次启动覆盖
- 首次登录强制绑定 TOTP（RFC 6238）二次认证
- 登录限速：单 IP 5 次/分，全局 20 次/15 分钟并锁定
- 无 CSRF/跨域/域名限制（自托管多路径可达是常态，面板不设此类障碍）；会话 Cookie `HttpOnly; SameSite=Lax`
- 沙箱执行：每个场景独立 HOME/work/tmp，进程组杀伤，超时强杀，产物脱敏（密钥永不落库摘录）
- 数据库单文件 SQLite，0600；备份同理

## 本地构建

`./build.sh` 的缓存策略保证 target 不无界膨胀：

- release 构建使用隔离目录 `.build-release/`，与 `cargo test` 的 dev 缓存互不污染
- `Cargo.lock` 哈希变化时自动清空重建（依赖版本更替留下的失效产物是唯一无界增长源）
- 哈希不变时增量复用——无变化重跑约 0.5 秒
- `--clean` 强制冷建；`--arch arm64` 交叉编译；`--no-smoke` 跳过冒烟

```sh
./build.sh                  # 默认 amd64 + 冒烟
./build.sh --arch arm64     # 交叉 arm64（需要 zigbuild+qemu 才冒烟）
./build.sh --clean          # 冷建
```

产物：`dist/tokenswitch-validator-linux-<arch>` + `.sha256`，静态 musl，`ldd` 报 "not a dynamic executable"。

## 开发

```sh
cargo test          # 311 个测试
cargo check
```

发布流水线（GitHub Actions）：push 到 `main` 自动构建双架构 musl 二进制、冒烟、发布可变 `latest` release；`workflow_dispatch` 可对任意 main 上的 commit 发布不可变 release。实施规划与决策记录见 [PLAN.md](PLAN.md)。
