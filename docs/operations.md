# Validator 运行、发布与恢复

## 首次运行

默认监听 `127.0.0.1:8790`。只在受控本机使用免密模式。远程监听要求已有密码或启动时提供至少 8 个字符的密码。反向代理会让回环端口也可能对外可达，代理前先启用认证、配置 TLS、限制后台访问来源，保留原 Host 和端口，关闭 SSE 缓冲。可将 `TSV_ADMIN_PASSWORD` 放入仅服务账户可读的环境文件。首次写入后以数据库为准。修改密码会使其他会话失效，重启会让所有会话失效。

默认数据目录为运行账户的 `$HOME/.tokenswitch-validator`。优先级为 `--data-dir` > `TSV_DATA_DIR` > 默认值。旧版 `./data` 不会自动迁移。如果当前工作目录有 `data/validator.db`、默认库尚不存在且没有显式指定目录，服务将拒绝启动。可用 `--data-dir ./data` 继续使用原库。需要全新实例时显式指定 `--data-dir "$HOME/.tokenswitch-validator"`。升级前请停服备份，显式指定旧目录的绝对路径，或将整个旧目录迁入尚不存在的新路径。切换到空目录会创建新库，原管理员密码和 Router 配置不会随之加载。目录包含设备密钥、Router 会话、用户令牌、原始执行输出和备份。不要将该目录设为静态文件根目录，勿把原始产物附在工单里。同一目录只启动一个实例。

1. 在「供应商」添加 Router。导入只使用本次提供的密码登录。若无法取回推理凭据，先在 Router 侧核对凭据和权限。同步不会重置用户默认 Token。
2. 核对目录报告中的跳过项、授权、协议与模型。选定 Share 后固定绑定。撤权或消失后暂停该目标，保留历史。切换地址或账号需重新连接，先导出和保留旧库。删除环境可能级联删除历史。
3. 在「Agents CLI」登记执行机并扫描。推荐低权限专用 SSH 用户和预先核验的 known_hosts。设置 `TSV_STRICT_SSH=1` 后拒绝未知主机。默认使用 accept-new。首台发现的机器保留绑定，手工禁用的 CLI 不随扫描自动开启。
4. 保持自动调度关闭，单独打开环境的推理授权。先选一格手工验证。检查 CLI、HTTP 和 Router 日志各自的证据，最后才按需发布。新建环境默认私有且推理关闭，既有环境保留原开关。
5. 从独立浏览器核对首页、状态、JSON、SVG 和两份 Markdown。环境、Agent、供应商都需公开。公开报告只使用原始配置。旧历史缺少执行快照时保留在运行记录，当前格子等待复测。

## 怎样解读结果

- 兼容矩阵记录 Agent 通过指定 Share 直连执行的场景。Codex 的 Chat 和 Responses 单独判读。请求成功不能证明工具执行或多轮续聊成功。版本和摘要变更会提示过期。未获取 Router 版本时不据此推断变化。
- 对账使用执行时的客户端身份。精确请求 ID 比时间窗匹配更可靠。远程执行绕过本机 Tap，日志延迟、无权限或同窗请求重叠时需复核。日志命中不能覆盖场景失败。
- 卡片内的路由解析只列候选。实测会执行已保存规则，验证版本和实际落点，可能命中其他候选并产生多次推理。仅在接受费用且环境已允许推理时确认。409 先刷新规则，429 等待限流解除。断线后先核对 Router 日志，避免重复消费。
- 市场入口只读取当前账号买方租约和目录。最多查询 20 页，最多为前三条匹配租约补充本账期 API 等值估算。覆盖率不足、试用或缺少价格时可能无法估算。它不能证明授权来源唯一、实际扣款、退款或卖家结算。验证器不执行市场买卖或终止租约。

## 调度、成本和留存

