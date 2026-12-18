# TokenSwitch Validator

Provider × Agent client compatibility validator for TokenSwitch.

一个 Rust 单二进制 Web 应用：对「Agent CLI × 供应商」矩阵逐格实测——真实启动 CLI、真实发请求、真实判定结果——并把兼容性矩阵以可嵌入的实时 SVG 徽章发布出去。

## 它回答什么问题

「这个 Agent CLI 用这个供应商的模型，到底能不能正常工作？」不是推测，是实测：

1. 在隔离沙箱里启动真实的 CLI 二进制（claude-code、codex、opencode、pi、grok、codebuddy……）
2. 让它经过旁路代理（tap）访问目标供应商的 Share 地址，发起真实推理请求
3. 跑三个场景：**基础对话**、**工具调用**、**多轮会话**，逐场景判定 pass/fail/error
4. 全量 HTTP 交换落库（SSE 事件计数、终止事件、request-id、错误摘录），可与 Router 请求日志对账
5. 结果汇入矩阵，公开发布为 JSON API 和可嵌入 README 的 SVG 徽章

它能抓到的事实举例（本仓库开发过程中真实抓到的）：zen 拒绝 claude-code 的 thinking 控制参数、codex 默认开启的 hosted web_search 被上游 400、opencode 某个版本与 zen 的流格式不兼容、pi 的 apiKey 字段需要 `$` 前缀才做环境变量插值。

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
环境 (Environment)          一套共享配置的命名空间（如 default）
  ├── Agent CLI             claude-code / codex / opencode / pi / grok / codebuddy
  ├── Provider              Devin / OpenCode Zen / WorkBuddy / ……
  └── Target                Provider × 模型 × Share 地址 的组合
        └── 格子 (Cell)     Agent × Provider 的一个交叉点
              └── 运行 (Run)  一次实测：逐场景执行、判定、留证
```

### 配置一个矩阵的步骤

1. **环境**：在「环境」页新建一个环境（如 `default`），按需填 Router 地址和 read token（对账用），勾选「公开」后其矩阵才会出现在公开端点
2. **Target**：在「Targets」添加供应商目标——填 Share 地址、API Key、模型名
3. **触发**：在「矩阵」页逐格点 run，或等调度器自动跑

### 三个判定场景

| 场景 | 干什么 | 判 pass 要求 |
|---|---|---|
| `basic` | 单轮问答（算数题） | 回答包含正确结果 |
| `tool` | 需要读文件的问题 | 回答包含预埋的秘密字符串（证明真的调用了工具） |
| `multi_turn` | 两轮上下文 | 第二轮记得第一轮的数字 |

判定结论三态：**pass**（实测通过）、**fail**（跑通了但行为不对）、**error**（无法判定：CLI 崩溃、协议被拒、超时等）。fail 和 error 都是真实信息——矩阵存在的意义就是区分这三种。

### 调度与自动化

调度器每分钟扫一遍（可在设置页调整）：

- `daily@HH:MM` 每日全量扫尾
- 过期格子（结果太老）自动重测，同一格子 24h 冷却
- CLI 版本变化自动重测（周期性探测二进制版本/哈希）
- 每日 token 预算限额，超预算自动停止消耗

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
