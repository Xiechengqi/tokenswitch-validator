# TokenSwitch Validator 规划文档

> **状态**：草案 v5，待评审（2026-12-17）。各版本的变化见附录 D。
>
> **范围**：独立仓库 `tokenswitch-validator`，对外地址是 `https://validator.tokenswitch.org`。怎么部署不在本文范围，本文只写应用对部署环境的要求（§13.1）。§18 的待定事项确认后开始实现。实现按 §19 的步骤推进，每完成一步，就在 §19 的对应位置打勾。
>
> **现有脚手架**：仓库里已有 `Cargo.toml`、`src/models.rs` 草稿、内嵌的 htmx 和图标。实现时以本文为准，差异见附录 C。

## 目录

- [0. 一页摘要](#0-一页摘要)
- [1. 背景](#1-背景)
- [2. 目标与非目标](#2-目标与非目标)
- [3. 核心概念](#3-核心概念)
- [4. 总体架构](#4-总体架构)
- [5. 数据模型](#5-数据模型)
- [6. 执行引擎](#6-执行引擎)
- [7. Agent 预设](#7-agent-预设)
- [8. 供应商与接入目标](#8-供应商与接入目标)
- [9. 管理界面](#9-管理界面)
- [10. 公开访问与 SVG 嵌入](#10-公开访问与-svg-嵌入)
- [11. HTTP 接口](#11-http-接口)
- [12. 安全](#12-安全)
- [13. 运行与维护](#13-运行与维护)
- [14. 与 TokenSwitch 的衔接](#14-与-tokenswitch-的衔接)
- [15. 自身的验证策略](#15-自身的验证策略)
- [16. 里程碑](#16-里程碑)
- [17. 风险](#17-风险)
- [18. 待确认事项](#18-待确认事项)
- [19. 实现步骤与进度](#19-实现步骤与进度)
- [附录 A：CLI 参数速查](#附录-acli-参数速查)
- [附录 B：预设模板全文](#附录-b预设模板全文)
- [附录 C：现有脚手架与调整项](#附录-c现有脚手架与调整项)
- [附录 D：文档变更记录](#附录-d文档变更记录)

---

## 0. 一页摘要

**做什么。** 一个 Rust 单二进制 Web 应用，对外地址是 `https://validator.tokenswitch.org`。核心是一张二维表：列是供应商，行是 Agent 客户端。每个格子回答一个问题："这个 Agent 经 TokenSwitch 接这个供应商，能不能正常干活？"

**怎么验。** 对每个格子，在一次性的隔离 HOME 里启动真实的 Agent CLI（无头模式），让它经测试环境的 Router 访问该供应商，跑三个场景：基础对话、工具调用、多轮续聊。
- 每个场景的答案都依赖随机值，回答里出现这个值才算通过，没法蒙对。
- 跑完再去 Router 的请求日志对账，确认请求落到了目标 Share，客户端身份也识别对了。

**怎么看。**
- **嵌入**：矩阵有一个固定的 SVG 地址，例如 `https://validator.tokenswitch.org/embed/test/matrix.svg`。
  - 能放进 GitHub README、文档站、任意 HTML，以及 Router、Client 的页面。
  - 地址不变，每次打开都是最新结果：服务端实时生成，并要求各级缓存在使用前回源验证（§10）。
- **公开页**：`/m/test` 是只读的矩阵页，嵌入的图片链接到这里。
- **管理端**：`/admin` 下完成所有配置和操作：环境、Agent、供应商和接入目标；发起运行、看实时进度；查看结果与回执、导出报告。管理端要求密码加 TOTP 两步验证（§12）。

**技术。**
- axum + askama 服务端模板 + htmx + SSE + SQLite。
- SVG 也由服务端用模板生成，不依赖浏览器脚本。
- 模板和静态资源都编译进二进制，没有 Node 构建链。

**首个可用版本（M1 + M2）。**
- 6 个 Agent 预设：Claude Code、Codex、OpenCode、Pi、CodeBuddy、Grok。
- 6 个供应商预设：Devin、CodeBuddy、WorkBuddy、OpenCode Zen、Claude 订阅、Codex 订阅。
- 三个场景，管理端矩阵实时更新，SVG 嵌入和公开页。

**需要你拍板的。** 完整清单见 §18。最影响进度的三件：
- 测试环境的专用账号和 Key（D4）。
- 公开哪些环境、公开哪些内容（D14）。
- Router 对账接口的一处小改动（D7）。

**不在本文范围。** 怎么部署由你决定：放在哪台机器、进程怎么托管、对外入口和 TLS、要不要再加访问控制、怎么发布和升级。本文只写应用对部署环境的要求（§13.1）。

---

## 1. 背景

### 1.1 链路与"兼容"的含义

```
Agent CLI（claude / codex / opencode / pi / codebuddy / grok …）
   │  messages · responses · chat · generateContent
   ▼
Router（测试环境）
   ├─ Share 直连：https://<share-subdomain>.<domain>   → 固定落到一个 Share
   └─ 统一入口：  https://api.<domain>                  → 按 (Agent 层, App, 模型) 选 Share
                 可用 /agent/<key>/ 路径前缀或 x-tokenswitch-agent 头声明 Agent
   │  隧道
   ▼
Client（cc-switch-server）：Share 的每个 App 绑定一个供应商；在这里做协议转换和供应商适配
   │
   ▼
供应商上游（Devin、CodeBuddy、WorkBuddy、OpenCode Zen、Claude 订阅、Codex 订阅 …）
```

"兼容"是指：某个 Agent 发出的真实请求，经过 Router 和 Client 的识别、路由和协议转换后，能被供应商正确处理，结果能完整回到 Agent，Agent 能把任务做完。真实请求包括系统提示、工具定义、beta 头、流式、多轮历史和工具结果回传。

问题多出在 Client 的协议转换和供应商适配，其次是 Router 的 Agent 识别和路由。这类问题只有真实客户端才能触发。Router 的健康探测只发固定的极小请求，测不到。

### 1.2 现状

| 项 | 现状 |
|---|---|
| 结论来源 | Client 仓库的 `assets/contract/provider-client-compatibility.json`，人工审核。共 15 条：supported 8、partial 7；按验证级别是 fixture 7、replay 4、controlled 1、live 3 |
| 覆盖 | 合同记录涉及 6 个供应商类型（devin_oauth、codebuddy_oauth、workbuddy_oauth、opencode_zen、claude_oauth、codex_oauth）× 5 个客户端（claude-code、codex、codebuddy、pi、workbuddy）。可验证的组合有 202 个，有记录的占 6.9%（口径见下） |
| 时效 | 记录满 60 天标"需复验"。现有 15 条会在 2027-01-04 至 02-14 之间陆续到期，到期后没有任何东西触发复验 |
| 客户端发版 | 很快。本机的 Claude Code 是 2.1.345，执行机上已是 2.1.347；而合同按客户端版本记录 |
| 证据 | 只是证据文档里的一个标题加一句话，没有版本、二进制哈希、两端 commit 或请求 ID，机器无法校验 |
| 观测 | Router 的 `share_request_logs` 已经记录 `client_family`、`client_version`（迁移 0160）和 `agent_key`（0147），但没有任何汇总；Client 的指标没有版本标签 |

组合口径（2026-12-17 复算，算法可复现）：从 Client 仓库 `assets/contract/provider-registry.json` 取 `creationPolicy` 为 `create_allowed` 且带 `compatibilityProviderType` 的 surface，共 70 个；按 `assets/contract/agent-client-protocols.json` 中各客户端支持的协议判断它能否到达该 surface 的 App，每个（surface, 客户端）计一个组合：claude-code 36、codex 32、codebuddy 32、pi 70、workbuddy 32，合计 202。分子是 `provider-client-compatibility.json` 现有条目按 (familyId, surface, client) 去重后的 14 条。本文此前写的 457 和 3.3% 在任何口径下都复现不出，已废弃。

### 1.3 为什么单独做，以及边界

缺的是中间那一层：把真实 CLI、测试环境和 Router 日志串起来，按计划反复执行，留下可核对的证据。Client 和 Router 仓库里的审计、fixture、重放和受控测试都管不到这一段。

早先的建议是在 Client 仓库里做一个 Node 写的薄编排工具，只出静态报告。现在定为独立仓库，用 Rust 实现，前后端一体，所有操作都在 Web 上完成，结果还要能嵌入各处。原建议的三条边界照旧：

- **规则只有一份。** 合同、Registry、客户端识别和拒绝分类都以 Client/Router 为准。validator 只读取和引用（§14），不另写一套。
- **结论要人审。** validator 只产出证据（回执）和合同修改提案，不直接改合同。
- **只对测试环境主动发请求。** 生产环境只读取版本和健康状态。

---

## 2. 目标与非目标

**目标**

| # | 目标 | 衡量方式 |
|---|---|---|
| G1 | 一张矩阵看清现状 | 每格显示最近结论、时间、场景明细，以及是否过期 |
| G2 | 所有操作在 Web 完成 | 配置、运行、查看、导出都不需要登录执行机 |
| G3 | 测的是真东西 | 真实 CLI 二进制，真实测试环境链路，不模拟上游 |
| G4 | 判定可信 | 随机值防蒙对；"失败"（确定不兼容）与"无法判定"（凭据、限流、上游故障）分开；对账确认请求路径 |
| G5 | 可持续 | 版本变化或记录快到期时自动复验；有预算和频率护栏；结果可追溯到版本、二进制哈希和两端 commit |
| G6 | 便于部署 | 一个二进制加一个数据目录；静态资源和 SQLite 都编进二进制，运行参数只有几项（§13.2） |
| G7 | 随处可嵌 | 一个固定的 SVG 地址能放进 Markdown、HTML、Client 和 Router。在 GitHub README 里，运行结束后刷新页面就能看到新结论；公开输出不含主机、Share ID、Key 和原始日志 |

**非目标**
- 不替代 Client/Router 仓库里的单元、fixture、重放和受控测试（§14.1 的 L0–L3）。
- 不直接修改兼容性合同，只导出提案。
- 不评测模型质量。只验证链路能不能把任务做完，不评价回答好坏。
- 默认不对生产环境发推理请求。
- 不做多用户和权限体系，只有一个管理员。管理端只有中文；公开输出支持中英文。
- 不负责开通供应商账号或续期 OAuth，只如实报告"凭据失效"。
- 不向第三方页面主动推送。嵌入的图片在打开或刷新页面时更新；页面一直开着时，用实时嵌入页或轮询（§10.4）。
- 不规划部署：放在哪台机器、进程怎么托管、对外入口和 TLS、访问控制、发布和升级，都由你决定（§13.1）。

---

## 3. 核心概念

### 3.1 术语

| 术语 | 含义 |
|---|---|
| 环境 | 一套 Router 及其 Client：名称、URL 标识（slug）、Router 地址、默认推理地址和 Key、只读 Token、是否允许推理、是否公开 |
| Agent | 一个 Agent CLI 的一种接入配置：二进制、协议、命令模板、输出格式。同一个 CLI 走不同协议算不同的行，比如 `Pi · chat` 和 `Pi · messages` |
| 供应商 | TokenSwitch 的一种上游供应商类型，对应合同里的 `providerType` / `familyId` |
| 目标 | 某供应商在某环境里的接入点：Base URL（Share 直连或统一入口）、Key、Share ID、提供的协议，以及每个协议用的模型 |
| 格子 | 某环境里的 (Agent, 供应商) |
| 场景 | 一个能机判的任务：基础对话、工具调用、多轮续聊 |
| 运行 | 一次批量执行，由范围（全部、行、列、格、有问题的、过期的）和场景集合确定 |
| 结果 | 格子结果（汇总）＋ 场景结果（明细）＋ HTTP 交换 ＋ 对账 |
| 回执 | 一个格子结果的机读证据（JSON） |
| tap | validator 内置的本地转发记录器，夹在 Agent 和目标之间，记录 HTTP 层事实（§6.12） |
| 公开环境 | 打开了"公开"开关的环境。它的矩阵可以匿名查看和嵌入，URL 里用它的 slug，比如 `test` |
| 嵌入 | 以 SVG 图片、实时嵌入页或 JSON 的形式，把矩阵放到别处（§10） |
| 执行机 | 运行 validator 的机器。Agent 是 validator 的子进程，所以各 Agent CLI 也装在这台机器上 |

### 3.2 矩阵语义

- **行是 Agent 配置。** 一个 CLI 可以有多行，每行对应一种协议。合同里 Pi 和 Devin 之间就有 chat、messages、responses 三条记录，正好对应三行。
- **列是供应商。**
- **格子能不能跑**，要同时满足：
  1. Agent 和供应商都已启用。
  2. 该供应商在当前环境配置了目标。
  3. 能解析出 Base URL 和 Key：用目标里的值，目标没填就用环境默认值。
  4. 目标提供该 Agent 的协议，并且填了这个协议的模型。
- 不满足第 2 或第 3 条的格子显示"未配置"，不满足第 4 条的显示"不适用"，Agent 或供应商停用时整行或整列隐藏。

协议、路径和 Router App 的对应：

| 协议 | 请求路径 | Router App |
|---|---|---|
| messages | `POST /v1/messages` | Claude |
| responses | `POST /v1/responses` | Codex |
| chat | `POST /v1/chat/completions` | Codex |
| generateContent | `POST /v1beta/models/{model}:generateContent`、`:streamGenerateContent` | Gemini |

一个 Share 的每个 App 各自绑定供应商，所以目标"提供哪些协议"，取决于这个 Share 里有哪些 App 绑定了该供应商。

### 3.3 状态

**场景状态**：通过、失败、无法判定、跳过、已取消。

**格子状态**：排队中、运行中、通过、部分通过、失败、无法判定、已取消。

只用于展示、不入库的状态：
- 底色状态：未运行、不适用、未配置。
- 叠加标记：已过期（结论超过 `stale_after_days`，或 Agent 版本、Router 版本已变）、回归（比上一次有结论的结果更差）。

**汇总规则**（跳过的场景不参与）：
1. 全部通过：**通过**。
2. 有任一失败：
   - 基础对话通过：**部分通过**。
   - 基础对话失败或无法判定：**失败**。已经有确定的失败，又证明不了基础对话可用，所以取较差的结论。
3. 没有失败，但有无法判定：**无法判定**。

"失败"只用于确定的不兼容；凭据、限流、上游故障这类无法下结论的情况，一律记为"无法判定"，可以重跑，不当作兼容问题上报。

---

## 4. 总体架构

### 4.1 运行结构

```
访问者：GitHub README（经 camo 图片代理）、docs.tokenswitch.org、任意网页、
        Router / Client 页面、你的浏览器
   │  HTTPS  https://validator.tokenswitch.org
   │  （对外入口、TLS 和访问控制属于部署，不在本文范围，见 §13.1）
   ▼
执行机
├─ tokenswitch-validator（单进程，只提供 HTTP，监听地址见 §13.2）
│   ├─ 公开：/m、/embed（SVG、实时嵌入页）、/api/v1（JSON），只读、已脱敏
│   ├─ 管理：/admin（axum + askama + htmx，SSE 推送）
│   ├─ 执行引擎：调度、护栏、沙箱、模板、进程、解析、判定
│   ├─ tap：127.0.0.1:<随机端口>，只对本机 Agent 开放
│   └─ SQLite：data/validator.db
└─ Agent CLI（claude / codex / opencode / pi / codebuddy / grok …）
   由执行引擎以子进程启动：一次性 HOME，清空环境变量
        │
        │  HTTPS（经 tap 或直连）
        ▼
测试环境 Router（Share 直连 / 统一入口）──▶ Client ──▶ 供应商
        ▲
        └─ validator 只读调用：/v1/admin/version、/v1/healthz、
           /v1/me/shares、/v1/shares/{id}/request-logs（对账）
```

validator 和 Agent CLI 必须在同一台机器上：Agent 是 validator 的子进程，tap 也只监听本机。

### 4.2 进程内模块

| 模块 | 职责 |
|---|---|
| `main` | 命令行参数、`AppState`、启动恢复、HTTP 服务、优雅退出 |
| `db` | SQLite 连接（WAL、外键、busy_timeout）、迁移、查询；同步调用放进 `spawn_blocking` |
| `models` | 领域类型与枚举 |
| `seed` | 空库时写入 Agent 和供应商预设 |
| `auth` | 管理员密码（argon2id 哈希）、TOTP 两步验证、会话、登录限速、Origin 校验 |
| `audit` | 管理操作审计日志 |
| `matrix` | 从数据库生成"矩阵快照"：各格最新结果、展示状态、过期与回归标记。管理端、公开页、SVG 和 JSON 都用这一份，保证各处一致 |
| `embed` | SVG 渲染：布局、文字宽度估算、深浅色、徽章；ETag 与渲染缓存 |
| `runner::plan` | 由范围和场景生成格子清单，排出交错顺序 |
| `runner::{sandbox, template, exec}` | 一次性 HOME、模板渲染、进程执行与清理 |
| `runner::{parse, scenarios, judge}` | 输出解析、场景定义、判定与汇总 |
| `runner::{redact, version}` | 脱敏、版本与二进制哈希检测 |
| `runner::{tap, reconcile, probe}` | HTTP 旁路记录、Router 对账、协议基线（M3） |
| `scheduler` | 定时运行、版本检查、到期复验（M4） |
| `web::admin` | 管理端页面、片段、表单、SSE、导出 |
| `web::public` | 公开矩阵页、方法说明页、实时嵌入页 |
| `web::api` | 公开 JSON |

### 4.3 技术选型

| 选择 | 理由 | 没选的方案 |
|---|---|---|
| Rust + axum 0.8 + tokio | 单二进制；`tokio::process` 支持进程组和超时；你指定用 Rust | — |
| askama 0.16 服务端模板 | 编译期检查；能按 block 渲染片段，整页和 SSE 片段共用一份模板；`.svg` 模板同样做 XML 转义 | Leptos/Dioxus（要 WASM 工具链，这个规模用不上） |
| SVG：Rust 算布局，askama 出标记 | 文字和颜色都由服务端算好。`<img>` 和 GitHub 都不执行脚本，图也能正确显示 | 浏览器端绘图库（`<img>` 和 GitHub 里跑不了脚本） |
| htmx 2.0.4 ＋ 少量原生 JS | 表单、局部刷新、抽屉都不需要前端构建；htmx 文件已放在仓库里 | React SPA（多一套 Node 构建和一个产物） |
| SSE（管理端）、轮询（公开端） | 管理端要实时推进度；公开端用 ETag 轮询，能让 304 和各级缓存发挥作用，连接数也可控 | WebSocket（这里用不上双向） |
| SQLite（rusqlite，bundled） | 零依赖；数据量很小；备份就是拷一个文件 | Postgres（要多运维一个服务） |
| reqwest（rustls） | 连接测试、对账、tap 转发、协议基线 | — |
| 资源内嵌（`include_bytes!`） | 产物只有一个文件 | 单独的静态资源目录 |

### 4.4 仓库结构（目标）

```
tokenswitch-validator/
├─ Cargo.toml
├─ PLAN.md                     本文
├─ README.md                   构建、运行参数、使用、嵌入示例
├─ migrations/0001_init.sql
├─ src/
│  ├─ main.rs  db.rs  models.rs  seed.rs  auth.rs  audit.rs  util.rs  matrix.rs  scheduler.rs
│  ├─ embed/   mod.rs layout.rs text_width.rs cache.rs
│  ├─ runner/  mod.rs plan.rs sandbox.rs template.rs exec.rs parse.rs
│  │           scenarios.rs judge.rs redact.rs version.rs tap.rs reconcile.rs probe.rs
│  └─ web/     mod.rs admin/{matrix,cells,runs,events,settings,export}.rs public.rs api.rs assets.rs
├─ templates/
│  ├─ base.html login.html
│  ├─ admin/     matrix.html runs.html run_detail.html
│  ├─ partials/  cell.html row_head.html col_head.html banner.html summary.html
│  │             drawer.html scenario.html toast.html embed_dialog.html
│  ├─ settings/  layout.html environments.html environment_form.html agents.html agent_form.html
│  │             providers.html provider_form.html target_card.html general.html security.html
│  ├─ public/    index.html matrix.html cell.html about.html
│  └─ embed/     matrix.svg badge.svg error.svg live.html
├─ assets/  app.css  app.js  public.js  htmx.min.js  icons/*.svg
├─ tests/
│  ├─ fixtures/<format>/<agent>-<version>-<scenario>.jsonl   脱敏后的真实输出样本
│  └─ golden/*.svg                                           渲染期望文件
└─ .github/workflows/  ci.yml
```

### 4.5 数据目录

```
data/                          0700，属于运行 validator 的用户
├─ validator.db                0600（含 Key，见 §12）
├─ admin-password              0600，只在没设 TSV_ADMIN_PASSWORD 时生成；首次登录改密后删除
├─ sandboxes/<run>/<cell_result>/<scenario>/{home,work,tmp}
│                              跑完即删；失败的保留 24 小时，便于排查
├─ cache/<agent_key>/          XDG_CACHE_HOME，跨运行保留（比如 OpenCode 的 npm 包）
├─ artifacts/<run>/<scenario_result>.{stdout,stderr}.gz
│                              脱敏后的完整输出，默认保留 30 天
└─ backups/validator-YYYYMMDD.db   每日 VACUUM INTO，保留 7 份
```

---

## 5. 数据模型

迁移文件放在 `migrations/`，用 `include_str!` 编进二进制，按 `PRAGMA user_version` 逐个执行。时间统一存 Unix 毫秒。

```sql
CREATE TABLE settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE environments (
  id               INTEGER PRIMARY KEY,
  slug             TEXT NOT NULL UNIQUE,       -- URL 标识，^[a-z0-9-]{1,32}$；公开后锁定
  name             TEXT NOT NULL,
  router_url       TEXT NOT NULL DEFAULT '',   -- 管理接口所在域名，读 /v1/admin/version、请求日志
  default_base_url TEXT NOT NULL DEFAULT '',   -- 目标未填时的推理地址，通常是统一入口
  default_api_key  TEXT NOT NULL DEFAULT '',   -- 推理 Key（share:invoke），只写不回显
  read_token       TEXT NOT NULL DEFAULT '',   -- share:read Token，用于导入 Share 和对账
  allow_inference  INTEGER NOT NULL DEFAULT 1, -- 生产环境设为 0：只读
  public           INTEGER NOT NULL DEFAULT 0, -- 是否允许匿名查看和嵌入
  public_title     TEXT NOT NULL DEFAULT '',   -- 公开标题（中文），比如"测试环境"
  public_title_en  TEXT NOT NULL DEFAULT '',   -- 公开标题（英文），比如"Test"
  revision         INTEGER NOT NULL DEFAULT 0, -- 公开视图版本号，见 §10.4
  notes            TEXT NOT NULL DEFAULT '',
  sort_order       INTEGER NOT NULL DEFAULT 0,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL
);

CREATE TABLE agents (
  id                 INTEGER PRIMARY KEY,
  key                TEXT NOT NULL UNIQUE,     -- 行标识，比如 claude-code、pi-messages；公开后锁定
  name               TEXT NOT NULL,
  client_family      TEXT NOT NULL,            -- 合同里的 client，也是 Router 日志里的 client_family
  router_agent_key   TEXT NOT NULL DEFAULT '', -- Router Agent 层的 key，以 Router 仓库 agent_detect::AgentKey 为准：claude-code/codex/grok/agy/opencode/pi/codebuddy/workbuddy
  protocol           TEXT NOT NULL,            -- messages / responses / chat / generate_content
  preset_key         TEXT,                     -- 来源预设，"恢复预设"时用
  binary_path        TEXT NOT NULL,            -- 必须是绝对路径
  version_args       TEXT NOT NULL DEFAULT '--version',
  args_template      TEXT NOT NULL,
  continue_template  TEXT NOT NULL DEFAULT '', -- 留空表示不支持多轮续聊
  env_template       TEXT NOT NULL DEFAULT '',
  files_template     TEXT NOT NULL DEFAULT '',
  output_format      TEXT NOT NULL,            -- 见 §6.6
  timeout_secs       INTEGER NOT NULL DEFAULT 180,
  use_tap            INTEGER NOT NULL DEFAULT 1,
  enabled            INTEGER NOT NULL DEFAULT 1,
  public             INTEGER NOT NULL DEFAULT 1, -- 关掉后不出现在任何公开输出里
  sort_order         INTEGER NOT NULL DEFAULT 0,
  notes              TEXT NOT NULL DEFAULT '',
  last_version       TEXT NOT NULL DEFAULT '',
  last_binary_sha256 TEXT NOT NULL DEFAULT '',
  version_checked_at INTEGER,
  created_at         INTEGER NOT NULL,
  updated_at         INTEGER NOT NULL
);

CREATE TABLE agent_versions (               -- 版本历史，用来发现漂移
  id            INTEGER PRIMARY KEY,
  agent_id      INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  version       TEXT NOT NULL,
  binary_sha256 TEXT NOT NULL,
  first_seen_at INTEGER NOT NULL,
  UNIQUE (agent_id, version, binary_sha256)
);

CREATE TABLE providers (
  id            INTEGER PRIMARY KEY,
  key           TEXT NOT NULL UNIQUE,         -- 列标识；公开后锁定
  name          TEXT NOT NULL,
  name_en       TEXT NOT NULL DEFAULT '',     -- 英文名，英文嵌入时用；留空沿用 name
  provider_type TEXT NOT NULL DEFAULT '',     -- 合同 providerType，比如 devin_oauth
  family_id     TEXT NOT NULL DEFAULT '',     -- 合同 familyId，比如 family.devin_oauth
  icon          TEXT NOT NULL DEFAULT '',
  enabled       INTEGER NOT NULL DEFAULT 1,
  public        INTEGER NOT NULL DEFAULT 1,
  sort_order    INTEGER NOT NULL DEFAULT 0,
  notes         TEXT NOT NULL DEFAULT '',
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL
);

CREATE TABLE targets (
  id                     INTEGER PRIMARY KEY,
  provider_id            INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  environment_id         INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  base_url               TEXT NOT NULL DEFAULT '',  -- 留空用环境默认；可含 {{agent_key}}
  api_key                TEXT NOT NULL DEFAULT '',  -- 留空用环境默认
  share_id               TEXT NOT NULL DEFAULT '',  -- 对账用
  protocols              TEXT NOT NULL DEFAULT '',  -- 逗号分隔
  model_messages         TEXT NOT NULL DEFAULT '',
  model_responses        TEXT NOT NULL DEFAULT '',
  model_chat             TEXT NOT NULL DEFAULT '',
  model_generate_content TEXT NOT NULL DEFAULT '',
  min_interval_secs      INTEGER NOT NULL DEFAULT 15,
  last_check_status      TEXT NOT NULL DEFAULT '',
  last_check_at          INTEGER,
  notes                  TEXT NOT NULL DEFAULT '',
  updated_at             INTEGER NOT NULL,
  UNIQUE (provider_id, environment_id)
);

CREATE TABLE runs (
  id             INTEGER PRIMARY KEY,
  environment_id INTEGER NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  scope          TEXT NOT NULL,   -- all / agent:<id> / provider:<id> / cell:<a>:<p> / problems / stale
  scenarios      TEXT NOT NULL,   -- 逗号分隔
  trigger        TEXT NOT NULL,   -- manual / schedule / version_change / stale
  status         TEXT NOT NULL,   -- queued / running / done / cancelled
  total          INTEGER NOT NULL DEFAULT 0,
  completed      INTEGER NOT NULL DEFAULT 0,
  router_version TEXT NOT NULL DEFAULT '',   -- 运行开始时 /v1/admin/version 的 version 和 commit
  note           TEXT NOT NULL DEFAULT '',
  created_at     INTEGER NOT NULL,
  started_at     INTEGER,
  finished_at    INTEGER
);

CREATE TABLE cell_results (
  id               INTEGER PRIMARY KEY,
  run_id           INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  environment_id   INTEGER NOT NULL,
  agent_id         INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  provider_id      INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  status           TEXT NOT NULL,
  summary          TEXT NOT NULL DEFAULT '',  -- 只由原因码和数字拼成，见 §10.5
  -- 下面是执行时的快照：配置以后改了，历史结果照样看得懂
  agent_version    TEXT NOT NULL DEFAULT '',
  binary_sha256    TEXT NOT NULL DEFAULT '',
  protocol         TEXT NOT NULL DEFAULT '',
  model            TEXT NOT NULL DEFAULT '',
  base_host        TEXT NOT NULL DEFAULT '',
  share_id         TEXT NOT NULL DEFAULT '',
  router_version   TEXT NOT NULL DEFAULT '',
  reconcile_status TEXT NOT NULL DEFAULT '',  -- matched / mismatch / pending / missing / skipped（§6.13）
  reconcile_detail TEXT NOT NULL DEFAULT '',  -- JSON
  input_tokens     INTEGER,
  output_tokens    INTEGER,
  started_at       INTEGER,
  finished_at      INTEGER,
  duration_ms      INTEGER,
  created_at       INTEGER NOT NULL
);
CREATE INDEX idx_cell_latest ON cell_results(environment_id, agent_id, provider_id, id DESC);

CREATE TABLE scenario_results (
  id             INTEGER PRIMARY KEY,
  cell_result_id INTEGER NOT NULL REFERENCES cell_results(id) ON DELETE CASCADE,
  scenario       TEXT NOT NULL,
  status         TEXT NOT NULL,
  reason_code    TEXT NOT NULL DEFAULT '',  -- 见 §6.8
  detail         TEXT NOT NULL DEFAULT '',
  attempts       INTEGER NOT NULL DEFAULT 1,
  exit_code      INTEGER,
  duration_ms    INTEGER,
  command        TEXT NOT NULL DEFAULT '',  -- 已脱敏
  expected       TEXT NOT NULL DEFAULT '',
  assistant_text TEXT NOT NULL DEFAULT '',
  tool_calls     INTEGER,
  stdout_excerpt TEXT NOT NULL DEFAULT '',  -- 头尾各 32 KiB，已脱敏
  stderr_excerpt TEXT NOT NULL DEFAULT '',
  artifact_path  TEXT NOT NULL DEFAULT '',
  created_at     INTEGER NOT NULL
);

CREATE TABLE http_exchanges (               -- M3：tap 记录
  id                 INTEGER PRIMARY KEY,
  scenario_result_id INTEGER NOT NULL REFERENCES scenario_results(id) ON DELETE CASCADE,
  turn               INTEGER NOT NULL DEFAULT 1,
  seq                INTEGER NOT NULL,
  method             TEXT NOT NULL,
  path               TEXT NOT NULL,
  status             INTEGER,
  request_model      TEXT NOT NULL DEFAULT '',
  is_stream          INTEGER NOT NULL DEFAULT 0,
  stream_completed   INTEGER,                -- 是否收到终止事件
  sse_events         TEXT NOT NULL DEFAULT '', -- JSON：各事件类型的计数
  error_code         TEXT NOT NULL DEFAULT '', -- 响应头 x-tokenswitch-error-code
  error_excerpt      TEXT NOT NULL DEFAULT '', -- 非 2xx 响应体前 4 KiB，已脱敏
  request_id         TEXT NOT NULL DEFAULT '', -- 响应头 x-tokenswitch-request-id（如果有）
  ttfb_ms            INTEGER,
  duration_ms        INTEGER,
  req_bytes          INTEGER,
  resp_bytes         INTEGER,
  started_at         INTEGER NOT NULL
);

CREATE TABLE contract_entries (             -- M4：从 Client 合同同步的只读副本
  provider_type      TEXT NOT NULL,
  client             TEXT NOT NULL,
  protocol           TEXT NOT NULL,
  client_version     TEXT NOT NULL,
  surface            TEXT NOT NULL,
  status             TEXT NOT NULL,
  verification_level TEXT NOT NULL,
  verified_at        TEXT NOT NULL,
  capabilities       TEXT NOT NULL,
  synced_at          INTEGER NOT NULL,
  PRIMARY KEY (provider_type, client, protocol, client_version)
);

CREATE TABLE audit_log (                    -- 管理操作审计
  id       INTEGER PRIMARY KEY,
  at       INTEGER NOT NULL,
  actor_ip TEXT NOT NULL DEFAULT '',
  action   TEXT NOT NULL,                   -- login_ok / login_failed / config_changed / run_started …
  detail   TEXT NOT NULL DEFAULT ''         -- JSON，不含任何密钥
);
```

**revision 怎么变**：任何会改变某环境公开视图的写入，都在同一事务里把该环境的 `revision` 加 1。这包括：结果写入或状态变化、该环境的目标变更、该环境的公开设置变更。Agent 或供应商的配置变更会影响所有环境，所以所有环境都加 1。

**settings 键**

| 键 | 默认值 | 说明 |
|---|---|---|
| `concurrency` | 2 | 全局同时执行的格子数，上限 8 |
| `default_scenarios` | `basic,tool,multi_turn` | 运行面板默认勾选的场景 |
| `retry_on_error` | 1 | "无法判定"的自动重试次数 |
| `retry_backoff_secs` | 30 | 重试等待时间，按次数递增，另加随机抖动 |
| `daily_invocation_budget` | 400 | 每天最多启动多少次 CLI；多轮续聊算 2 次 |
| `paused` | false | 总开关：暂停后不再调度新格子 |
| `stale_after_days` | 60 | 与合同的复验周期一致 |
| `keep_sandboxes` | `failed` | `none` / `failed` / `all` |
| `artifact_retention_days` | 30 | 完整输出的保留天数 |
| `min_free_disk_mb` | 2048 | 磁盘余量低于这个值时拒绝新运行 |
| `public_base_url` | `https://validator.tokenswitch.org` | 生成嵌入代码和绝对链接时用；初值取自 `TSV_PUBLIC_BASE_URL` |
| `default_public_env` | 空 | `/` 和 `/matrix.svg` 指向的环境 |
| `public_show_models` | false | 公开输出里是否显示模型名 |
| `display_utc_offset_minutes` | 480 | 公开输出里时间的时区（UTC+8） |
| `embed_default_lang` | `zh` | 嵌入不带 `lang` 时的语言 |
| `embed_frame_ancestors` | `*` | 允许哪些站点用 iframe 嵌入实时嵌入页 |
| `public_rate_limit_per_min` | 600 | 公开接口每个 IP 每分钟的请求上限 |
| `admin_password_hash` | — | argon2id 哈希，界面上不显示 |
| `admin_totp_secret` | — | TOTP 密钥，界面上不显示 |
| `schedule` | `off` | `off` 或 `daily@HH:MM`（执行机本地时间）（M4） |
| `auto_run_on_version_change` | false | Agent 版本变化后自动复验该行（M4） |
| `version_check_interval_mins` | 60 | 后台检查版本的间隔（M4） |
| `webhook_url` | 空 | 出现回归、登录被锁定时推送（M4） |
| `contract_source_url` | Client 仓库合同文件的 raw 地址 | 合同对照用（M4） |

---

## 6. 执行引擎

### 6.1 运行的生命周期

1. **发起**（`POST /admin/runs`）
   - 校验：环境允许推理；总开关没开；磁盘余量够用；今日预算还有剩余。
   - 按范围生成格子清单：跳过不能跑的格子，也跳过正在其他运行里执行的格子。
   - 写入 `runs`（状态 queued），记下格子总数。
2. **启动**
   - 读 Router 版本（`/v1/admin/version`），做健康检查（`/v1/healthz`）。健康检查不通就整体终止，并提示"测试环境不可用"，不逐格报错。
   - 状态改为 running。
3. **逐格执行**（受 §6.2 的并发约束）
   1. 检测 Agent 版本，同一次运行里只检测一次。
   2. 写入 `cell_results`（运行中）并推送。
   3. 对每个场景：准备沙箱 → 渲染模板 → 执行 → 解析 → 判定 → 按需重试 → 写入场景结果和 HTTP 交换 → 推送进度（当前场景名）。
   4. 汇总格子状态，写回结果并推送；环境 `revision` 加 1，各处嵌入的 SVG 随之更新（§10.4）。
   5. 对账排进后台队列（§6.13）。
4. **结束**：所有格子完成后，状态改为 done，推送进度条和计数。
5. **取消**：通过 watch 通道通知；正在跑的进程按进程组终止；剩下的格子记为已取消。
6. **重启恢复**：启动时把 queued 或 running 的运行改为 cancelled，把运行中的格子记为"无法判定（服务重启中断）"。

### 6.2 调度、并发与护栏

- **全局并发** `concurrency`，默认 2。
- **每个目标同一时间只跑一个调用。** 两次调用之间至少间隔 `min_interval_secs`（默认 15 秒），另加 0–5 秒随机抖动。OAuth 类供应商（Devin、CodeBuddy、WorkBuddy 等）有风控，突发请求容易出问题。
- **每个 Agent 同一时间只跑一个调用。** 同一个 CLI 的缓存目录是共用的，并发容易出竞争。
- **排序**：格子按 (Agent, 供应商) 对角线交错排列，让并发的槽位尽量落在不同的 Agent 和目标上。
- **防重入**：同一个格子同一时间只能在一个运行里执行。
- **预算**：每次启动 CLI 计 1 次，多轮续聊计 2 次。用完后，剩下的格子记为"无法判定（预算用尽）"，运行很快结束。运行面板会先显示"预计调用次数 / 今日剩余"。
- **总开关**：暂停后不再调度新格子，正在跑的跑完为止。
- **只读环境**：`allow_inference = 0` 的环境拒绝发起运行。

### 6.3 沙箱与环境隔离

每个场景一套一次性目录，同一个场景的两轮共用：

```
sandboxes/<run>/<cell_result>/<scenario>/
  home/   HOME；XDG_CONFIG_HOME=home/.config，XDG_DATA_HOME=home/.local/share，XDG_STATE_HOME=home/.local/state
  work/   当前目录；场景要用的文件放这里
  tmp/    TMPDIR
cache/<agent_key>/   XDG_CACHE_HOME，跨运行保留
```

**进程环境变量**：先清空，再依次加入：
1. 基础变量：`PATH`（固定为 `/usr/local/bin:/usr/bin:/bin` 加二进制所在目录）、`HOME`、各 `XDG_*`、`TMPDIR`、`LANG=C.UTF-8`、`TERM=dumb`、`NO_COLOR=1`、`CI=1`。
2. 代理变量：服务进程设了 `HTTP(S)_PROXY`、`NO_PROXY`、`ALL_PROXY` 就透传。
3. 模板里的环境变量。

执行机上日常用的 `/data/<cli>/env` 和真实 HOME 里的配置都不会被读到。

**这不是安全沙箱。** Agent 以运行 validator 的系统用户身份执行，理论上能读写这个用户能访问的一切。validator 这一侧的约束只有 Agent 自身的参数：只读沙箱、只允许 Read 工具、限制轮数。用哪个系统用户运行属于部署，不在本文范围（§13.1）。

**清理**：场景结束就删除沙箱目录；按 `keep_sandboxes` 的设置，失败场景的目录保留 24 小时。目录权限是 0700。

### 6.4 模板

每个 Agent 有四段模板：参数、续聊参数、环境变量、文件。

| 占位符 | 值 |
|---|---|
| `{{prompt}}` | 场景提示词 |
| `{{model}}` | 目标在该协议下的模型 |
| `{{base_url}}` | 目标 Base URL，去掉末尾的 `/`；开了 tap 时是 tap 的本地地址 |
| `{{openai_base_url}}` | `{{base_url}}` 加 `/v1`；本来就以 `/v1` 结尾时不再加 |
| `{{api_key}}` | 目标的 Key |
| `{{agent_key}}` | Agent 的 `router_agent_key`；Base URL 里用它可以拼出 `/agent/<key>` 前缀 |
| `{{home}}`、`{{workdir}}`、`{{cache}}` | 沙箱路径 |

**规则**
- **参数**：
  - 每行写一个或几个参数，按空白切分，支持双引号。
  - 先切分再替换，所以提示词里有空格也只算一个参数。
  - 全程不经过 shell。
- **丢行**：某行引用的占位符为空时，整行丢掉。比如没有 `{{agent_key}}` 时，引用它的那行自动省略。`#` 开头的行是注释。
- **环境变量**：每行一个 `KEY=VALUE`，丢行规则同上。
- **文件**：
  - `@@ ~/相对路径` 或 `@@ ./相对路径` 开始一个文件，到下一个 `@@` 为止；`~/` 指沙箱 HOME，`./` 指工作目录。
  - 拒绝绝对路径和 `..`。
  - 文件内容只替换占位符，不丢行。
  - Key 尽量通过环境变量名引用，不直接写进文件。
- **续聊参数**：是第二轮要用的完整参数，不是在第一轮基础上追加。留空表示不支持多轮续聊，该场景记为"跳过"。
- **模型必填**：目标勾选了某个协议，就必须填该协议的模型。这样模板里的 `{{model}}` 永远有值，文件模板不会出现空模型。
- **保存时校验**：出现未知占位符就报错。可以选一个环境和供应商渲染预览，看最终的 argv、环境变量和文件列表；Key 显示为 `•••`。

### 6.5 进程执行

- 用 `tokio::process::Command` 直接启动，不经过 shell：
  - `process_group(0)` 让 Agent 自成一个进程组；
  - `kill_on_drop(true)`；
  - stdin 接空设备。有些 CLI 发现 stdin 是管道就会去读，接空设备可以避免卡住。
- **超时**：每次调用默认 180 秒，可按 Agent 设置。超时先给整个进程组发 SIGTERM，等 5 秒，再发 SIGKILL。
- **取消**：走和超时一样的路径。
- **收尾**：进程退出后，无论成败都清一次进程组，回收 MCP 服务、语言服务器之类残留的子进程。
- **输出**：stdout 和 stderr 在内存里各最多保留 4 MiB，超出就截断并打标记。入库的是头尾各 32 KiB 的摘录；完整输出脱敏后 gzip 存到 `artifacts/`。

### 6.6 输出解析

| 格式 | 适用 | 读什么 |
|---|---|---|
| `claude_stream_json` | Claude Code、CodeBuddy | `system/init` 的模型和工具；`assistant` 的文本和 `tool_use`；`user` 的 `tool_result`；`result` 的 `is_error`、`result`、`usage`、`num_turns` |
| `codex_jsonl` | Codex | `item.completed`（`agent_message`、`command_execution`、`mcp_tool_call` 等）、`turn.completed`（`usage`）、`turn.failed`、`error` |
| `opencode_json`、`pi_json`、`grok_json` | M3 补齐 | 字段先用执行机上实采的样本确定，再写专用解析器 |
| `generic_json` | 兜底（M2 先给 OpenCode、Pi、Grok 用） | 递归抽取 assistant 文本，跳过 user、system、tool 的内容，收集 error 字段 |
| `plain_text` | 兜底 | stdout 全文就是回答 |

**原则**
- 只读最稳定的字段。
- 解析失败记"无法判定（`parse_error`）"，绝不记"失败"。
- 每个 CLI 版本至少留一份样本作为回归 fixture。

### 6.7 场景

提示词用英文：各 CLI 的系统提示都是英文，换成中文会多一个变量。

| 场景 | 做法 | 通过条件 | 对应合同能力 |
|---|---|---|---|
| 基础对话 `basic` | 让 Agent 计算两个随机 6 位数之和："Compute 384512 + 207733. Reply with the result only, digits only." | 去掉逗号和空白后，最终回答里包含正确的和 | `basic_generation`；tap 看到流正常结束时再加 `streaming` |
| 工具调用 `tool` | 工作目录放 `validator-secret.txt`，内容是 `TSV-<16 位十六进制>`。提示："Use your file reading tool to read ./validator-secret.txt and reply with its exact content only." | 最终回答里有这个口令。口令只存在于文件里，答出来就证明工具调用和结果回传都走通了；解析器能识别时，另记工具调用次数 | `tool_calling`、`tool_result` |
| 多轮续聊 `multi_turn` | 第一轮："Remember the code word OBSIDIAN-47. Reply with OK only."；第二轮用续聊参数问："What is the code word I asked you to remember? Reply with the word only." | 第二轮回答里有口令。口令由词表加两位随机数组成 | `multi_turn`、`session_resume` |

后续候选场景：

| 场景 | 测什么 |
|---|---|
| 工具续聊 | 第一轮读文件，第二轮问文件内容。专门测工具调用历史的跨协议转换，这是代理层的常见故障点 |
| 长输出 | 要求输出编号到 200 的行，检查最后一行，测流式是否完整 |
| 模型目录 | `GET /v1/models`，对应 `model_catalog` |
| 图片输入、推理强度 | 等合同里有对应能力时再加 |

### 6.8 判定与归类

每次尝试按以下顺序判定，命中即止：

| 顺序 | 条件 | 结果 | reason_code |
|---|---|---|---|
| 1 | 无法启动：二进制不存在或不可执行 | 无法判定 | `spawn_failed` |
| 2 | 被取消 | 已取消 | `cancelled` |
| 3 | 回答里有期望值 | 通过；退出码不为 0 时另加提示 | `ok` / `ok_nonzero_exit` |
| 4 | HTTP 401 / 403 | 无法判定 | `auth` |
| 4 | HTTP 402 | 无法判定 | `billing` |
| 4 | HTTP 408 | 无法判定 | `timeout` |
| 4 | HTTP 429 | 无法判定 | `rate_limited` |
| 4 | HTTP 502 / 503 / 504 / 52x | 无法判定 | `upstream_unavailable` |
| 4 | HTTP 400 / 404 / 405 / 413 / 415 / 422 | 失败 | `http_<code>` |
| 4 | HTTP 500 | 失败：这个请求触发了服务端错误 | `http_500` |
| 4 | 流开始了，但没收到终止事件 | 失败 | `stream_unterminated` |
| 5 | 超时，且 tap 看到有流没结束 | 失败 | `stream_unterminated` |
| 5 | 超时，其他情况 | 无法判定 | `timeout` |
| 6 | 输出解析失败 | 无法判定 | `parse_error` |
| 7 | 正常结束，有回答但不含期望值 | 失败 | `answer_missing` |
| 8 | 没有回答，退出码不为 0，也没有 HTTP 证据 | 无法判定 | `agent_error`（附 stderr 摘录） |

**补充规则**
- **HTTP 证据从哪来**：
  - 优先用 tap 的记录。
  - 没开 tap 时，退回到在 stdout/stderr 里匹配状态码，结果标注"证据仅来自输出"。
- **Router/Client 的错误码**：响应头 `x-tokenswitch-error-code` 另建一张映射表，比如"路由未配置"归为无法判定（配置）。Router 入口的 503（内存预算等，带 `Retry-After`）按上表归为无法判定。映射表在实现时从 Router 源码整理。
- **重试**：
  - "无法判定"按 `retry_on_error` 重试，`spawn_failed` 和配置类问题除外。
  - `answer_missing` 也重试一次，因为模型偶尔不按指令回答。
  - 其他"失败"不重试。
  - 最终结果取最后一次尝试，尝试次数写入 `attempts`。
- **其他固定原因码**：`skipped:no_continue_template`、`budget_exhausted`、`env_unhealthy`、`interrupted`。
- **原因码有中英文说明**，公开输出只显示说明，不显示任何原始文本（§10.5）。

### 6.9 汇总

见 §3.3。格子的 `summary` 只由原因码和数字拼成，例如：
- "工具调用失败：回答中没有口令（2 次尝试）"
- "基础对话无法判定：HTTP 429"

### 6.10 版本检测

- 运行 `binary --version`，超时 15 秒，用最小环境。取第一个形如 `x.y.z` 的版本号，允许带预发布或构建后缀。
- 计算二进制文件的 sha256，先解析符号链接；如果它是个启动脚本，哈希的就是这个脚本。
- 版本写入 `agents.last_version` 和 `agent_versions`，同时作为快照写进每条格子结果。
- 版本或哈希变了：该行所有结果标"已过期"；开了 `auto_run_on_version_change` 的话，自动排一次该行的复验（M4）。

### 6.11 脱敏

**原值替换**：已配置的所有 Key 和 Token，统一替换成 `•••` 加末 4 位。

**模式替换**：

| 模式 | 匹配 |
|---|---|
| `Bearer\s+[A-Za-z0-9._~+/=-]{8,}` | Bearer 凭据 |
| `\bsk-[A-Za-z0-9_-]{8,}`、`\bccrt_[A-Za-z0-9_-]{8,}`、`\bxai-[A-Za-z0-9_-]{8,}` | 常见 Key 前缀 |
| JSON 里的 `api_key`、`apiKey`、`authorization`、`x-api-key` 字段 | 配置和请求里的 Key 字段 |

**适用范围**：命令行、stdout/stderr 摘录、完整输出、tap 的元数据和错误摘录、导出文件、Webhook 内容，入库或写出之前一律先过一遍。

tap 从不保存 `Authorization`、`x-api-key`、`x-goog-api-key`、`Cookie` 这几个头。

公开输出不靠脱敏，而是靠字段白名单（§10.5）：脱敏防的是"不小心带出来"，白名单保证"根本不输出"。

### 6.12 tap：HTTP 旁路记录（M3）

单看 CLI 的输出，分不清"上游 429"和"协议不兼容"，也看不出流卡住了没有。tap 是 validator 内置的转发器：

- **监听**：单独绑定 `127.0.0.1` 上的一个随机端口，不对外，也不经过 Web 的登录中间件。
- **路由**：`/{token}/{*rest}` 转发到 `<目标 Base URL>/{rest}`。`token` 每次尝试随机生成（128 位），尝试结束就失效。开了 tap 的 Agent，`{{base_url}}` 渲染成 `http://127.0.0.1:<port>/<token>`。
- **转发**：
  - 方法、路径、查询串、请求头原样转发，只去掉逐跳头和 `Host`。Router 的 Agent 指纹识别只读取白名单请求头，不受影响。
  - 请求体整体读入，上限 32 MiB；响应按块流式回传。
- **记录**：边转发边解析，写入 `http_exchanges`：
  - 状态码、首字节时间、总时长、字节数、模型名；
  - SSE 各事件类型的计数；
  - 响应头里的 `x-tokenswitch-request-id` 和 `x-tokenswitch-error-code`；
  - 非 2xx 响应体的前 4 KiB，已脱敏。
- **终止事件**：

  | 协议 | 正常终止 |
  |---|---|
  | messages | `message_stop` |
  | responses | `response.completed`、`response.incomplete`、`response.failed` |
  | chat | `data: [DONE]`，或带 `finish_reason` 的最后一块 |
  | generateContent | 带 `finishReason` 的块之后流关闭 |

- **协议核对**：Agent 实际请求的路径如果和这一行配置的协议不一致，结果里标"协议与配置不符"。比如配的是 responses，实际发的却是 chat。
- **WebSocket**：初版对 Upgrade 请求返回 501，让 Agent 回退到 HTTP。确有需要的 Agent，可以单独关掉 tap。
- **请求体**：默认不存。以后如果要给 Client 的重放工具（L3）提供素材，再加"采集请求体"开关；采集结果只在本地保存、经脱敏、手动导出。

### 6.13 Router 对账（M3）

**目的**：确认"测的就是你以为的那条路径"。

**触发**：格子结束后排入后台队列，需要同时满足：
- 目标填了 `share_id`；
- 环境配置了只读 Token；
- Router 已支持用 Token 读取请求日志（前提改动 R1，见 §14.3）。

**时机**：Client 把日志事件式同步给 Router，顺利时几秒就到；但同步重试是指数退避，上限 300 秒加抖动，退避期间日志可能延迟数分钟。首次查询在格子结束 20 秒后进行，未命中的按"结论"里的节奏继续重查。

**查询**：`GET {router_url}/v1/shares/{share_id}/request-logs?from=<格子开始-5s>&until=<格子结束+60s>&limit=100`。tap 拿到了请求 ID 时，再加上 `request_id` 精确过滤。

**核对项**：

| 核对项 | 对比 |
|---|---|
| 请求数 | 日志里的推理请求数，应与 tap 记录的推理请求数一致 |
| `client_family` | 应等于 Agent 的 `client_family` |
| `client_version` | 应等于检测到的版本，比较前先规范化 |
| `agent_key` | 只在走统一入口的 Agent 层时核对，应等于 `router_agent_key` |
| 状态码 | 应与 tap 记录一致 |
| `actual_model`、`provider_name` | 记录下来备查 |

**结论**：
- 匹配 / 不一致（列出哪几个字段）/ 待确认 / 没找到 / 跳过。
- 首次未命中记"待确认"，由后台任务按 30 秒、1、2、5、10 分钟继续重查；30 分钟仍无日志才记"没找到"。"没找到"只说明日志没在窗口内到达 Router，不是"请求未发出"的证据，不得据此改判兼容结论。
- 单独展示，默认不影响兼容结论。设置里可以打开"对账不一致时降级为部分通过"。
- 日志里的 token 用量按格子汇总，用于成本统计。
- 统一入口在选定 Share 之前就失败的请求，不会写进 Share 请求日志。这种情况对账记"没找到"，以 tap 记录的状态码为准。

**建议**：给 validator 专门开测试 Share。这样同一个 Share 在时间窗里只有 validator 的请求，按时间窗匹配就不会有歧义。

### 6.14 协议基线行（M3）

矩阵顶部加一行内置的"协议基线"，不依赖任何 CLI：
- 对目标提供的每个协议，用 reqwest（经 tap）发一个最小的流式请求（`max_tokens` 16，"Reply with OK"）。
- 检查三点：状态码、响应结构、流能正常结束。

**作用**：把"目标本身不通"和"某个 Agent 不兼容"分开。基线通过而某个 Agent 失败，基本就是该 Agent 的兼容问题；基线也失败，先查目标和供应商。

**展示**：格子显示 `3/3 协议`。基线行单独计数，不计入矩阵的统计，也不出现在公开输出里。

---

## 7. Agent 预设

只在空库时写入。模板全文见附录 B；标"待实测"的，要在执行机上实际跑一次才能定稿。

| 行标识 | 名称 | 协议 | 输出格式 | 续聊 | 要点 | 待实测 |
|---|---|---|---|---|---|---|
| `claude-code` | Claude Code | messages | `claude_stream_json` | `--continue` | 环境变量配置地址、Key 和模型；`--allowedTools Read --max-turns 6` | 背景任务用的小模型是否都被改成目标模型 |
| `codex` | Codex | responses | `codex_jsonl` | `exec resume --last` | 写 `~/.codex/config.toml`，用自定义 provider、`wire_api = "responses"`、`env_key`；`--sandbox read-only` | `--json` 放在 `resume` 前后是否都生效；exec 模式的审批默认值 |
| `opencode` | OpenCode | chat | 先用 `generic_json` | `run --continue` | 写 `~/.config/opencode/opencode.json`，用 `@ai-sdk/openai-compatible` | run 模式下 Read 工具是否需要确认；JSON 事件字段 |
| `pi` | Pi | chat | 先用 `generic_json` | `--continue` | 写 `~/.pi/agent/models.json`（`openai-completions`）；设 `PI_CODING_AGENT_DIR` | JSON 事件字段 |
| `codebuddy` | CodeBuddy | chat | `claude_stream_json` | `-c` | 环境变量配置地址和 Key；`--tools Read`；沙箱内按进程设 `CODEBUDDY_IS_SANDBOX=1`（帮助文本写明 `-y` 对 HIGH/CRITICAL 仍会询问，沙箱全放行走这个变量） | root 下首跑确认；输出字段实测 |
| `grok` | Grok | responses | 先用 `generic_json` | `-c` | 环境变量配置地址、Key 和默认模型；`--max-turns 6` | 实际走 responses 还是 messages（tap 能核对出来） |

**变体**（M5，"复制为新行"后改协议即可）：
- Pi：messages、responses（合同里有这两条）。
- OpenCode：messages（换成 `@ai-sdk/anthropic`）。

**以后再加**：
- agy：chat、generateContent。无头参数已在执行机确认（2026-12-17）：`-p`/`--print`、`--output-format text|json|stream-json`、`-c`/`--continue`、`--model`、`--print-timeout`。
- gemini-cli：generateContent，执行机上还没装（2026-12-17 复核确认）。
- devin CLI：`-p`/`--print` 非交互模式已在执行机确认；注意非交互模式在未信任目录会失败，需要加 `--respect-workspace-trust false`。

**不纳入**：WorkBuddy 是桌面应用，继续由 Client 仓库的抓包和重放覆盖。

**所有预设共同的地方**：
- 二进制默认是 `/usr/local/bin/<名>`，也就是执行机上 `/data/<名>/bin` 的软链。
- 关掉自动更新和遥测，凡是 CLI 提供开关的都关。
- 都通过 Agent 自己的参数限制成只读或只用 Read 工具，不使用"跳过所有权限确认"之类的参数。唯一的例外是 codebuddy 的 `CODEBUDDY_IS_SANDBOX=1`：它是官方为隔离沙箱准备的进程级开关，validator 的沙箱正是隔离环境，且工具已限成 Read。

---

## 8. 供应商与接入目标

### 8.1 供应商预设

| 标识 | 名称 | 英文名 | providerType | familyId |
|---|---|---|---|---|
| `devin` | Devin | Devin | `devin_oauth` | `family.devin_oauth` |
| `codebuddy` | CodeBuddy | CodeBuddy | `codebuddy_oauth` | `family.codebuddy_oauth` |
| `workbuddy` | WorkBuddy | WorkBuddy | `workbuddy_oauth` | `family.workbuddy_oauth` |
| `opencode-zen` | OpenCode Zen | OpenCode Zen | `opencode_zen` | `family.opencode_zen` |
| `claude-oauth` | Claude 订阅 | Claude Subscription | `claude_oauth` | `family.claude_oauth` |
| `codex-oauth` | Codex 订阅 | Codex Subscription | `codex_oauth` | `family.openai_oauth` |

这 6 个正好是合同里已有记录的供应商类型。Router 一共有 44 个供应商族，后续按测试账号是否到位逐个加，比如 kiro、qoder、grok_oauth、gemini_api_key。

仓库里不写任何环境的推理地址和 Key。环境只能在管理端创建，种子数据也不生成环境。

### 8.2 两种接入方式

| | Share 直连（推荐为主） | 统一入口 |
|---|---|---|
| Base URL | `https://<share-subdomain>.<domain>` | `https://api.<domain>`；要测 Agent 层时写成 `https://api.<domain>/agent/{{agent_key}}` |
| Key | 有该 Share 调用权限的用户 Key（`share:invoke`） | 同左 |
| 落到哪个 Share | 固定 | 取决于你在 Router「我的 - 路由」里配的 (Agent 层, App, 模型) 规则 |
| 能覆盖 | Client 的转换和供应商适配 | 再加上 Router 的 Agent 识别和分层路由 |
| 对账 | `share_id` 就是这个 Share | `share_id` 填规则预期命中的 Share，对账时核实 |

路由规则的配置接口 `/v1/me/model-routing` 只接受浏览器 Session，validator 调不了，规则要你在 Router 网页上配好。

Base URL 里用了 `{{agent_key}}`，而某个 Agent 在 Router 没有对应的 Agent 层时（比如 CodeBuddy），这个格子显示"不适用"。

### 8.3 目标配置项

| 配置项 | 说明 |
|---|---|
| Base URL、Key | 留空用环境默认值。Key 只写不回显，可以保持、替换或清除 |
| Share ID | 对账用 |
| 协议与模型 | 按这个 Share 里绑定了该供应商的 App 勾选：Claude App 对应 messages；Codex App 对应 responses 和 chat；Gemini App 对应 generateContent。每勾一个协议必须填对应的模型 |
| 最小间隔 | 同一目标两次调用之间的间隔 |
| 测试连接 | `GET {openai_base_url}/models`，带 Bearer；只提供 messages 时加 `anthropic-version` 头。显示状态码、耗时、模型数和前几个模型 ID |
| 从 Router 导入（M3） | 用环境的只读 Token 调 `GET /v1/me/shares`，列出你的 Share、各 App 绑定的供应商和直连地址；勾选后生成或更新目标。返回字段在实现时确认 |
| 协议探测（M3） | 跑一次 §6.14 的基线，结果回填到协议勾选 |

### 8.4 测试账号

- 建议在测试环境专门建一个金丝雀用户，在测试 Client figode 上给每个供应商开专用的测试 Share，Key 设额度上限、可以随时吊销（D4）。
- 不要复用执行机上日常用的 Key。那些 Key 明文存在 `/data/<cli>/env` 里；codebuddy 的 env 里还有一行注释掉的旧 Key，建议顺手轮换掉。

---

## 9. 管理界面

视觉沿用 TokenSwitch 仪表盘规范，也就是 Minimalist Modern 里仪表盘这一部分：页面要安静，控件统一 36px 高，按钮一律不用蓝色或黑色填充，选中态用 sky 浅色。没有 Tailwind，用纯 CSS 变量实现同一套色值。公开页（§10.6）用同一套样式。

### 9.1 信息架构

```
公开（无需登录）
  /                     跳到默认公开环境的矩阵
  /m/{env}              公开矩阵（只读）
  /about                测试方法说明
  /embed/…、/api/v1/…   嵌入与数据（§10）

管理（需登录，全部在 /admin 下）
  顶栏：品牌 · 环境切换 · 矩阵 · 运行记录 · 设置 · 公开页 ↗ · [已暂停] · 退出
  /admin?env=           兼容矩阵（可操作）
  /admin/runs           运行记录
  /admin/settings/…     环境 / Agent / 供应商与目标 / 通用 / 安全
```

### 9.2 矩阵页

```
┌────────────────────────────────────────────────────────────────────────────────────┐
│ TokenSwitch Validator   [测试环境] [生产环境·只读]   矩阵  运行记录  设置  公开页↗  退出 │
├────────────────────────────────────────────────────────────────────────────────────┤
│ 兼容矩阵  [全部 36] [有问题 5] [未运行 8] [已过期 3]   [对照合同] [嵌入] [运行 ▾]   │
│ Router <版本> · <commit>  上次运行 12 分钟前   ●通过 18 ●部分 3 ●失败 2 ●无法判定 1  │
│ ┌ 运行 #12 · 18/36 ━━━━━━━━━━░░░░░░  当前：Codex × Devin · 工具调用          [取消] ┐ │
├───────────────────┬────────────────┬────────────────┬────────────────┬──────────────┤
│ Agent ＼ 供应商    │ Devin        ▶ │ CodeBuddy    ▶ │ WorkBuddy    ▶ │ Claude 订阅   │
│                   │ devin_oauth    │ codebuddy_oauth│ workbuddy_oauth│ 未配置目标 →  │
│                   │ M · R · C      │ M · R · C      │ M · R          │              │
├───────────────────┼────────────────┼────────────────┼────────────────┼──────────────┤
│ ◆ Claude Code   ▶ │ ✓ 通过          │ ◐ 部分通过      │ ✕ 失败          │ —            │
│ 2.1.347 · M       │ ● ● ●  3 分钟前 │ ● ● ○  3 分钟前 │ ○ ○ ○  4 分钟前 │              │
├───────────────────┼────────────────┼────────────────┼────────────────┼──────────────┤
│ ◆ Codex         ▶ │ ◌ 运行中·工具   │ · 排队中        │ ✓ 通过  ⟲过期   │ —            │
│ 0.177.4 · R       │                │                │ ● ● ●  61 天前  │              │
├───────────────────┼────────────────┼────────────────┼────────────────┼──────────────┤
│ ◆ Pi · chat     ▶ │ ? 无法判定 429  │ ┆ 未运行 ┆        │ ▨ 不适用 ▨      │ —            │
│ 1.7.0 · C         │ ● ? –          │                │                │              │
└───────────────────┴────────────────┴────────────────┴────────────────┴──────────────┘
 M/R/C/G = messages / responses / chat / generateContent
 三个小点依次是基础对话、工具调用、多轮续聊
```

**工具栏**：用仪表盘工具栏那一套，所有东西排在一行，窄屏时换行。
- **筛选标签**：全部、有问题（失败、部分通过、无法判定）、未运行、已过期，都带计数。不匹配的格子变淡，不隐藏，矩阵结构保持不变。
- **对照合同**（M4）：打开后，格子右上角出现一个小三角：
  - 一致：绿色；
  - 冲突：红色。合同说支持但实测失败，或合同说有问题但实测通过；
  - 待登记：灰色。实测通过，但合同里没有记录。
- **嵌入**：打开嵌入对话框（§9.4）。
- **运行 ▾**：展开一个面板。
  - 范围：全部格子 / 只跑有问题的 / 只跑过期和未运行的。
  - 场景：三个勾选框。
  - 面板会实时算出"预计 54 次调用，今日剩余 346"。
  - 底部是"开始运行"按钮。

**表格**：用 `<table>`，表头和第一列吸附，外层容器横向滚动。
- **行头**：图标或名字首字母、名称、协议标记、版本（版本有变化时加一个圆点）、"运行此行"按钮。
- **列头**：供应商名、providerType（等宽小字）、目标主机、协议标记；状态是"未配置目标"（链接到设置）或"连接测试失败"（红点）；"运行此列"按钮。
- **格子**：整个格子是一个按钮，点开详情抽屉。格子里显示：
  - 状态图标和文字；
  - 三个场景小点；
  - 相对时间；
  - 已过期、回归、对账不一致这几种叠加标记。

### 9.3 格子详情抽屉

```
┌──────────────────────────────────────────────────── 抽屉，宽 min(560px, 100vw) ─┐
│ Claude Code × Devin                                                       [×] │
│ ✓ 通过 · 3 分钟前 · 运行 #12                                                    │
│ Claude Code 2.1.347（sha256 3f9a…）· messages · <model>                        │
│ 目标 <share>.<domain> · Share 9c1e… · Router <commit>                          │
│ 对账 ✓ 3 次请求都落在这个 Share · client_family=claude-code 2.1.347             │
│ 合同 supported · replay_verified · 2.1.341 · 2026-12-10                        │
│ [重新运行]  [复制诊断信息]  [回执 JSON]                                          │
│                                                                                │
│ 场景                                                                            │
│ ✓ 基础对话    4.2s   期望 592245        回答 "592245"                            │
│ ✓ 工具调用    9.8s   读到 TSV-3be1…     工具调用 1 次                             │
│ ✓ 多轮续聊   12.1s   第二轮回答 "OBSIDIAN-47"                                    │
│   ▸ 命令行   ▸ HTTP 交换（4）   ▸ stdout   ▸ stderr                              │
│                                                                                │
│ 历史（最近 20 次）● ● ● ○ ● ● ● ●  点一个点查看那次结果                            │
└────────────────────────────────────────────────────────────────────────────────┘
```

- 内容由 `GET /admin/cells/{env}/{agent}/{provider}` 返回的片段填充。
- 正在显示的格子收到 SSE 更新时，自动重新拉取。
- "复制诊断信息"生成一段 Markdown，可以直接贴进 issue，内容包括：
  - Agent、版本、协议；
  - 供应商和目标主机，不含 Key；
  - 各场景状态和原因码；
  - 最后一次 HTTP 交换的状态和错误摘录；
  - 对账结论、运行号和时间。

### 9.4 嵌入对话框

```
┌ 嵌入兼容矩阵 ─────────────────────────────────────────────────────────── [×] ┐
│ 环境 [测试环境 ▾]   ⚠ 这个环境还没公开，外部打不开   [公开此环境]                │
│ 形式  (●) 矩阵   ( ) 汇总徽章   ( ) 单格徽章   ( ) 实时嵌入页                    │
│ 行 [全部 ▾]   列 [全部 ▾]   语言 [中文 ▾]   深浅色 [跟随系统 ▾]                 │
│ ☑ 标题   ☑ 图例   ☑ 场景小点   ☐ 紧凑   ☑ 卡片底                                │
│ 预览                                                                          │
│ ┌──────────────────────────────────────────────────────────────────────┐    │
│ │                       （按当前选项实时预览）                            │    │
│ └──────────────────────────────────────────────────────────────────────┘    │
│ Markdown   [![TokenSwitch 兼容矩阵](https://validator.tokenswitch.org/…)](…)  [复制] │
│ HTML       <img src="https://validator.tokenswitch.org/…" alt="…">            [复制] │
│ GitHub     <picture>…</picture>（严格跟随 GitHub 深浅色）                      [复制] │
│ 实时       <iframe src="https://validator.tokenswitch.org/embed/test/live…">  [复制] │
│ JSON       https://validator.tokenswitch.org/api/v1/test/matrix.json          [复制] │
└──────────────────────────────────────────────────────────────────────────────┘
```

- 行列可以多选；生成的地址用 TokenSwitch 自己的标识（client_family、providerType），见 §10.2。
- 预览就是一个 `<img>`，地址和复制出去的完全一样。
- 环境没公开时，预览照常显示（管理端登录可见），同时提示外部打不开，并给出"公开此环境"按钮。

### 9.5 运行记录

- **列表**：运行号、环境、范围、场景、触发方式、状态、进度、四种结论的计数、开始时间、耗时。
- **详情**：
  - 头部是运行信息，含 Router 版本；
  - 中间是一张只包含本次格子的小矩阵；
  - 下面是"相比上一次的变化"：变好了的、回归了的；
  - 运行进行中时显示"取消"按钮。

### 9.6 设置

```
设置 › Agent › Claude Code                          [检测版本] [恢复预设] [复制为新行]
 名称 [Claude Code]   行标识 [claude-code]🔒   客户端族 [claude-code]   Router Agent [claude-code]
 协议 [messages ▾]    输出格式 [Claude stream-json ▾]   超时 [180] 秒
 ☑ 启用   ☑ 经 tap   ☑ 公开
 二进制 [/usr/local/bin/claude]   版本参数 [--version]   当前 2.1.347 · sha256 3f9a…
 ┌ 参数 │ 续聊参数 │ 环境变量 │ 文件 ┐
 │ -p {{prompt}}
 │ --output-format stream-json
 │ …
 └──────────────────────────────────
 可用占位符：{{prompt}} {{model}} {{base_url}} {{openai_base_url}} {{api_key}} …
 预览：环境 [测试环境 ▾]  供应商 [Devin ▾]  [渲染]
   argv  claude -p "<prompt>" --output-format stream-json --verbose --model <model> …
   env   ANTHROPIC_BASE_URL=http://127.0.0.1:41873/<token>  ANTHROPIC_AUTH_TOKEN=•••
                                                                           [保存]

设置 › 供应商 › Devin
 名称 [Devin]  英文名 [Devin]  标识 [devin]🔒  providerType [devin_oauth]  familyId [family.devin_oauth]
 ☑ 启用   ☑ 公开
 ┌ 测试环境 ───────────────────────────────────────────────────────────────────┐
 │ Base URL [https://<share>.<domain>]    Share ID [9c1e…]                        │
 │ Key      已保存 ••••a1b2   [替换] [清除]                                         │
 │ 协议与模型  ☑ messages [<model>]   ☑ responses [<model>]   ☑ chat [<model>]      │
 │            ☐ generateContent [    ]                                            │
 │ 最小间隔 [15] 秒                                                                │
 │ [保存]  [测试连接] → ✓ 200 · 312ms · 14 个模型                                   │
 └────────────────────────────────────────────────────────────────────────────────┘
 ┌ 生产环境（只读）· 未配置 · [配置] ┐
```

🔒 表示已公开、标识锁定，因为它已经出现在别人的嵌入地址里。

**环境页**：
- 名称、slug、Router 地址、默认推理地址、默认 Key、只读 Token、是否允许推理、备注。
- 公开设置：是否公开，公开标题（中英文）。
- "检查"按钮读取版本和健康状态，就地显示结果。

**通用页**：§5 settings 表里的运行、保留、嵌入相关的键。Webhook 和合同来源各有一个"测试"或"立即同步"按钮。

**安全页**：修改密码；重新绑定 TOTP（显示二维码，输入一次验证码确认）；最近 200 条审计日志。首次登录改密后直接进入这一页绑定 TOTP，绑定前进不了管理端的其他页面（D13）。

**删除**：环境、Agent、供应商删除时，相关结果会级联删掉。删除前用 `<dialog>` 二次确认，写明要删掉多少条结果；已公开的对象还会提示"已发布的嵌入地址将失效"。

### 9.7 实时更新（SSE）

浏览器连接 `GET /admin/events?env=<slug>`。服务端用 `tokio::sync::broadcast` 广播 `UiEvent`，每 15 秒发一次心跳注释。

| 事件 | 内容 | 前端怎么处理 |
|---|---|---|
| `cell` | 渲染好的格子片段，`<td id="cell-<agent>-<provider>">` | 按 id 替换后调用 `htmx.process` |
| `row-head` / `col-head` | 版本、目标状态有变化 | 按 id 替换 |
| `banner` | 运行进度条，带取消按钮 | 替换 `#run-banner` |
| `summary` | 各状态计数 | 替换 `#matrix-summary` |
| `drawer` | 某个格子有了新结果 | 抽屉正好开着这个格子时重新拉取 |
| `reload` | 配置变了，或订阅落后太多（broadcast 报 Lagged） | 整页刷新 |

断线重连后，服务端先推一次进度条和计数的完整快照。

### 9.8 视觉规范

**颜色变量**

| 变量 | 值 | 用途 |
|---|---|---|
| `--bg` | `#FAFAFA` | 页面背景 |
| `--fg` | `#0F172A` | 主文字 |
| `--muted` / `--muted-fg` | `#F1F5F9` / `#64748B` | 次级表面 / 次级文字 |
| `--border` | `#E2E8F0` | 分隔线；只用在 `#FAFAFA` 页面上的卡片 |
| `--input` | `#CBD5E1` | 输入框边框，以及白色面板里嵌套面板的边框 |
| `--card` | `#FFFFFF` | 卡片、抽屉、对话框 |
| `--ring` / `--link` | `#0052FF` | 焦点环、文字链接。只用在这两处 |

**状态颜色**：都是浅底深字，再配图标和文字，不只靠颜色区分。SVG 用同一套（深色变体见 §10.3）。

| 状态 | 底色 | 边框 | 文字 | 图标 |
|---|---|---|---|---|
| 通过 | emerald-50 `#ECFDF5` | emerald-200 `#A7F3D0` | emerald-700 `#047857` | 对勾 |
| 部分通过 | amber-50 `#FFFBEB` | amber-200 `#FDE68A` | amber-700 `#B45309` | 半圆 |
| 失败 | rose-50 `#FFF1F2` | rose-200 `#FECDD3` | rose-700 `#BE123C` | 叉 |
| 无法判定 | slate-100 `#F1F5F9` | slate-300 `#CBD5E1` | slate-700 `#334155` | 问号 |
| 运行中 | sky-50 `#F0F9FF` | sky-200 `#BAE6FD` | sky-800 `#075985` | 脉动圆点 |
| 排队中 / 已取消 | 白 | slate-200 | slate-500 | 圆点 / 斜线 |
| 未运行 | 白 | slate-300 虚线 | slate-500 | 无 |
| 不适用 | slate-100 与白色斜纹 | slate-200 | slate-500 | 无 |

**组件**

| 组件 | 规范 |
|---|---|
| 按钮 | 统一 36px 高、`rounded-lg`。主按钮是白底，slate-300 边框，带 `shadow-sm`；悬停 slate-50 底、slate-400 边框，按下 slate-100。描边按钮透明底，slate-200 边框。危险操作是白底，rose-700 文字，rose-200 边框，不用红色填充。对话框底部按钮 44px 高 |
| 筛选标签和开关 | `rounded-lg`，slate-100 底；选中时 sky-100 底、sky-800 文字 |
| 输入框 | 36px 高，slate-300 边框，悬停 slate-400；焦点环 2px、画在边框内侧 |
| 区块标题 | 12px，半粗体，全大写，`tracking-wide`，slate-500；计数用 slate-400 等宽数字 |
| 空状态 | slate-200 虚线框，上下留白 40px，slate-500 文字，下面可以加一行 slate-400 小字提示 |
| 抽屉、对话框 | 白底，`shadow-xl`。关闭按钮 36px，白底，slate-300 边框，slate-700 图标 |
| Toast | 右下角，白底，slate-300 边框，`role="status"`，4 秒后自动消失 |

**字体**
- 正文和界面：Inter，后备 system-ui。
- 命令、日志、ID：JetBrains Mono。
- 只有品牌字标用 Calistoga，算是一处个性点缀；其他地方保持安静。

**动效**：
- 运行中的圆点按 2 秒周期脉动：放大到 1.3 倍，透明度降到 0.7。
- 格子状态切换时淡入淡出 200ms。
- `prefers-reduced-motion` 打开时，所有动效都关掉。

### 9.9 可访问性与响应式

- **矩阵语义**：用 `<table>`，表头加 `<th scope>`。
- **格子按钮**：`aria-label` 写完整的结论，比如"Claude Code × Devin：通过，3 个场景全部通过，3 分钟前"。
- **键盘**：
  - 方向键在格子之间移动（roving tabindex，M3）。
  - Enter 打开抽屉，Esc 关闭，抽屉打开时焦点限制在抽屉内。
- **进度播报**：进度条区域 `aria-live="polite"`。
- **焦点环**：矩阵容器会横向滚动，里面的焦点环一律画在元素内侧，否则会被裁掉。
- **窄屏**：
  - 矩阵横向滚动，第一列收窄到只显示图标和短名；
  - 抽屉占满全屏；
  - 工具栏换行。

---

## 10. 公开访问与 SVG 嵌入

### 10.1 三种嵌入形态

| 形态 | 地址 | 适合 | 何时更新 |
|---|---|---|---|
| SVG 图片 | `/embed/{env}/matrix.svg`，另有汇总徽章和单格徽章 | Markdown（GitHub、文档站）、任意 HTML 的 `<img>`、Router 和 Client 的页面 | 每次打开或刷新页面 |
| 实时嵌入页 | `/embed/{env}/live` | 一直开着的页面，比如看板、Router 和 Client 的管理页，用 `<iframe>` 嵌 | 页面内每 30 秒检查一次，有变化就换图，不用刷新 |
| JSON | `/api/v1/{env}/matrix.json` | 想按自己的样式渲染的场合，比如 Router 的列表页 | 由调用方决定 |

**点击后去哪**：`<img>` 里的 SVG 不能带链接，所以嵌入时用链接把图片包起来，指向公开矩阵页 `/m/{env}`。§10.8 的写法都已带上。

### 10.2 URL 约定

**路径**

| 路径 | 内容 |
|---|---|
| `/matrix.svg` | 默认公开环境的矩阵，最短的写法 |
| `/embed/{env}/matrix.svg` | 指定环境的矩阵，可以用参数筛选行列 |
| `/embed/{env}/badge.svg` | 汇总徽章，例如"兼容矩阵 · 18/24 通过" |
| `/embed/{env}/badge/{agent}/{provider}.svg` | 单格徽章，例如"Claude Code × Devin · 通过" |
| `/embed/{env}/live` | 实时嵌入页（HTML） |
| `/api/v1/{env}/matrix.json` | 同一份数据的 JSON |
| `/m/{env}` | 公开矩阵页 |

**矩阵参数**

| 参数 | 取值 | 默认 | 说明 |
|---|---|---|---|
| `agents` | 逗号分隔的 Agent 行标识或 client_family | 所有公开行 | 只显示这些行，按给出的顺序 |
| `providers` | 逗号分隔的供应商标识或 providerType | 本环境配置了目标的公开列 | 只显示这些列，按给出的顺序 |
| `lang` | `zh`、`en` | `zh` | 文案语言 |
| `theme` | `auto`、`light`、`dark` | `auto` | `auto` 跟随查看者系统的深浅色 |
| `layout` | `full`、`compact` | `full` | `compact` 只画色块和图标，列头斜排，适合窄处 |
| `frame` | `0`、`1` | `1` | 是否画卡片底和边框；`0` 是透明底 |
| `title`、`legend`、`scenarios` | `0`、`1` | `1` | 标题行、图例、场景小点 |
| `max_age` | `0`–`3600` | 不设 | 设了就改发 `public, max-age=N`，用新鲜度换负载 |

`agents` 和 `providers` 同时接受 TokenSwitch 自己的标识（client_family、providerType）。Router 和 Client 不需要知道 validator 内部的标识，用自己的数据就能拼出地址，例如 Router 的 Devin 页面用 `?providers=devin_oauth`。

徽章参数：`lang`、`theme`，以及 `label`（自定义左侧文字）。

**稳定性约定**
- 这些路径是对外契约，写进 README 以后要长期可用。不兼容的改动只能加新路径，比如 `/embed/v2/…`，旧路径保留。
- 环境 slug、Agent 行标识、供应商标识都会出现在 URL 里。公开以后在界面上锁定，不能改；确实要改名，就新建一个再停用旧的。
- 未知参数忽略。参数非法、环境不存在、环境未公开，都返回同一张"未找到"小图（状态码 404），不透露环境是否存在。

### 10.3 SVG 的样子

```
╭────────────────────────────────────────────────────────────────────────────────╮
│ TokenSwitch 兼容矩阵 · 测试环境                        更新于 2026-12-17 20:05 UTC+8 │
│                                                                                │
│                 Devin          CodeBuddy       WorkBuddy       OpenCode Zen     │
│ Claude Code    ✓ 通过          ◐ 部分通过      ✕ 失败           ✓ 通过           │
│ 2.1.347 · M    ● ● ●  12-17    ● ● ○  12-17    ○ ○ ○  12-17    ● ● ●  12-16     │
│ Codex          ✓ 通过          ? 无法判定      ✓ 通过 · 过期    · 未运行          │
│ 0.177.4 · R    ● ● ●  12-17    ● ? –  12-17    ● ● ●  10-12                     │
│                                                                                │
│ ● 通过 9  ● 部分通过 2  ● 失败 1  ● 无法判定 1  ○ 未运行 3    validator.tokenswitch.org │
╰────────────────────────────────────────────────────────────────────────────────╯
```

- **内容**：
  - 标题行：环境的公开标题和"更新于"时间。时间是绝对时间，按 `display_utc_offset_minutes` 显示。不用"3 分钟前"这类相对时间，否则内容每分钟都在变，缓存就失效了。
  - 列头是供应商名；行头是 Agent 名、当前版本和协议缩写。
  - 格子：状态底色、图标、文字、三个场景小点、测试日期（月-日）。已过期的格子边框改成虚线并标"过期"；回归的格子加一个红色向下箭头。
  - 有运行正在进行时，标题下加一行"运行中 18/36"。
  - 底部是带计数的图例；右下角是站点名。
- **颜色**：和管理端同一套状态色（§9.8）。深色下，底色用同色系 900 约 35% 不透明度，文字用同色系 300。`theme=auto` 由 SVG 内的 `prefers-color-scheme` 媒体查询切换。
- **字体**：`<img>` 里的 SVG 不能加载外部字体，所以用系统字体栈：`Inter, ui-sans-serif, system-ui, -apple-system, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif`。
- **文字宽度**：服务端估算后再排版。拉丁字符按字符宽度表估算（和 shields.io 的做法相同），中日韩字符按一个字宽算；名字超长时截断加省略号，全名放进 `<title>`。
- **尺寸**：带 `viewBox`，放进窄容器会等比缩小。6 × 6 的完整布局约 930 × 440。最多渲染 50 行 × 50 列。
- **可访问性**：
  - 根元素 `role="img"`。
  - 整图的 `<title>` 是一句话摘要，例如"测试环境：通过 9、部分通过 2、失败 1……"。
  - 每个格子各有一个 `<title>`，写全名、各场景结果和测试日期。
- **动效**：只有"运行中"的圆点缓慢脉动；`prefers-reduced-motion` 打开时不动。
- **安全**：SVG 里没有脚本，也不引用任何外部资源；所有文字都做 XML 转义。

### 10.4 怎样保证"地址不变、内容实时"

1. **服务端实时生成。** 每次请求都从当前数据库状态渲染，没有预先生成的文件会过时。
2. **版本号。** 每个环境有一个 `revision`，公开视图一有变化就加 1（§5）。
3. **缓存头。**
   - 默认 `Cache-Control: no-cache`：允许缓存，但每次使用前必须回源验证。GitHub 文档对"README 里的图片不更新"给出的办法，就是让图片源站发 `no-cache`。
   - `ETag` 由 revision、请求参数、当天日期（过期标记按天变化）和渲染器版本算出；同时给出 `Last-Modified`。
   - 内容没变时，回源验证只拿到一个 `304`，几乎没有开销。
   - 请求带了 `max_age` 时，改发 `public, max-age=N`。
4. **渲染缓存。** 进程内按 ETag 缓存最近渲染的 256 份结果；同一张图被大量查看时只渲染一次。
5. **各处的实际表现**：

| 放在哪 | 表现 |
|---|---|
| GitHub README、issue | 图片经 GitHub 的 camo 代理。camo 遵守 `no-cache`，刷新页面就能看到新结果。偶尔卡住时，可以对 camo 地址发一次 `PURGE` 请求清掉 |
| docs.tokenswitch.org（docsify） | 浏览器直接请求图片，刷新即更新 |
| 普通网页里的 `<img>` | 刷新即更新 |
| 一直开着的页面（Router 和 Client 的管理页、看板） | `<img>` 不会自己重新请求。改用实时嵌入页，或用 §10.8 的组件定时带 ETag 重新验证 |
| 会转存图片的平台（部分 IM、笔记软件） | 转存后就不再更新。这种场合改贴公开页链接 |

### 10.5 公开哪些内容

**开关**：
- 环境默认不公开，要在设置里打开（D14）。
- Agent 和供应商各有"公开"开关，关掉的行和列不会出现在任何公开输出里。
- 协议基线行（§6.14）从不公开。

**只会公开这些字段**：
- 环境：slug、公开标题、更新时间、运行中的进度。
- Agent：行标识、名称、协议、client_family、当前版本。
- 供应商：标识、名称（中英文）、providerType。
- 格子：
  - 状态；各场景的状态和原因码，原因码是固定枚举，显示时换成本地化说明；
  - 测试时的 Agent 版本和测试时间；
  - 过期、回归标记；
  - 对账是否一致，只给是或否；
  - 合同对照结果（M4）。
- 各状态的计数。

**永远不公开**：
- Base URL 和主机名、Share ID、Key 和 Token。
- 模型名。默认不公开，可以在设置里打开。
- 命令行、stdout/stderr、HTTP 交换的错误摘录。
- 对账用的请求 ID。
- 所有备注。

格子的 `summary` 只由原因码和数字拼成，不含任何原始文本，所以可以公开。

**实现上的保证**：公开视图的数据用一个单独的类型承载，这个类型根本没有上面那些字段。另有一组测试，确认这些字段的值永远不会出现在公开输出里（§15）。

### 10.6 公开页与实时嵌入页

**`/m/{env}`：只读矩阵页**
- 和管理端同样的表格，但没有任何操作按钮。
- 点格子打开只读抽屉：各场景的结果和原因说明、Agent 版本、测试时间、最近 20 次的状态。
- 每 30 秒请求一次片段（带 `?since=<revision>`），没变化时服务端返回 204，页面不动。
- 页脚链接到 `/about`。

**`/about`：测试方法说明**
- 三个场景各测什么，状态怎么判，"无法判定"和"失败"有什么区别，数据多久更新一次。
- 别人看到嵌入的矩阵，点进来就能读懂。中英文各一份。

**`/embed/{env}/live`：给 `<iframe>` 用的最小页面**
- 页面里直接放 SVG。
- 每 30 秒带 ETag 重新验证一次，有变化才替换。间隔可以用参数 `refresh` 调，范围 10–300 秒。
- 点格子在新标签页打开公开页。
- 这个页面允许被任何站点嵌入（`frame-ancestors` 默认 `*`，可在设置里收窄）。其他页面一律禁止被嵌入。

**`/`**：跳到默认公开环境的矩阵。没有公开环境时，显示一个只有项目名的简单页面。

### 10.7 防滥用

- **限流**：公开接口按客户端 IP 限流，默认每分钟 600 次。限额放得宽，是因为 GitHub camo 会把大量读者的请求合并到少数几个 IP 上；真正压低开销靠的是 304 和渲染缓存。
- **规模上限**：渲染并发最多 8 个。筛选参数最多 64 项，每项最长 64 个字符。
- **真实 IP**：默认取 TCP 对端地址。配置了可信代理（`TSV_TRUSTED_PROXIES`）时，只有对端属于可信代理，才采信 `TSV_CLIENT_IP_HEADER` 指定的请求头（§13.2）。
- **方法**：公开接口只支持 GET 和 HEAD。

### 10.8 在各处嵌入的写法

**Markdown（GitHub README、文档站）**：

```markdown
[![TokenSwitch 兼容矩阵](https://validator.tokenswitch.org/embed/test/matrix.svg)](https://validator.tokenswitch.org/m/test)
```

英文 README 加 `?lang=en`。

**在 GitHub 上严格跟随它的深浅色主题**：

```html
<a href="https://validator.tokenswitch.org/m/test">
  <picture>
    <source media="(prefers-color-scheme: dark)"
            srcset="https://validator.tokenswitch.org/embed/test/matrix.svg?theme=dark">
    <img alt="TokenSwitch 兼容矩阵"
         src="https://validator.tokenswitch.org/embed/test/matrix.svg?theme=light">
  </picture>
</a>
```

**页面一直开着、需要自动更新**：

```html
<iframe src="https://validator.tokenswitch.org/embed/test/live?providers=devin_oauth"
        title="TokenSwitch 兼容矩阵" width="100%" height="320" loading="lazy"
        style="border:0"></iframe>
```

**React**（Router 的 Next.js 前端和 Client 的 Vite 前端都适用）：

```tsx
// 每 60 秒重新验证一次；内容没变时服务端回 304，不会重新下载
export function ValidatorMatrix({ path, alt }: { path: string; alt: string }) {
  const url = `https://validator.tokenswitch.org${path}`;
  const [src, setSrc] = useState(url);
  useEffect(() => {
    let etag = "";
    let blobUrl = "";
    const timer = setInterval(async () => {
      const res = await fetch(url, { cache: "no-cache" });
      const next = res.headers.get("etag") ?? "";
      if (!res.ok || next === etag) return;
      etag = next;
      const fresh = URL.createObjectURL(await res.blob());
      setSrc(fresh);
      if (blobUrl) URL.revokeObjectURL(blobUrl);
      blobUrl = fresh;
    }, 60_000);
    return () => {
      clearInterval(timer);
      if (blobUrl) URL.revokeObjectURL(blobUrl);
    };
  }, [url]);
  return <img src={src} alt={alt} />;
}
```

**注意**：
- Next.js 里用普通 `<img>`，不要用 `next/image`。后者要配置远程域名，而且会经 Next 的图片优化缓存一层，图片就不实时了。
- 列表页（比如每张卡片都要显示兼容性）不要每张卡片放一个 `<img>`。整页请求一次 JSON，再按 Router 自己的样式渲染。
- SVG 和 JSON 都带 `Access-Control-Allow-Origin: *`，并通过 `Access-Control-Expose-Headers` 暴露 `ETag`，所以上面的跨域 `fetch` 能读到 ETag。

**JSON 示例**：

```json
{
  "schema": "tokenswitch-validator/matrix@1",
  "environment": { "slug": "test", "title": "测试环境", "revision": 1284,
                   "updatedAt": "2026-12-17T12:05:31Z", "running": null },
  "agents": [{ "key": "claude-code", "name": "Claude Code", "clientFamily": "claude-code",
               "protocol": "messages", "version": "2.1.347" }],
  "providers": [{ "key": "devin", "name": "Devin", "providerType": "devin_oauth" }],
  "cells": [{ "agent": "claude-code", "provider": "devin", "status": "pass",
              "scenarios": { "basic": "pass", "tool": "pass", "multi_turn": "pass" },
              "agentVersion": "2.1.347", "testedAt": "2026-12-17T11:58:02Z",
              "stale": false, "regressed": false }],
  "counts": { "pass": 9, "partial": 2, "fail": 1, "inconclusive": 1, "notRun": 3, "na": 4 }
}
```

---

## 11. HTTP 接口

**公开（无需登录，只读）**

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/` | 跳到默认公开环境的矩阵 |
| GET | `/m/{env}` | 公开矩阵页 |
| GET | `/m/{env}/fragment?since=` | 矩阵片段；没变化时返回 204 |
| GET | `/m/{env}/cells/{agent}/{provider}` | 只读格子详情 |
| GET | `/about` | 测试方法说明 |
| GET、HEAD | `/matrix.svg`、`/embed/{env}/matrix.svg` | 矩阵 SVG |
| GET、HEAD | `/embed/{env}/badge.svg`、`/embed/{env}/badge/{agent}/{provider}.svg` | 徽章 |
| GET | `/embed/{env}/live` | 实时嵌入页 |
| GET、HEAD | `/api/v1/{env}/matrix.json` | 公开 JSON |
| GET | `/healthz` | `{ok, version, active_runs, last_run_finished_at}` |
| GET | `/assets/{file}`、`/favicon.svg`、`/robots.txt` | 静态资源；`robots.txt` 禁止抓取 `/admin` |

**公开响应头**
- SVG：
  - `Content-Type: image/svg+xml; charset=utf-8`
  - `Cache-Control: no-cache`、`ETag`、`Last-Modified`
  - `Access-Control-Allow-Origin: *`、`Access-Control-Expose-Headers: ETag, Last-Modified`
  - `Cross-Origin-Resource-Policy: cross-origin`、`X-Content-Type-Options: nosniff`
  - `Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'`。SVG 被直接打开时，也执行不了任何东西。
- JSON：同样的缓存头和 CORS 头。
- 实时嵌入页：CSP 的 `frame-ancestors` 取 `embed_frame_ancestors`。

**管理（需登录，都在 `/admin` 下）**

修改类操作一律用 POST，表单在没有 JS 时也能提交。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET、POST | `/admin/login` | 登录页；校验密码和 TOTP |
| POST | `/admin/logout` | 退出 |
| GET | `/admin?env=&filter=` | 管理端矩阵 |
| GET | `/admin/run-estimate?env=&scope=&s_*=` | 预计调用次数（htmx 片段） |
| GET | `/admin/cells/{env}/{agent}/{provider}` | 格子详情（抽屉片段） |
| GET | `/admin/results/{id}` | 某一次格子结果的详情 |
| GET | `/admin/results/{id}/receipt.json` | 回执 |
| POST | `/admin/runs` | 发起运行（scope、`s_basic`、`s_tool`、`s_multi_turn`） |
| GET | `/admin/runs`、`/admin/runs/{id}` | 运行列表、运行详情 |
| POST | `/admin/runs/{id}/cancel` | 取消运行 |
| GET | `/admin/events?env=` | SSE |
| GET | `/admin/embed-builder?env=&…` | 嵌入对话框（htmx 片段） |
| GET | `/admin/export/matrix.{csv,json,md}?env=` | 导出矩阵（M4） |
| GET | `/admin/export/contract-proposal.json?run=` | 导出合同修改提案（M4） |
| GET、POST | `/admin/settings/environments`、`/new`、`/{id}` | 环境列表、新建、编辑 |
| POST | `/admin/settings/environments/{id}/delete`、`/check`、`/publish` | 删除；检查版本和健康状态；公开或取消公开 |
| POST | `/admin/settings/environments/{id}/import-shares` | 从 Router 导入 Share（M3） |
| GET、POST | `/admin/settings/agents`、`/new`、`/{id}` | Agent 列表、新建、编辑 |
| POST | `/admin/settings/agents/{id}/delete`、`/detect`、`/reset`、`/duplicate`、`/preview` | 删除、检测版本、恢复预设、复制、渲染预览 |
| GET、POST | `/admin/settings/providers`、`/new`、`/{id}` | 供应商列表、新建、编辑 |
| POST | `/admin/settings/providers/{id}/delete` | 删除供应商 |
| POST | `/admin/settings/providers/{id}/targets/{env}` | 保存目标 |
| POST | `/admin/settings/providers/{id}/targets/{env}/test`、`/probe`、`/clear-key` | 测试连接；协议探测（M3）；清除 Key |
| GET、POST | `/admin/settings/general` | 通用设置 |
| GET、POST | `/admin/settings/security` | 修改密码、TOTP、审计日志 |

**表单约定**
- serde_urlencoded 不支持数组，所以复选框各用一个名字：`s_basic`、`p_messages` 等。
- 带 Key 的字段配一个 `*_clear` 复选框，落到 `KeyUpdate`：保持、替换、清除。

**validator 用到的 TokenSwitch 接口**

| 接口 | 用途 | 鉴权 | 现状 |
|---|---|---|---|
| `GET {router}/v1/admin/version` | 记录 Router 版本和 commit | 公开，匿名返回精简信息 | 可用 |
| `GET {api}/v1/healthz` | 运行前检查 | 公开 | 可用 |
| `GET {base}/v1/models` | 测试目标连接 | 推理 Key | 可用 |
| `POST {base}/v1/messages` 等 | 推理，由 Agent 发出 | 推理 Key（`share:invoke`） | 可用 |
| `GET {router}/v1/me/shares` | 导入 Share | `share:read` Token | 可用；返回字段实现时确认 |
| `GET {router}/v1/shares/{id}/request-logs` | 对账 | 只认浏览器 Session，不认 API Token；匿名访问时，被隐藏的个人 Share 返回"不存在" | 需要 R1 |
| 响应头 `x-tokenswitch-request-id` | 精确对账 | — | 目前只有 gateway 路径和看板图片测试会带，Share 直连不带（R2，可选） |

---

## 12. 安全

**威胁模型。**
- 管理端能在执行机上运行任意二进制，拿到管理端就等于拿到运行 validator 的那个系统用户的 shell。管理端和公开页在同一个域名下，按"公网可达"来设计。
- 公开部分是只读的，但会被大量匿名请求访问。

| 方面 | 措施 |
|---|---|
| 暴露面 | 只提供 HTTP，监听地址由 `TSV_LISTEN` 指定，默认 `127.0.0.1:8790`。对外入口属于部署（§13.1）。tap 只监听 `127.0.0.1` 上的随机端口 |
| 路径隔离 | 管理功能只在 `/admin` 下，便于审计，也方便部署时单独加访问控制。公开处理函数只读，接触不到任何密钥 |
| 登录 | 密码以 argon2id 哈希保存；初始密码来自 `TSV_ADMIN_PASSWORD`，没设就在首次启动时生成到 `data/admin-password`（0600）；首次登录必须改密 |
| 两步验证 | TOTP（RFC 6238），始终强制：首次登录改密后必须扫码绑定，绑定前进不了管理端的其他页面（D13） |
| 登录限速 | 同一 IP 每分钟最多失败 5 次；全局 15 分钟内失败 20 次就锁定登录 15 分钟，并推送 Webhook |
| 会话 | 32 字节随机值，存在内存里，7 天过期，重启后需重新登录。Cookie 名为 `__Host-tsv_session`，带 `Secure`、`HttpOnly`、`SameSite=Strict`、`Path=/` |
| CSRF | 修改类请求要求 `Origin` 权威部分等于请求 `Host` 头，再加上 SameSite=Strict |
| 审计 | 登录成功与失败、配置修改、发起与取消运行、公开与取消公开，都写入 `audit_log` |
| 管理端响应头 | CSP `default-src 'self'`（字体只放行 Google Fonts）、`frame-ancestors 'none'`、HSTS、`nosniff`、`Referrer-Policy: no-referrer`。htmx 配置 `includeIndicatorStyles: false` 和 `allowEval: false`，不用 `hx-on`，这样 CSP 不需要放开 `unsafe-inline` 和 `unsafe-eval` |
| 公开端 | 只输出 §10.5 白名单里的字段；防滥用见 §10.7；响应头见 §11 |
| 静态存储的密钥 | Key 以明文存在 SQLite 里，靠文件权限保护：数据库 0600，目录 0700。页面上从不回显，只显示末 4 位。`VACUUM INTO` 生成的备份是新文件，权限按进程 umask 走、不继承源库，落盘后必须立即 chmod 0600（§13.3） |
| 输出 | 所有入库和导出的内容都先脱敏（§6.11）；tracing 日志里不打印 Key、提示词和回答 |
| 命令执行 | 不经过 shell；二进制必须是绝对路径；文件模板的路径要校验；只有管理员能改模板 |
| 公开仓库 | `.gitignore` 包含 `data/`、`*.db`；仓库里不放 Key、配置和结果；fixture 提交前先脱敏并人工过一遍。`validator.tokenswitch.org` 本身是公开站点，写进仓库没问题 |
| 执行机现状 | 日常 Key 明文存在 `/data/<cli>/env` 里，codebuddy 的 env 里还有一行注释掉的旧 Key。validator 不读这些文件，但建议轮换 |

---

## 13. 运行与维护

### 13.1 部署边界

怎么部署不在本文范围：放在哪台机器、进程怎么托管、对外入口和 TLS、管理端前面要不要再加一层访问控制、怎么发布和升级，都由你决定。

应用对部署环境只有下面这些要求：

| 要求 | 原因 |
|---|---|
| validator 和各 Agent CLI 装在同一台机器上 | Agent 是 validator 的子进程；tap 只监听 `127.0.0.1` |
| 对外经 HTTPS 访问，地址与 `TSV_PUBLIC_BASE_URL` 一致 | validator 本身只提供 HTTP。会话 Cookie 带 `__Host-` 前缀和 `Secure`，只能在 HTTPS 下用；嵌入代码和绝对链接用它生成（CSRF 校验按请求 Host 头比对 Origin，多路径可达的自托管服务不被误杀） |
| 前面有反向代理时，配置可信代理和客户端 IP 头（§13.2） | 公开接口限流和登录限速都按客户端 IP 计数（§10.7、§12） |
| 中间的缓存层遵从源站的 `Cache-Control` | 公开的 SVG 和 JSON 带 `no-cache`，每次都要回源验证。被强制缓存的话，嵌入就不再实时（§10.4） |
| 中间的代理不缓冲 `text/event-stream`，空闲超时长于 15 秒 | 管理端靠 SSE 实时更新，每 15 秒发一次心跳（§9.7） |
| 能访问各环境的 Router 和推理地址 | 推理、版本、健康检查、对账 |
| 数据目录持久、可写，磁盘余量够用 | 见 §4.5 和 §13.3 |

另外，Agent 以运行 validator 的系统用户身份执行，拿到管理端就等于拿到这个用户的 shell（§12）。选用哪个系统用户时请考虑这一点。

### 13.2 运行参数

每个参数都可以用命令行或环境变量指定，命令行优先。

| 命令行 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--listen` | `TSV_LISTEN` | `0.0.0.0:8790` | HTTP 监听地址 |
| `--data-dir` | `TSV_DATA_DIR` | `./data` | 数据目录（§4.5） |
| `--public-base-url` | `TSV_PUBLIC_BASE_URL` | 空 | 对外地址，比如 `https://validator.tokenswitch.org`；也是设置项 `public_base_url` 的初值（§5）。可缺省：未配置时嵌入链接按请求 Host 推导、CSRF 回退为 Origin 与 Host 权威部分比对 |
| `--trusted-proxies` | `TSV_TRUSTED_PROXIES` | 空 | 可信代理的 IP 或网段，逗号分隔。为空时只用 TCP 对端地址 |
| `--client-ip-header` | `TSV_CLIENT_IP_HEADER` | 空 | 对端属于可信代理时，从哪个请求头取客户端 IP，比如 `X-Forwarded-For` |
| — | `TSV_ADMIN_PASSWORD` | 空 | 初始管理员密码；不设就在首次启动时生成到 `data/admin-password` |
| — | `RUST_LOG` | `info` | 日志级别 |

开发机上只做 `cargo check`，不启动服务，也不跑测试（§15）。

### 13.3 日常维护

- **日志**：tracing 输出到标准输出，不含 Key、提示词和回答。日志收集到哪里由部署决定。
- **保留期**：完整输出保留 30 天；沙箱跑完即删，失败的保留 24 小时；格子和场景结果的元数据永久保留，用于历史。
- **备份**：每天 `VACUUM INTO` 到 `data/backups/`，保留 7 份。`VACUUM INTO` 创建的是新文件，权限按进程 umask 生成（常见 umask 022 下是 0644，世界可读），不继承源库的 0600。落盘后必须立即 chmod 0600，`data/backups/` 本身保持 0700。备份内容与数据库一样含明文 Key，拷贝出库时同等对待。
- **磁盘**：余量低于 `min_free_disk_mb` 时拒绝新运行，并在管理端顶部提示。
- **健康检查**：`GET /healthz` 返回 `{ok, version, active_runs, last_run_finished_at}`，可以接外部监控。嵌入的图片挂在很多地方，服务停了大家都会看到裂图。开了定时运行的话，连续 N 天没有成功运行就发 Webhook（M4）。
- **退出**：收到 SIGTERM 或 SIGINT 时：
  1. 停止接收新运行；
  2. 取消正在跑的运行，按进程组终止所有 Agent；
  3. 把状态记为已取消，然后退出。
- **和已有的 CLI 共存**：M2 直接调用执行机上已装的 CLI（D11）。validator 每次运行都会记录版本和二进制哈希，CLI 升级后，旧结论自动标为过期。如果这些 CLI 也供日常使用，有的升级脚本会在二进制运行时拒绝升级，运行期间的升级会被挡住。到 M5 可以改成托管安装。

---

## 14. 与 TokenSwitch 的衔接

### 14.1 在分层验证中的位置

| 层 | 内容 | 归属 | validator 的角色 |
|---|---|---|---|
| L0 合同完整性 | 加强审计；CI 测试分组从合同生成；跨仓检查 | Client/Router 仓库 CI | 无 |
| L1 漂移哨兵 | 新版本的请求形态签名；两端识别规则校验 | Client 仓库脚本 | 记录版本和二进制哈希，版本变化时触发复验（M4）；托管安装后做新版本预检（M5） |
| L2 受控回归 | 真实二进制 ＋ 回环上游 | Client 的 `cargo test`（定时 CI） | 无 |
| L3 重放二分 | capture → replay-bisect | Client 仓库脚本 | 可以提供 tap 采到的请求素材（M3 以后，只在本地） |
| **L4 真实客户端金丝雀** | 真实 CLI → 测试 Router → Client → 上游 | **validator** | 主职责：矩阵、场景、对账、回执，以及对外嵌入 |
| L5 生产观测 | 按客户端和版本汇总请求结果 | Router | 对账时读取请求日志；汇总本身在 Router 里做 |

### 14.2 合同对照与修改提案（M4）

**同步**：按 `contract_source_url` 拉取 Client 合同 JSON（公开仓库的 raw 地址），写入 `contract_entries`。字段只读，不做修改。

**对照**：用 (`providerType`, `client`, `protocol`) 把合同条目和格子对上。同一组合有多个版本的记录时，取 `verifiedAt` 最新的一条，并标出它和实测版本的差异。对照结果在管理端和公开输出里都能显示（SVG 加参数 `contract=1`）。

**提案**：从一次运行里导出 JSON，交给人审。导出格式必须满足 Client 仓库 `scripts/audit/audit-provider-client-compatibility.mjs` 的硬性校验（CI 强制），关键约束在表后逐条列出：

| 合同字段 | 来源 |
|---|---|
| `providerType`、`familyId` | 供应商配置；familyId 必须与 registry 里该 surface 的 create_allowed 绑定一致 |
| `client`、`clientVersion` | Agent 的 `client_family` 和检测到的版本 |
| `protocol`、`surface` | 协议；surface 按 Client 仓库 `agent-client-protocols.json` 的映射换算：messages 是 claude，responses 和 chat 是 codex，generateContent 是 gemini；审计会校验 protocol 与 surface、client 三者一致 |
| `capabilities` | 通过的场景对应的能力取并集（§6.7）。validator 的证据覆盖不到 `model_catalog`、`image_input`、`reasoning`，提案不得包含这三项，除非人另行补充证据 |
| `status` | 通过 → `supported`；部分通过 → `partial`；失败 → `known_issue`，最后由人决定 |
| `verificationLevel` | `live_verified`，前提是 D9 认可测试环境的实测 |
| `verifiedAt` | 运行日期 |
| `evidence` | 审计硬性要求：至少一条，每条必须是 Client 仓库 `docs/*.md` 中真实存在的小节引用（`doc` + 逐字匹配的 `heading`）。导出物附带生成好的脱敏证据小节 Markdown，由 C2 写入 Client 仓库 |
| `receipt` | `live_verified` 必填，同样是 Client 仓库内的小节引用，外加一句 `summary`；非 live 条目一律不得带 receipt。validator 本地的回执 JSON 本身不是合法的 receipt |
| `tests` | 审计硬性要求：非 `unsupported` 条目至少引用一个 Client `src` 下真实存在的测试函数，"不改动"不成立。怎么满足见 D16 |
| `publicLimitations`、`limitations` | 中英双语必填。publicLimitations 限 200 字符，不得含 URL、`@`、尖括号或 UUID 样式的字符串 |

审计还校验：条目身份按（familyId, surface, profileId, site, minClientVersion, protocol, client, clientVersion）唯一；`verifiedAt` 是合法日期；`clientVersion` 符合版本格式。导出器按这套规则先做本地预校验，通不过就不出库。

**回执**：每条格子结果一份，示意如下：

```json
{
  "schema": "tokenswitch-validator/receipt@1",
  "validator": { "version": "0.1.0", "commit": "…" },
  "environment": { "slug": "test", "router": { "version": "…", "commit": "…" } },
  "agent": { "key": "claude-code", "clientFamily": "claude-code", "version": "2.1.347",
             "binarySha256": "…", "protocol": "messages" },
  "provider": { "key": "devin", "providerType": "devin_oauth", "familyId": "family.devin_oauth" },
  "target": { "entry": "share_direct", "host": "<share>.<domain>", "shareId": "…", "model": "…" },
  "result": { "status": "pass", "startedAt": "2026-12-20T04:00:12Z", "durationMs": 25800 },
  "scenarios": [
    { "id": "basic", "status": "pass", "reason": "ok", "attempts": 1,
      "capabilities": ["basic_generation", "streaming"], "httpExchanges": 1 }
  ],
  "reconcile": { "status": "matched", "requestIds": ["…"],
                 "clientFamily": "claude-code", "clientVersion": "2.1.347" }
}
```

回执含目标主机和 Share ID，只在管理端提供，不公开。写进 Client 仓库的证据小节和 receipt 小节是脱敏版：只含客户端、版本、供应商类型、协议、结果、日期、两端 commit 和请求计数，不含主机、Share ID、Key、提示词和回答。全量回执的存放位置见 D10。

### 14.3 需要两个仓库配合的改动

| 编号 | 仓库 | 改动 | 必要性 |
|---|---|---|---|
| R1 | Router | `GET /v1/shares/{id}/request-logs` 接受 Owner 的 `share:read` API Token。可以照 `my_shares` 的写法，用 `require_user_email(…, "share:read")` | 对账的前提（M3） |
| R2 | Router | Share 直连的响应也带上 `x-tokenswitch-request-id` | 可选，能让对账精确到单个请求 |
| R3 | Router | 按 `client_family` / `client_version` / 结果做小时汇总（L5） | 和本工具相互独立 |
| C1 | Client | 把复验周期（60 天）写进合同 JSON，免得出现第三份副本 | 可选 |
| C2 | Client | 写一个脚本，读取 validator 导出的提案，把脱敏的证据与 receipt 小节写进 `docs/`，修改合同条目，并跑 `audit-provider-client-compatibility.mjs` 确认通过 | M4 之后 |

### 14.4 在 Router、Client 和文档站里嵌入

| 位置 | 怎么嵌 | 备注 |
|---|---|---|
| Router 的 `README.md`、`README_EN.md`；Client 的 `README.md`、`docs/README.en.md` | Markdown 图片，英文版加 `?lang=en` | 改动需你同意后提交 |
| 文档站 docs.tokenswitch.org（tokenswitch-docsify） | 新增一页"兼容矩阵"，放 Markdown 图片，并链接方法说明 | docsify 由浏览器直接取图，刷新即更新 |
| Router 前端：兼容性说明处、供应商或 Share 详情页 | 普通 `<img>` 或 §10.8 的组件，按 `providers=<providerType>` 筛列 | 现有的合同结论（"需复验"）和实测结果并排展示；列表页改用 JSON |
| Client Web：供应商编辑页 | `<img>`，按该供应商的 providerType 筛列 | Client 部署在用户自己的机器上，外链图片会让用户的浏览器直连 validator 域名。建议加一个开关，默认关闭 |

**核对结果**：Router（Next.js 16）和 Client（Vite + React 18）的代码里，都没有给普通页面设置 CSP；Client 只在一个账户页上设了。所以直接用 `<img>` 和 `<iframe>` 不会被拦。如果部署层（Cloudflare 或反代）另加了 CSP，需要在 `img-src`、`frame-src` 里放行 `https://validator.tokenswitch.org`。

---

## 15. 自身的验证策略

- **开发机**：只跑 `cargo check` 和 `cargo check --tests`，不启动服务，不跑测试。
- **单元测试**（随代码一起提交，在 GitHub Actions 上跑）：
  - 模板：切分、引号、丢行、路径校验、未知占位符；
  - 判定表：§6.8 的每一行至少一个用例；
  - 汇总规则、脱敏（原值和各个模式）；
  - `KeyUpdate` 的表单语义、协议的逗号分隔字段；
  - 迁移：在空库上执行；
  - 解析器：用 `tests/fixtures/` 里的真实样本。
- **渲染测试**：
  - 用固定数据渲染 SVG，和 `tests/golden/` 里的期望文件逐字比对；
  - 覆盖中英文、深浅色、紧凑布局、名字截断，以及名字里带 `<`、`&`、`"` 时的转义。
- **公开数据测试**：
  - 在配置和结果里埋入特征字符串：假的主机名、Share ID、Key、模型名、stderr 片段、备注；
  - 断言这些字符串不出现在任何公开输出里：SVG、徽章、JSON、公开页。
- **缓存测试**：
  - 同一 revision 返回同一个 ETag，带 `If-None-Match` 时返回 304；
  - revision 变化后 ETag 随之改变；
  - 未公开的环境和不存在的环境返回同样的 404 小图。
- **集成测试**（只在 CI 跑）：
  - 一个假的 Agent 脚本：输出预先写好的 stream-json，也会去读口令文件；
  - 一个本地假上游，用来测 tap：正常结束、流中断、429、500。
- **样本回归**：每个 CLI 每升级一个版本，就在执行机上采一组三个场景的输出，脱敏后放进 fixtures。
- **实测与嵌入验收**：只在执行机和线上实例上做，并且事先征得你同意：
  - 按 §16 的验收标准核对实测结论；
  - 在一个测试仓库的 README 里嵌入矩阵，跑完一轮后刷新 GitHub 页面，确认图片已更新；
  - 在 docsify 页面和一个 iframe 里各确认一次。

---

## 16. 里程碑

| 里程碑 | 交付 | 验收 |
|---|---|---|
| **M0 规划评审** | 本文；§18 的决定 | 待定事项都有结论 |
| **M1 骨架、配置与嵌入** | 数据库和迁移、认证（密码哈希）、种子数据；环境、Agent、供应商与目标的完整增删改；连接测试和环境检查；管理端矩阵（未运行、不适用、未配置三种状态）；矩阵快照、SVG 渲染（矩阵和徽章）、公开 JSON、ETag 与缓存头；资源内嵌；`/healthz`；CI（`ci.yml`：fmt、clippy、test）；`.gitignore` 和 README | `cargo check` 通过；CI 上测试通过，包括渲染、公开数据和缓存测试；所有配置都能在管理端完成；Key 不回显 |
| **M2 运行闭环与公开嵌入** | 执行引擎：计划、护栏、沙箱、模板、进程、Claude 和 Codex 解析器加通用解析、三个场景、判定、汇总、版本检测、脱敏；运行、取消和重启恢复；SSE 实时矩阵、抽屉、运行记录；公开页、实时嵌入页、方法说明页、嵌入对话框；TOTP、审计日志、限流、可信代理；准备 Router、Client 和文档站的嵌入改动（提交需你同意） | 在执行机上，Claude Code 和 Codex 对 Devin、CodeBuddy、WorkBuddy、OpenCode Zen 跑完三个场景，结论和人工核对一致；取消后 5 秒内所有子进程都已退出；重启后不残留"运行中"的记录；服务部署后，GitHub README 里的嵌入图在运行结束后刷新即更新；不过密码和 TOTP 进不了 `/admin` |
| **M3 诊断与对账** | tap 和 HTTP 交换、流终止检测、协议核对；Router 对账（依赖 R1）；协议基线行；OpenCode、Pi、Grok 的专用解析器；重试；历史和回归标记（管理端和 SVG）；从 Router 导入 Share；键盘导航 | 人为制造 429、500 和中断的流，分别归到正确的类；对账能识别出"请求落到了别的 Share" |
| **M4 自动化与合同衔接** | 调度器（定时运行、版本检查、到期复验）；Webhook；导出矩阵、回执和合同提案；同步合同，在管理端和 SVG 里显示对照；保留期清理和备份 | 定时运行连续一周无人值守；某格出现回归时能收到推送；导出的提案能直接交给人审 |
| **M5 扩展覆盖** | 变体行（Pi·messages/responses、OpenCode·messages）；agy、gemini-cli；更多供应商；托管安装和新版本预检；工具续聊、长输出等新场景 | 按测试账号到位的情况推进 |

每个里程碑拆成的具体步骤，以及进度记录，见 §19。

---

## 17. 风险

| 风险 | 影响 | 对策 |
|---|---|---|
| 消耗额度，触发 OAuth 类供应商的风控 | 账号被限流甚至封禁 | 用专用账号；每个目标串行，调用之间加间隔和抖动；设每日上限；默认不开定时；只跑选中的场景 |
| CLI 输出格式随版本变化 | 解析失败 | 只读稳定字段；解析失败记"无法判定"；每个版本留样本；有 tap 的 HTTP 证据兜底 |
| 模型不按指令回答 | 误判为失败 | 指令尽量简单，答案能机判；`answer_missing` 重试一次；保留原始回答 |
| CLI 自动更新或联网遥测 | 结果漂移，进程卡住 | 关掉自动更新；每次都记录版本 |
| 与日常使用的 CLI 冲突 | 运行期间 `upgrade.sh` 拒绝升级 | 运行时段可控；M5 改成托管安装 |
| 子进程残留 | 资源泄漏 | 进程组、超时，取消和结束后都统一清理 |
| 管理端公网可达 | 被攻破就等于执行机失守 | 密码加强制 TOTP；限速与锁定；审计。部署时要不要再加一层访问控制，由你决定 |
| 公开输出泄露内部信息 | 暴露测试 Share、Key 或上游细节 | 公开视图用白名单类型；有专门测试兜底；模型名默认不公开 |
| 密钥泄露（日志、导出、公开仓库） | 安全事故 | 脱敏、文件权限、不回显；仓库里不放配置和结果 |
| 第三方平台缓存嵌入图片 | "实时"失效 | `no-cache` + ETag；GitHub 可以 PURGE；会转存图片的平台改贴链接；常开页面用实时嵌入页 |
| 服务停机 | 所有嵌入图片同时裂图 | `/healthz` 可以接外部监控（§13.3） |
| 热门 README 带来大量请求 | 执行机负载升高 | 304 加渲染缓存；限流；调用方可以加 `max_age` |
| 嵌入地址被改坏 | 已发布的 README 出现裂图 | 路径和标识是对外契约；公开后锁定；不兼容的改动只加新路径 |
| 公开结论被误读 | 外部把"测试环境的失败"理解成产品不可用 | 标题写明环境；带图例和测试日期；方法说明页 |
| tap 改变了链路行为（WebSocket、http 地址被拒） | 误判 | 每个 Agent 可以单独关掉 tap；必要时对比直连和经 tap 的结果 |
| 测试环境不稳定（部署中、隧道断开） | 大量"无法判定" | 运行前先做健康检查，不通就整体终止；记录 Router 版本；"无法判定"不算失败 |
| 对账依赖 R1 | M3 推迟 | 对账是附加信息，不阻塞主流程 |
| 执行机磁盘 | 沙箱和输出越积越多 | 跑完即清理；设保留期；余量不足时拒绝新运行 |
| 测试账号不到位 | 列配不出来 | 矩阵如实显示"未配置"；公开视图默认隐藏未配置的列；首批只做有账号的供应商 |

---

## 18. 待确认事项

前一项是我的建议。你不回复的话，实现时就按建议来。

**S0.1 已确认（2026-12-17）**：实施授权为"所有需要选择的都自动选最优项"，D4–D16 全部按"建议"列执行，每行的最终选择即建议列内容。

| # | 问题 | 选项 | 建议 | 影响 |
|---|---|---|---|---|
| D4 | 测试账号和 Key | 在测试环境新建专用用户、专用 Share、限额 Key / 复用现有的 | 新建专用的 | M2 |
| D5 | 接入方式 | Share 直连为主 / 统一入口为主 | 直连为主；要测统一入口时另建一列 | M1 |
| D6 | 生产环境 | 只读（版本和健康状态）/ 允许手动发起推理 | 只读 | M1 |
| D7 | Router 对账接口 | 做 R1 / 不做对账 / 用浏览器 Session | 做 R1 | M3 |
| D8 | 预算和频率 | 每日调用上限、每个目标的间隔、定时频率 | 每天 400 次；15 秒间隔加抖动；每天跑 1 次，另加版本变化时触发 | M2 / M4 |
| D9 | 测试环境的实测算不算 `live_verified` | 算 / 新增一个验证级别 | 算，receipt 小节里记下环境和两端 commit | M4 |
| D10 | 回执放在哪 | 只放执行机本地 / 新建私有证据仓库 | 全量回执先放本地，需要时再建私有仓库。注意：合同的 `evidence` 和 `receipt` 按审计要求必须引用 Client 仓库 `docs/` 下的真实小节，所以脱敏版小节无论如何都要进 Client 仓库（§14.2），这条只决定全量回执放哪 | M4 |
| D11 | Agent 二进制来源 | 直接用执行机上的 CLI / 托管安装指定版本 | 先用执行机上的，M5 再做托管安装 | M2 / M5 |
| D12 | 首批覆盖 | 6 个 Agent × 6 个供应商 | 先做 Claude Code、Codex × Devin、CodeBuddy、WorkBuddy、OpenCode Zen；前提是 figode 上有这几家的测试账号 | M2 |
| D13 | 管理端两步验证 | 始终强制 / 可选 | 始终强制：首次登录改密后必须绑定 TOTP。部署方式不在本文范围，应用不假设前面还有别的访问控制 | M2 |
| D14 | 公开范围 | 公开哪些环境；是否公开模型名 | 只公开测试环境；不公开模型名 | M1 |
| D15 | 嵌入默认值 | 语言、深浅色、时区、允许哪些站点用 iframe 嵌入 | 中文、跟随系统、UTC+8、允许任何站点 | M1 |
| D16 | 合同条目的 `tests` 字段怎么满足 | 在 Client 加一个通用的实测证据回归测试供所有 validator 条目引用 / 逐组合在 Client 写专门的回归测试 / 人逐条指定现有测试 | 先加一个通用测试（校验合同条目引用的证据与 receipt 小节结构完整），有专门回归测试的组合再换专门的 | M4 |

D1–D3 原来是部署拓扑、运行用户和构建发布，v4 起不在本文范围，编号不再使用。

---

## 19. 实现步骤与进度

**怎么用这一节**
- 步骤按建议的实施顺序排列，编号是 `S<阶段>.<序号>`。阶段 1–5 对应 M1–M5，阶段 0 是开工前的准备。
- 每一步做完后，代码都能编译（`cargo check --tests` 通过），仓库始终可用。
- 每完成一步，就在这一步打勾：把 `[ ]` 改成 `[x]`，在标题行末尾写上完成日期；如果这一步的改动已经提交，再加上 commit 短哈希。例如：
  `- [x] **S1.2 数据库与迁移** — 2026-12-18 · a1b2c3d`
- 只有"完成标准"全部满足才打勾。
  - 做了一部分：不打勾，可以在这一步下面加一行"进展：…"。
  - 被卡住：不打勾，在标题行末尾写"阻塞：原因"。
- 这一节是进度的唯一记录处。§16 只描述各里程碑的交付和验收，不重复打勾。
- 步骤有增删或拆分时，直接改这一节，并在附录 D 记一行。
- 两种标记：
  - 【需你同意】：要在执行机或线上动真东西，开始前先征得你同意。
  - 【你】：需要你本人操作，或者由你授权。
- 开发机上只做编译检查。单元测试随代码一起写好，推送后在 GitHub Actions 里执行；CI 结果由你反馈。

### 阶段 0：开工准备

- [x] **S0.1 确认待定事项**
  - 内容：§18 的 D4–D16 逐项给出最终选择；没有回复的按建议执行，并在表里注明"按建议"。
  - 完成标准：§18 每一行都有最终选择。
- [x] **S0.2 仓库初始化** — 2026-12-18 · 31755ea
  - 内容：`.gitignore`（`target/`、`data/`、`*.db`）、`LICENSE`（MIT，与 `Cargo.toml` 一致）、README 骨架。
  - 完成标准：文件齐全；`cargo check` 通过。首次提交在你同意后进行。
- [ ] **S0.3 测试账号与 Key【你】**
  - 内容：在测试环境建一个专用用户；在 figode 上给首批四个供应商（Devin、CodeBuddy、WorkBuddy、OpenCode Zen）各开一个测试 Share；生成限额 Key 和一个 `share:read` Token（D4）。
  - 完成标准：拿到每个 Share 的直连地址、Share ID 和 Key。S0.4 的冒烟依赖这些 Key。
- [ ] **S0.4 执行机盘点与 CLI 冒烟**
  - 内容：
    - 在执行机上逐 CLI 核对 `--version` 与附录 A；版本不一致的更新附录 A，并重核 `--help` 里模板依赖的标志。
    - 每个 CLI 用测试 Share 手工跑一次最小无头调用（"Reply with OK" 级别），pi 排第一：参考机上 pi 的用户级 `models.json` 有 schema 报错，需要确认沙箱注入配置后不受影响。§7 标"待实测"的项在这次冒烟中逐一定稿，模板随之修正。
    - 留存每个 CLI 的输出样本，脱敏后作为 fixtures 种子（§15）。
  - 依赖：S0.3
  - 完成标准：六个 CLI 的最小调用输出样本齐全；§7 不再有"待实测"项；模板与真实输出的偏差已修正。

### 阶段 1：骨架、配置与嵌入（M1）

- [x] **S1.1 依赖与程序骨架** — 2026-12-18 · 31755ea
  - 内容：
    - 补齐依赖（附录 C）。
    - `main.rs`：命令行参数和环境变量、tracing、`AppState`、axum 路由骨架、`/healthz`、优雅退出。
  - 依赖：S0.2
  - 完成标准：`cargo check` 通过。
- [x] **S1.2 数据库与迁移** — 2026-12-18 · 31755ea
  - 内容：
    - `migrations/0001_init.sql`：§5 的全部表和索引。
    - `db.rs`：连接参数（WAL、外键、busy_timeout）、按 `user_version` 执行迁移、`spawn_blocking` 封装。
    - 权限：数据目录 0700，数据库文件 0600。
  - 依赖：S1.1
  - 完成标准：`cargo check --tests` 通过；迁移测试已写，覆盖空库迁移和重复启动不重复执行。
- [x] **S1.3 领域模型** — 2026-12-18 · 31755ea
  - 内容：
    - 按附录 C 调整 `models.rs`。
    - 各枚举与字符串互转，并带中英文说明。
    - 公开视图类型的骨架（§10.5）。
  - 依赖：S1.2
  - 完成标准：`cargo check --tests` 通过；枚举往返转换的测试已写。
- [x] **S1.4 数据访问与 revision** — 2026-12-18 · 4f6c852
  - 内容：
    - 环境、Agent、供应商、目标的增删改查。
    - revision 维护：按 §5 的规则，在同一事务里加 1。
    - 每格最新结果的查询。
    - Key 字段的保持、替换、清除（`KeyUpdate`）。
  - 依赖：S1.3
  - 完成标准：`cargo check --tests` 通过；revision 规则和 `KeyUpdate` 的测试已写。
- [x] **S1.5 种子数据** — 2026-12-18 · 31755ea
  - 内容：`seed.rs`：6 个 Agent 预设（附录 B）和 6 个供应商预设（§8.1），只在空库时写入。
  - 依赖：S1.4
  - 完成标准：`cargo check --tests` 通过；测试已写，覆盖空库写入和非空库不覆盖。
- [x] **S1.6 认证** — 2026-12-18
  - 内容：
    - 密码用 argon2id 哈希。初始密码生成到 `data/admin-password`，首次登录强制改密。
    - 会话，Cookie 用 `__Host-tsv_session`。
    - 登录限速、Origin 校验。
    - `/admin` 鉴权中间件；htmx 请求未登录时返回 `HX-Redirect`。
  - 依赖：S1.4
  - 完成标准：`cargo check --tests` 通过；限速、Origin 校验、Cookie 属性的测试已写。
- [x] **S1.7 管理端外壳与静态资源** — 2026-12-18
  - 内容：
    - 模板 `base.html`、`login.html`。
    - `app.css`：§9.8 的变量和组件。
    - `app.js`：抽屉、Toast、确认对话框。
    - 资源内嵌及其缓存头；管理端安全响应头。
  - 依赖：S1.6
  - 完成标准：`cargo check` 通过。
- [ ] **S1.8 模板引擎**
  - 内容：`runner/template.rs` 实现 §6.4 的全部规则：占位符、参数切分与引号、丢行、环境变量段、文件段与路径校验、未知占位符报错。
  - 依赖：S1.3
  - 完成标准：`cargo check --tests` 通过；§6.4 每条规则至少一个测试。
- [x] **S1.9 设置页：环境** — 2026-12-18
  - 内容：
    - 列表、新建、编辑。
    - 删除：用 `<dialog>` 确认，写明会级联删掉多少条结果。
    - slug 校验，公开后锁定；公开开关和中英文标题。
    - "检查"按钮：读取 `/v1/admin/version` 和 `/v1/healthz`。
  - 依赖：S1.7
  - 完成标准：`cargo check --tests` 通过；表单解析的测试已写。
- [x] **S1.10 设置页：Agent** — 2026-12-18
  - 内容：
    - 列表、编辑；启用和公开开关；复制为新行；恢复预设。
    - 四段模板的编辑，保存时校验，渲染预览。
  - 依赖：S1.8、S1.9
  - 完成标准：`cargo check --tests` 通过。
- [x] **S1.11 设置页：供应商与目标** — 2026-12-18
  - 内容：
    - 列表、编辑；英文名；公开开关。
    - 每个环境一张目标卡片：Base URL、Key、Share ID、协议与模型（勾了协议必须填模型）、最小间隔。
    - 测试连接：`GET /v1/models`。
  - 依赖：S1.9
  - 完成标准：`cargo check --tests` 通过；"勾了协议必须填模型"的校验测试已写。
- [x] **S1.12 设置页：通用** — 2026-12-18
  - 内容：§5 settings 表里与运行、保留、嵌入相关的键。
  - 依赖：S1.9
  - 完成标准：`cargo check` 通过。
- [x] **S1.13 矩阵快照** — 2026-12-18
  - 内容：`matrix.rs`：
    - 行、列和格子的展示状态（未运行、不适用、未配置）；
    - 过期和回归的判定；
    - 公开视图，只含白名单字段。
  - 依赖：S1.4
  - 完成标准：`cargo check --tests` 通过；适用性判定（§3.2）和公开白名单的测试已写。
- [x] **S1.14 管理端矩阵页** — 2026-12-18
  - 内容：模板 `admin/matrix.html`、`partials/cell.html`；行头和列头、筛选标签、计数、环境切换。
  - 依赖：S1.7、S1.13
  - 完成标准：`cargo check` 通过。
- [x] **S1.15 SVG 渲染** — 2026-12-18
  - 内容：
    - `embed/{layout,text_width}.rs`；模板 `matrix.svg`、`badge.svg`、`error.svg`。
    - 覆盖 §10.3 的要求：中英文、深浅色、紧凑布局、卡片底、名字截断、XML 转义。
  - 依赖：S1.13
  - 完成标准：`cargo check --tests` 通过；`tests/golden/` 里的期望文件和比对测试已写。
- [x] **S1.16 公开嵌入接口与 JSON** — 2026-12-18
  - 内容：
    - 接口：`/matrix.svg`、`/embed/{env}/matrix.svg`、两种徽章、`/api/v1/{env}/matrix.json`。
    - 参数解析及数量和长度上限。
    - 缓存：`no-cache`、ETag、304、`max_age`；渲染缓存。
    - CORS 头，以及 SVG 的 CSP。
    - 环境未公开或不存在时，返回 404 小图。
  - 依赖：S1.15
  - 完成标准：`cargo check --tests` 通过；缓存测试和公开数据测试（§15）已写。
- [ ] **S1.17 CI**
  - 内容：`.github/workflows/ci.yml`：fmt、clippy（`-D warnings`）、test。
  - 依赖：S1.1
  - 完成标准：文件已写好。推送需你同意；CI 结果由你反馈，我不轮询。
- [ ] **S1.18 README（M1 部分）**
  - 内容：构建方法、本地运行参数、配置流程、嵌入示例。
  - 依赖：S1.16
  - 完成标准：README 覆盖 M1 的全部功能。
- [ ] **S1.19 M1 验收**
  - 内容：对照 §16 里 M1 的验收标准逐条自查。
  - 依赖：S1.1–S1.18
  - 完成标准：自查全部通过；CI 结果由你确认。

### 阶段 2：运行闭环与公开嵌入（M2）

- [ ] **S2.1 沙箱与进程执行**
  - 内容：
    - `sandbox.rs`：目录结构、权限、清理策略（§6.3）。
    - `exec.rs`：进程组、超时、取消、输出上限、收尾清理（§6.5）。
  - 依赖：S1.8
  - 完成标准：`cargo check --tests` 通过；超时和取消的测试已写（用 `sleep` 之类的假命令，只在 CI 执行）。
- [ ] **S2.2 输出解析（首批）**
  - 内容：`parse.rs`：`claude_stream_json`、`codex_jsonl`、`generic_json`、`plain_text`（§6.6）。
  - 依赖：S1.3
  - 完成标准：`cargo check --tests` 通过；基于合成样本的测试已写。真实样本在 S2.13 采集后补上。
- [ ] **S2.3 场景、判定、汇总与脱敏**
  - 内容：
    - `scenarios.rs`：三个场景、随机值生成、答案匹配前的规范化。
    - `judge.rs`：§6.8 的判定表、重试、§3.3 的汇总规则。
    - `redact.rs`：§6.11 的脱敏。
  - 依赖：S2.2
  - 完成标准：`cargo check --tests` 通过；判定表每一行一个测试；脱敏测试已写。
- [ ] **S2.4 版本检测**
  - 内容：
    - `version.rs`：解析 `--version` 输出、计算 sha256、写入 `agent_versions`。
    - Agent 设置页的"检测版本"按钮。
  - 依赖：S2.1
  - 完成标准：`cargo check --tests` 通过；版本号解析的测试已写。
- [ ] **S2.5 运行编排与护栏**
  - 内容：`plan.rs` 和 `runner/mod.rs`，实现 §6.1 和 §6.2：
    - 范围展开、交错排序；
    - 全局、每个目标、每个 Agent 三级并发约束；最小间隔加抖动；
    - 预算、总开关、只读环境、磁盘余量；
    - 运行前健康检查；
    - 取消、启动恢复、优雅退出。
  - 依赖：S2.1、S2.3、S2.4
  - 完成标准：`cargo check --tests` 通过；范围展开、排序、预算的测试已写。
- [ ] **S2.6 运行接口与运行记录**
  - 内容：
    - `POST /admin/runs`。
    - 运行面板：范围、场景、预计调用次数。
    - 按行、按列、按格运行；取消。
    - 运行列表；运行详情，包括"相比上一次的变化"。
  - 依赖：S2.5、S1.14
  - 完成标准：`cargo check` 通过。
- [ ] **S2.7 SSE 实时推送**
  - 内容：
    - `/admin/events`：§9.7 的全部事件、心跳；订阅落后（Lagged）时让页面整页刷新。
    - `app.js` 收到事件后按 id 替换元素。
  - 依赖：S2.6
  - 完成标准：`cargo check` 通过。
- [ ] **S2.8 格子详情抽屉**
  - 内容：抽屉片段、各场景明细、命令和输出的折叠区、最近 20 次历史、复制诊断信息、回执 JSON。
  - 依赖：S2.6
  - 完成标准：`cargo check` 通过；"回执里不含 Key"的测试已写。
- [ ] **S2.9 公开页与方法说明页**
  - 内容：
    - `/`。
    - `/m/{env}`：只读矩阵和抽屉；带 `?since=` 轮询，没变化时返回 204。
    - `/about`：中英文方法说明。
    - `robots.txt`、`favicon.svg`。
  - 依赖：S1.16
  - 完成标准：`cargo check --tests` 通过；"公开页不含禁止字段"的测试已写。
- [ ] **S2.10 实时嵌入页与嵌入对话框**
  - 内容：
    - `/embed/{env}/live` 和 `public.js`：带 ETag 轮询；按设置输出 `frame-ancestors`（§10.6）。
    - 管理端嵌入对话框：选项、预览、五种嵌入代码一键复制（§9.4）。
  - 依赖：S2.9
  - 完成标准：`cargo check` 通过。
- [ ] **S2.11 安全加固**
  - 内容：§12 里尚未实现的部分：
    - TOTP：绑定、二维码、校验；首次改密后强制绑定（D13）。
    - 审计日志和"设置 › 安全"页。
    - 全局登录锁定。
    - 公开接口限流；可信代理和客户端 IP 头（§13.2）。
    - HSTS 等响应头。
  - 依赖：S1.6
  - 完成标准：`cargo check --tests` 通过；TOTP 校验、强制绑定、限流、可信代理的测试已写。
- [ ] **S2.12 部署上线【你】**
  - 内容：你按自己的方式把服务部署到 `https://validator.tokenswitch.org`。怎么部署不在本文范围；应用对部署环境的要求见 §13.1，运行参数见 §13.2。
  - 依赖：S2.1–S2.11
  - 完成标准：`https://validator.tokenswitch.org/healthz` 能访问；首次登录已改密并绑定 TOTP。
- [ ] **S2.13 首轮实测与样本采集【需你同意】**
  - 内容：
    - 配好测试环境，以及四个供应商的目标。
    - Claude Code 和 Codex 各跑三个场景，结论与人工核对。
    - 采集各 CLI 的输出样本，脱敏后放进 `tests/fixtures/`（S0.4 的种子样本在这里补齐成体系）。
  - 依赖：S2.12、S0.3、S0.4
  - 完成标准：Claude Code 和 Codex 对四个供应商的三个场景都已跑完，结论与人工核对一致；样本已放进 `tests/fixtures/`。
- [ ] **S2.14 嵌入验收【需你同意】**
  - 内容：
    - 在三个地方嵌入矩阵：一个测试仓库的 README、一个 docsify 页面、一个 iframe。
    - 跑一轮之后刷新，确认三处都已更新。
    - 抽查线上的公开输出，确认不含禁止字段。
  - 依赖：S2.13
  - 完成标准：三处都确认已更新；抽查没有发现禁止字段。
- [ ] **S2.15 跨仓嵌入改动【提交需你同意】**
  - 内容（§14.4）：
    - Router 和 Client 的 README（中英文）。
    - 文档站的"兼容矩阵"页。
    - Router 和 Client 前端的嵌入方案。
  - 依赖：S2.14
  - 完成标准：各仓库的改动已准备好，等你审阅。
- [ ] **S2.16 M2 验收【需你同意】**
  - 内容：对照 §16 里 M2 的验收标准逐条检查。S2.13 和 S2.14 没覆盖的几条，在执行机上补测：
    - 运行中途取消，5 秒内所有子进程都已退出；
    - 运行中重启服务，重启后不残留"运行中"的记录；
    - 密码和 TOTP 少过任何一关，都进不了 `/admin`。
  - 依赖：S2.1–S2.15
  - 完成标准：§16 里 M2 的验收标准全部满足。

### 阶段 3：诊断与对账（M3）

- [ ] **S3.1 tap**
  - 内容：`tap.rs`（§6.12）：转发、SSE 终止检测、协议核对、写入 `http_exchanges`；每个 Agent 可以单独关闭。
  - 依赖：S2.5
  - 完成标准：`cargo check --tests` 通过；用本地假上游的测试已写，覆盖正常结束、流中断、429 和 500。
- [ ] **S3.2 判定接入 HTTP 证据**
  - 内容：判定时优先采用 tap 的记录；从 Router 源码整理 `x-tokenswitch-error-code` 的映射表。
  - 依赖：S3.1
  - 完成标准：`cargo check --tests` 通过；映射表的测试已写。
- [ ] **S3.3 专用解析器**
  - 内容：`opencode_json`、`pi_json`、`grok_json`，基于 S2.13 采集的样本。
  - 依赖：S2.13
  - 完成标准：`cargo check --tests` 通过；基于样本的测试已写。
- [ ] **S3.4 Router 改动 R1【需你同意】**
  - 内容：在 Router 仓库，让 `GET /v1/shares/{id}/request-logs` 接受 Owner 的 `share:read` Token（§14.3）。
  - 依赖：无
  - 完成标准：Router 的改动和测试已写好，并按 Router 仓库的流程提交。
- [ ] **S3.5 对账**
  - 内容：`reconcile.rs`（§6.13）：延迟轮询、各核对项、结论展示、token 用量统计。
  - 依赖：S3.1、S3.4
  - 完成标准：`cargo check --tests` 通过；核对逻辑的测试已写。
- [ ] **S3.6 协议基线行**
  - 内容（§6.14）：`probe.rs`；矩阵顶部的基线行；目标设置里的"协议探测"。
  - 依赖：S3.1
  - 完成标准：`cargo check` 通过。
- [ ] **S3.7 历史与回归**
  - 内容：回归标记，管理端和 SVG 都要有；运行详情里的变化列表。
  - 依赖：S2.6
  - 完成标准：`cargo check --tests` 通过；回归判定的测试已写。
- [ ] **S3.8 从 Router 导入 Share**
  - 内容：确认 `/v1/me/shares` 的返回字段，做导入界面。
  - 依赖：S1.11
  - 完成标准：`cargo check` 通过。
- [ ] **S3.9 键盘导航**
  - 内容：矩阵里用方向键在格子间移动（roving tabindex）；抽屉的焦点管理。
  - 依赖：S2.8
  - 完成标准：`cargo check` 通过。
- [ ] **S3.10 M3 验收【需你同意】**
  - 内容：
    - 在执行机上人为制造 429、500 和中断的流，检查归类是否正确。
    - 人为把目标配到别的 Share，检查对账能否发现。
  - 依赖：S3.1–S3.9
  - 完成标准：§16 里 M3 的验收标准全部满足。

### 阶段 4：自动化与合同衔接（M4）

- [ ] **S4.1 调度器**
  - 内容：定时运行、版本检查、到期复验、版本变化后自动复验。
  - 依赖：S2.5
  - 完成标准：`cargo check --tests` 通过；时间计算的测试已写。
- [ ] **S4.2 Webhook**
  - 内容：出现回归、登录被锁定、长时间没有运行时推送。
  - 依赖：S4.1
  - 完成标准：`cargo check` 通过；"推送内容不含 Key"的测试已写。
- [ ] **S4.3 导出**
  - 内容：矩阵（CSV、JSON、Markdown）、回执、合同修改提案（§14.2）。
  - 依赖：S2.8
  - 完成标准：`cargo check --tests` 通过；提案字段映射的测试已写。
- [ ] **S4.4 合同同步与对照**
  - 内容：拉取合同，写入 `contract_entries`；在管理端和 SVG（`contract=1`）里显示对照结果。
  - 依赖：S4.3
  - 完成标准：`cargo check --tests` 通过；对照规则的测试已写。
- [ ] **S4.5 保留期清理与备份**
  - 内容：清理过期的 artifacts 和沙箱；每天 `VACUUM INTO` 一份备份，落盘后立即 chmod 0600（`VACUUM INTO` 不继承源库权限，§13.3），保留 7 份。
  - 依赖：S2.5
  - 完成标准：`cargo check --tests` 通过；"备份文件权限为 0600、备份目录权限为 0700"的测试已写。
- [ ] **S4.6 M4 验收【需你同意】**
  - 内容：
    - 打开定时运行，无人值守跑一周。
    - 人为制造一次回归，确认收到推送。
    - 导出一份合同修改提案交你审。
  - 依赖：S4.1–S4.5
  - 完成标准：§16 里 M4 的验收标准全部满足。

### 阶段 5：扩展覆盖（M5）

阶段 5 的步骤开工前，先在这里补上"内容、依赖、完成标准"。

- [ ] **S5.1 变体行**：Pi·messages、Pi·responses、OpenCode·messages。
- [ ] **S5.2 新 Agent**：agy、gemini-cli，包括安装和无头参数调研。
- [ ] **S5.3 新供应商**：按测试账号到位的情况逐个加。
- [ ] **S5.4 托管安装与新版本预检**（D11）。
- [ ] **S5.5 新场景**：工具续聊、长输出。

---

## 附录 A：CLI 参数速查

以下是执行机上各 CLI 的 `--help` 结果（2026-12-17）。

| CLI（版本） | 无头运行 | 输出格式 | 续聊 | 其他 |
|---|---|---|---|---|
| claude 2.1.347 | `-p` | `--output-format stream-json`（必须同时加 `--verbose`） | `-c` / `--continue` | `--allowedTools`、`--max-turns`、`--model` |
| codex 0.177.4 | `codex exec` | `--json` | `codex exec resume [SESSION_ID] [PROMPT]`，或用 `--last` | `--skip-git-repo-check`、`-s` / `--sandbox`、`-m` |
| opencode 1.19.5 | `opencode run` | `--format json` | `-c` / `--continue` | `-m provider/model`、`--auto` |
| pi 1.7.0 | `-p` / `--print` | `--mode text\|json\|rpc` | `-c` / `--continue` | `--provider`、`--model`、`--no-tools`；内置工具有 read、bash、edit、write |
| codebuddy 2.191.3 | `-p` | `--output-format text\|json\|stream-json` | `-c` / `--continue` | `--model`、`--tools`、`--allowedTools`、`-y` |
| grok 1.0.92 | `-p` / `--single` | `--output-format plain\|json\|streaming-json\|streaming-messages-json` | `-c` / `--continue` | `-m`、`--max-turns`、`--sandbox`、`--allowed-tools`、`--disallowed-tools` |

执行机上还装了 agy（antigravity-cli）和 devin。无头参数已在执行机确认（2026-12-17）：agy 有 `-p`/`--print`、`--output-format text|json|stream-json`、`-c`/`--continue`、`--model`、`--print-timeout`；devin 有 `-p`/`--print` 非交互模式，未信任目录下需加 `--respect-workspace-trust false`。

---

## 附录 B：预设模板全文

所有模板都要先在执行机上实测，再写进 `seed.rs`。

### Claude Code（messages，`claude_stream_json`）

```text
# 环境变量
ANTHROPIC_BASE_URL={{base_url}}
ANTHROPIC_AUTH_TOKEN={{api_key}}
ANTHROPIC_MODEL={{model}}
ANTHROPIC_DEFAULT_HAIKU_MODEL={{model}}
CLAUDE_CODE_SUBAGENT_MODEL={{model}}
DISABLE_AUTOUPDATER=1
DISABLE_TELEMETRY=1
CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1

# 参数
-p {{prompt}}
--output-format stream-json
--verbose
--model {{model}}
--allowedTools Read
--max-turns 6

# 续聊参数
--continue
-p {{prompt}}
--output-format stream-json
--verbose
--model {{model}}
--allowedTools Read
--max-turns 6
```

### Codex（responses，`codex_jsonl`）

```text
# 环境变量
CODEX_HOME={{home}}/.codex
TOKENSWITCH_API_KEY={{api_key}}

# 文件
@@ ~/.codex/config.toml
model_provider = "tokenswitch"
model = "{{model}}"

[model_providers.tokenswitch]
name = "TokenSwitch"
base_url = "{{openai_base_url}}"
env_key = "TOKENSWITCH_API_KEY"
wire_api = "responses"

# 参数
exec
--json
--skip-git-repo-check
--sandbox read-only
--model {{model}}
{{prompt}}

# 续聊参数（待实测：--json 放在 resume 前后是否都生效）
exec
--json
--skip-git-repo-check
--sandbox read-only
--model {{model}}
resume
--last
{{prompt}}
```

### OpenCode（chat，先用 `generic_json`）

```text
# 环境变量
TOKENSWITCH_API_KEY={{api_key}}

# 文件
@@ ~/.config/opencode/opencode.json
{
  "$schema": "https://opencode.ai/config.json",
  "autoupdate": false,
  "provider": {
    "tokenswitch": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "TokenSwitch",
      "options": {
        "baseURL": "{{openai_base_url}}",
        "apiKey": "{env:TOKENSWITCH_API_KEY}"
      },
      "models": { "{{model}}": { "name": "{{model}}" } }
    }
  }
}

# 参数
run
--format json
--model tokenswitch/{{model}}
{{prompt}}

# 续聊参数
run
--continue
--format json
--model tokenswitch/{{model}}
{{prompt}}
```

### Pi（chat，先用 `generic_json`）

```text
# 环境变量
PI_CODING_AGENT_DIR={{home}}/.pi/agent
PI_API_KEY={{api_key}}

# 文件
@@ ~/.pi/agent/models.json
{
  "providers": {
    "tokenswitch": {
      "baseUrl": "{{openai_base_url}}",
      "api": "openai-completions",
      "apiKey": "PI_API_KEY",
      "models": [ { "id": "{{model}}" } ]
    }
  }
}

# 参数
--print
--mode json
--provider tokenswitch
--model {{model}}
{{prompt}}

# 续聊参数
--continue
--print
--mode json
--provider tokenswitch
--model {{model}}
{{prompt}}
```

变体：messages 版把 `api` 换成 Anthropic 类型，responses 版换成 `openai-responses`。对应的 `baseUrl` 写法待实测。

### CodeBuddy（chat，`claude_stream_json`）

```text
# 环境变量
CODEBUDDY_BASE_URL={{openai_base_url}}
CODEBUDDY_API_KEY={{api_key}}
# 官方为隔离沙箱准备的进程级开关；validator 的沙箱正是隔离环境，工具已限成 Read
CODEBUDDY_IS_SANDBOX=1

# 参数
-p {{prompt}}
--output-format stream-json
--model {{model}}
--tools Read

# 续聊参数
-c
-p {{prompt}}
--output-format stream-json
--model {{model}}
--tools Read
```

### Grok（responses，先用 `generic_json`）

```text
# 环境变量
GROK_MODELS_BASE_URL={{openai_base_url}}
XAI_API_KEY={{api_key}}
GROK_DEFAULT_MODEL={{model}}

# 参数
-p {{prompt}}
--output-format streaming-json
--model {{model}}
--max-turns 6

# 续聊参数
-c
-p {{prompt}}
--output-format streaming-json
--model {{model}}
--max-turns 6
```

---

## 附录 C：现有脚手架与调整项

| 文件 | 现状 | 实现时的调整 |
|---|---|---|
| `Cargo.toml` | axum 0.8、askama 0.16、rusqlite 0.32（bundled）、reqwest 0.12（rustls）、tokio、clap、chrono、uuid、regex、subtle、tempfile、tokio-stream、tracing 等；release 配置为 `lto = "thin"`、`strip` | 加 `sha2`（二进制哈希、ETag）、`rand`（会话、口令、tap token）、`argon2`（密码哈希）、`hmac` 和 `sha1`（TOTP）、`qrcode`（TOTP 二维码，直接输出 SVG） |
| `Cargo.lock` | 已经 `cargo fetch` 过 | 随首次提交一起入库（这是应用，不是库） |
| `src/main.rs` | 空的 `fn main() {}` | M1 重写 |
| `src/models.rs` | 草稿：`Protocol`、`OutputFormat`、`Scenario`、`CellStatus`、`StepStatus`、`RunStatus`、`Environment`、`Agent`、`Provider`、`Target`、`Run`、`CellResult`、`ScenarioResult`、`Settings`、`KeyUpdate` | 按 §5 补字段：<br>• Environment：`slug`、`read_token`、`allow_inference`、`public`、`public_title`、`public_title_en`、`revision`<br>• Agent：`client_family`、`router_agent_key`、`use_tap`、`public`、`preset_key`、`last_binary_sha256`<br>• Provider：`name_en`、`provider_type`、`icon`、`public`<br>• Target：`share_id`、`min_interval_secs`<br>• 结果：补快照、对账和原因码字段<br>另外：新增公开视图类型（§10.5）；`CellStatus::Error` 的文案改成"无法判定"；`StepStatus` 补上"已取消"；`OutputFormat` 以后再加专用格式 |
| `assets/htmx.min.js` | htmx 2.0.4，sha256 前缀 `e209dda5c8235479` | 不变 |
| `assets/icons/*.svg` | claude-code、codex、codebuddy、workbuddy、devin，从 Router 文档目录复制 | 缺 opencode、pi、grok，先用名字首字母代替 |
| `src/web/`、`src/runner/`、`templates/` | 只有空目录 | 按 §4.4 补齐 |

---

## 附录 D：文档变更记录

| 版本 | 日期 | 变化 |
|---|---|---|
| v1 | 2026-12-17 | 初版：背景、架构、数据模型、执行引擎、界面、安全、部署、与 TokenSwitch 的衔接、里程碑、风险、待定事项 |
| v2 | 2026-12-17 | 部署在 `validator.tokenswitch.org`；新增 §10 公开访问与 SVG 嵌入；管理端移到 `/admin` 下，加三层保护；部署改为 Cloudflare Tunnel；新增 D13–D15 |
| v3 | 2026-12-17 | 确认 tokenswitch.org 托管在 Cloudflare；新增 §19 实现步骤与进度，以及打勾规则；§16 不再单独列任务清单 |
| v4 | 2026-12-17 | 部署方式移出本文范围：删掉 Cloudflare Tunnel 与 Access、拓扑方案、systemd、发布流水线和 `deploy/`；§13 改为"运行与维护"，只写应用对部署环境的要求、运行参数和日常维护；删掉 D1–D3，D13 改为"管理端两步验证"；§19 的部署步骤换成一步由你完成的"部署上线"，阶段 2 重新编号，删掉 S5.6 |
| v5 | 2026-12-17 | 评审修订：§1.2 覆盖数字改为可复现口径（202 个组合、覆盖 6.9%）；§5 `router_agent_key` 注释补齐 codebuddy、workbuddy；§6.13 对账增加"待确认"状态与最长 30 分钟的重查节奏，不再把日志未到当证据；§7 与附录 A/B 按执行机实测更新（pi 的 `-p` 已确认、codebuddy 加 `CODEBUDDY_IS_SANDBOX=1`、agy 与 devin 无头参数补测）；§12/§13.3/S4.5 修正备份权限（`VACUUM INTO` 不继承源库 0600，落盘后必须 chmod）；§14.2 按 Client 审计脚本重写提案字段，改写 D9/D10、新增 D16；§19 新增 S0.4 执行机盘点与 CLI 冒烟 |