- 手工与自动验证共用 CLI 预算。按服务本地日界计，基础和工具各一单位，多轮每次尝试保守按两单位扣，即使首轮失败也如此。入队预留重试上限，出队保持剩余预留，取消释放未开始部分。扣账发生在准备执行时，不能作为精确的进程数、Router 请求数、Token 或金额。直接路由实测另受 Router 限额约束。
- 进程内队列上限 256，按环境、Agent、供应商去重，原始与推荐模式也互斥。同一环境同一 Share 串行。仅部分上游暂不可用错误允许退避重试。Zen 和限流不自动重放。遇到 429 后，本轮剩余场景记为跳过，尝试次数为零。Tap 响应头或 CLI 单行输出提供有效 `Retry-After` 时，同一环境的该 Share 在冷却期内禁止再次执行。
- v9 升级保留远端旧记录供只读查阅。由于旧机器编号可能重复，当前矩阵需要新证据。回归比较会跳过错误记录，要求配置、场景集、判定版本、模型、CLI 版本和二进制摘要相同。历史抽屉不提供执行操作。启动收到 409 时刷新页面，确认目标、机器及模型。撤权不会禁止管理员停止已有任务。
- 维护操作会排斥验证和资源导入。Agent 升级在远端使用 `timeout`，脚本上限 300 秒，10 秒后强制终止，本地 SSH 最长等待 330 秒。升级结束后确认重新扫描的版本。
- 暂停调度后已开始任务仍可能继续，正在排队的自动任务会重新核对开关。需要立即停测时逐格停止，另关资源同步。重启丢弃内存队列并收敛未完成的记录。SSH 中断后检查执行机进程组、超时回收和残留沙箱。
- 每日清理超过 `artifact_retention_days` 的已结束运行的 raw/public 文件目录，默认 30 天，非正数关闭。保留 SQLite 结果、审计、账本、备份和独立沙箱。检查设置表的 `artifact_sweep_result`、`artifact_sweep_at` 及磁盘余量，定期单独归档备份。
- `TSV_OFFLINE=1` 停止后台版本查询。资源同步、对账、手动检查更新和推理仍可能联网。隔离验收请用空目录、虚构数据并限制出站。

## 灰度与恢复

1. 旧版先暂停自动调度和资源同步，排空队列、停止手工操作，记录公开范围、目标、历史数、SQLite user_version 和当前程序校验和。停服后完整备份数据目录和原程序。运行中备份应使用 SQLite backup API，避免单独复制活动中的主库。
2. 在隔离副本上升级。空库以合并 v7 建库后应用 v8 和 v9。历史 v1–v8 顺序补迁移，合并 v1 通过结构识别。升级前生成 `validator.db.v<版本>.<UUID>.bak`。遇到超前版本、缺列或外键错误，停止升级并核查，不手改版本号。
3. 自升级先校验 SHA-256，使用临时库启动候选程序并检查 HTTP。安装前另存 `validator.db.pre-upgrade.<UUID>.bak` 并做 quick_check。程序备份为相邻的 .bak。重启后检查 /healthz、服务日志、self-upgrade-outcome.json 和管理登录。
4. 对照目录、设置、历史行数、公开样本以及 `PRAGMA integrity_check` 和 `PRAGMA foreign_key_check`。先恢复资源同步，再手动首测，最后只启用少量原生格。观察至少一个本地日界的预算、任务中断、对账积压、磁盘增长和 SSE 重连。
5. 发现误公开、错目标、历史丢失或重复消费，立即撤下公开入口并停测。保全现场后停服。只有旧程序兼容新库时才能直接使用程序回滚按钮。跨版本恢复时，在新目录中还原匹配的程序和数据库，勿混用故障库的 WAL/SHM。核对备份后的新增数据和已轮换会话，必要时在 Router 重新登录。按第 4 步复验。

## 可重复检查

```sh
cargo fmt --all -- --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked
TSV_OFFLINE=1 CARGO_NET_OFFLINE=true bash build.sh --arch amd64
TSV_OFFLINE=1 CARGO_NET_OFFLINE=true bash build.sh --arch arm64
sha256sum -c dist/*.sha256
python3 scripts/smoke/regression.py dist/tokenswitch-validator-linux-amd64
python3 scripts/smoke/recovery.py dist/tokenswitch-validator-linux-amd64
for mode in chromium webkit auth capacity
do
  python3 scripts/smoke/acceptance.py dist/tokenswitch-validator-linux-amd64 "$mode"
done
```

浏览器验收需要 Python Playwright 和对应浏览器，可用 BROWSER_BIN 指定可执行文件。auth 使用 Chromium。capacity 只用 Python 标准库，在临时库生成 30×50 和十万条历史。所有模式会自行启动和停止临时实例。
