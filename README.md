# TokenSwitch Validator

**简体中文** | [English](README_EN.md)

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

默认监听 `127.0.0.1:8790`，数据写入 `$HOME/.tokenswitch-validator/`。本机可免密启动。远程监听或通过反向代理开放时请先设置管理员密码。详见[升级、运行与恢复](docs/operations.md)。

升级前请固定数据目录。若当前目录有 `data/validator.db` 且默认位置没有数据库，无参数启动会停止。使用 `--data-dir ./data` 沿用旧库，或显式指定新目录。v9 保留旧远程结果供查阅，换机后需重新验证。

旧版的 `./data` 不会自动迁移。升级时可用 `--data-dir` 指向原目录的绝对路径，继续使用原数据库。

```sh
./tokenswitch-validator --admin-password 'your-secret-password'
```

### 访问面板

1. 本机打开 `http://127.0.0.1:8790/admin`。
2. 首次登录使用启动密码。以后可从侧栏修改密码，重启后继续使用新密码。
3. 管理写操作检查浏览器来源。反代保留外部 Host 和端口，公开嵌入使用独立端点。

## 版本管理与升级

「设置 → 版本」卡片提供服务自管理能力（参考 Router 的同名机制）：

- **信息**：当前版本/commit/构建时间、运行时长、二进制路径、服务方式（systemd 或 nohup）、上次升级结果
- **检查更新**：对 GitHub `latest` release 的 `tokenswitch-validator-linux-<arch>` 资产做 HEAD 检查；后台每 30 分钟自动刷新
- **升级**：下载发布二进制 + `.sha256` 校验文件，校验通过后备份当前二进制为 `<二进制>.bak`、原子替换、自动重启。全程页内实时日志，重启后页面自动恢复。因此发布 release 时**必须同时上传 `.sha256` 同名侧车文件**（`build.sh` 已自动产出）
- **重启**：Linux 下通过 `exec` 原位重新加载安装路径的二进制，保留 PID、启动参数、工作目录、环境变量和日志输出。通过运行时长、构建提交和上次升级结果核验。若修改了 systemd 单元或环境文件，请使用服务管理器重启。
- **回滚**仅替换程序。涉及数据库版本变化时先按恢复手册停服并还原配套备份。

升级过程跨进程：重启前的进度写入 `<data-dir>/self-upgrade.json`，新进程启动时核对二进制 sha256 并把结果写入 `<data-dir>/self-upgrade-outcome.json` 展示在卡片上。注意**重启会清空内存会话**，所有管理员需要重新登录。

## 配置

全部参数都有对应环境变量，命令行优先：

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--listen` | `TSV_LISTEN` | `127.0.0.1:8790` | HTTP 监听地址 |
| `--data-dir` | `TSV_DATA_DIR` | `$HOME/.tokenswitch-validator` | 数据目录（SQLite、产物、沙箱） |
| `--public-base-url` | `TSV_PUBLIC_BASE_URL` | 空 | 对外地址，如 `https://validator.example.org` |
| `--trusted-proxies` | `TSV_TRUSTED_PROXIES` | 空 | 可信代理 IP/CIDR，逗号分隔 |
| `--client-ip-header` | `TSV_CLIENT_IP_HEADER` | 空 | 可信代理传递客户端 IP 的头名 |
| `--admin-password` | `TSV_ADMIN_PASSWORD` | 空 | 管理员密码。无已有凭据时仅本机允许为空；仅在首次启动时播种初始密码，此后以数据库为准（UI 修改不会被覆盖） |
| — | `RUST_LOG` | `info` | 日志级别 |

### 关于 `--public-base-url`

**大多数部署不需要设置**。未配置时：

- 着陆页的嵌入片段、SVG 页脚链接按请求的 `Host` 头推导生成（`x-forwarded-proto` honored）——用任意域名或裸 IP:port 访问，复制到的片段都对应当次访问路径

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
2. **选择 Share**。同步目录后，通过卡片下的按钮固定目标。换卡需复测，旧目标专用 Key 会被清空。
3. **执行机器**。在 Agents CLI 页填写 SSH 地址、端口和用户。建议使用已配置密钥的最小权限账户，确保能扫描 `/data/<cli>/bin` 和运行目标 CLI。
4. **首测**。在环境中启用推理后，打开矩阵格子启动验证。按需单独开启公开发布。自动调度仅覆盖原生组合。

目录缺少关键字段时同步失败。已选 Share 明确撤权或消失后目标留空，保留供应商和历史。更换 Router 地址或账号前先备份，按新身份重新连接。卡片提供只读路由解析、买方租约核对和需确认的真实路由测试。

高级手工 Target/Agent 模板仍保留在折叠区，正常 Router 导入 + 机器扫描流程不需要配置。

### 三个判定场景

| 场景 | 干什么 | 判 pass 要求 |
|---|---|---|
| `basic` | 单轮问答（算数题） | 回答包含正确结果 |
| `tool` | 需要读文件的问题 | 回答包含预埋的秘密字符串（证明真的调用了工具） |
| `multi_turn` | 两轮上下文 | 第二轮记得第一轮的数字 |

判定结果分为通过、失败和无法判定。已确认的 HTTP 400 记作 `fail/http_400`。认证、额度、限流、超时和上游不可用分别给出原因。单独的元数据预警或恢复后的重连不影响正确回答。续聊首轮确定失败时跳过第二轮。

### OpenCode Zen 的两种连接方式

[OpenCode 官方说明](https://opencode.ai/docs/console/models/#endpoints)要求免费聊天模型在 OpenCode 中使用。收到 `free_lane_gate` 后应停止测试，等待结束不代表获得访问权限。

使用未修改的内置 Codex 模板时，原始配置与推荐连接都仅在 Zen 测试沙箱中设置 `stream_max_retries=0`，避免 CLI 长时间等待重连而没有终态。原始模式保留模型、工具、参数和目录设置。数据库模板、全局 CLI 配置、自定义模板与其他供应商不变。Zen 测试遇到限流时会跳过本轮其余场景。若 Codex 终态只报告 HTTP 状态和请求 ID，Validator 用同一 ID 的 Router 日志区分免费通道要求和本地冷却，管理端只显示固定的分类提示。

1. 先更新 Client 和 Router，再启动新版 Validator。启动前备份数据库。升级保留已有判定和自定义模板。重新同步测试环境的 Share，获取每个 App 的远端绑定。
2. 在管理矩阵打开 OpenCode Zen 的 Codex 或 Claude Code 格子。默认执行原始配置，继续使用数据库中的模板。切到「推荐连接」后单独运行三个场景。两组分别显示最近结果和历史，调度及公开 JSON、SVG 只用原始配置。
3. 推荐连接只识别未修改的内置模板。它从已导入的 HTTPS Share 查询带 `expectedShareId`、`expectedProviderId` 的当前目录，核对工具、推理档位、模型与目录时间。绑定变化、目录过期、缺少模型或模板被修改时显示预检原因，不改写模板或用户的全局配置。
4. Codex 使用该 Share 的原生模型清单，预检时带检测到的 `client_version`，在隔离配置中设置顶层 `web_search = "disabled"`。Claude Code 使用目录档位，输出上限最多 32,000，在沙箱中关闭原生思考和延迟工具发现，保留本地 Read。首轮与续聊采用同一份配置。

在「运行」中打开相应编号，点击 Agent 详情即可查看当次模型和判定。旧记录仅在已脱敏的输出摘录含有终态时显示 v2 复核。对已完成的 Zen 旧记录，可点击「只读复核 Router 日志」，用当前环境的读取权限重新核对请求数。只读复核不启动 CLI，不修改原判定和计数。只有同一请求 ID 确认的 HTTP 错误才会补充到终态诊断。

尝试次数、进程数与 Router 日志条数分别计算。对账按场景时间、Share、App、操作、客户端及版本核对请求 ID，去重并排除健康检查。重叠运行缺少 ID 或日志不完整时保持未确认。匹配表示观测到相应请求，HTTP 400 也可匹配。若出现 `free_lane_gate`，应遵守上游免费模型使用条件和重试时间，暂停真实通道验收。诊断仅在管理端展示，请按部署环境限制管理端访问。

### 调度与执行控制

**默认严格手工：服务启动后不会自动运行任何矩阵格子。** 打开矩阵顶部的全局「自动调度」开关后，调度范围自动覆盖**供应商原生 CLI 格子**——即供应商与自家产品 CLI 的搭配，按名字推导：`claude_oauth` × Claude Code、`codex_oauth` × Codex、`codebuddy_oauth` × CodeBuddy、`opencode_zen` × OpenCode。没有同名 CLI 的供应商类型（当前 devin / workbuddy / deepseek）不产生原生格，将来机群加入同名 CLI 后自动生效。

- 原生格**默认参与**自动调度，鼠标悬停格子可逐格退出（再点恢复）
- 跨产品组合（如 Grok × Anthropic）**永不自动调度**，格子上的「非原生」标记说明了原因；手工「启动」对任何可运行格子永远可用
- 格子运行/排队时悬停可点「停止」：未开始的队列项直接移除，正在执行的 CLI 收到协作式取消
- 自动模式打开后，调度器仍保留原有的每日定时、过期复验、版本变化复验、24h 冷却、预算和磁盘护栏

## API 调试

在管理页侧边栏打开 [API](docs/api-console.md)（`/admin/api`），可查询公开矩阵、预览嵌入内容和下载 OpenAPI 文档。登录并绑定[私有诊断令牌](docs/diagnostics.md)后，可按授权范围预检、执行单格测试、跟踪进度和查看脱敏报告。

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
| `/embed/matrix.md?env=<slug>` | 矩阵 Markdown 纯文本表格（面向爬虫/AI，固定词汇表） |
| `/embed/failures.md?env=<slug>` | 异常报告：未通过组合的分步结果与脱敏报错（面向 client/router 排障） |
| `/api/v1/matrix?env=<slug>` | 矩阵 JSON（仅公开环境、脱敏） |
| `/api/v1/status` | 服务状态 JSON |
| `/llms.txt` | AI 发现入口：矩阵数据链接 + 项目链接（llms.txt 约定） |
| `/robots.txt` | 爬虫放行声明（`/admin` 除外） |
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
        proxy_set_header Host $http_host;
        proxy_buffering off;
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

此示例用 `--data-dir` 固定数据目录。若要使用 `validator` 账户的 `$HOME/.tokenswitch-validator`，请移除该参数，并确认该账户的主目录可写且未设置 `TSV_DATA_DIR`。

```ini
[Unit]
Description=TokenSwitch Validator
After=network.target

[Service]
Type=simple
User=validator
WorkingDirectory=/var/lib/tokenswitch-validator
EnvironmentFile=-/etc/tokenswitch-validator.env
ExecStart=/usr/local/bin/tokenswitch-validator --data-dir /var/lib/tokenswitch-validator/data
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

## 安全模型速览

**远程监听必须启用认证**。本机免密端口不可通过反代或隧道向外开放。

- 密码 argon2id 哈希存储；启动参数仅播种初始密码，UI 修改后不会被覆盖
- 登录限速：单 IP 5 次/分，全局 20 次/15 分钟并锁定
- 浏览器跨站写入会被拒绝。会话 Cookie 使用 HttpOnly 和 SameSite=Lax。远程访问应使用 HTTPS。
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
cargo test
cargo check
```

发布流水线（GitHub Actions）：push 到 `main` 自动构建双架构 musl 二进制、冒烟、发布可变 `latest` release；`workflow_dispatch` 可对任意 main 上的 commit 发布不可变 release。设计文档见 [docs/](docs/README.md)。
