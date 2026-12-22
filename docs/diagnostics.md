# 私有矩阵诊断 API

Validator 数据库 v11，接口 v1。[OpenAPI](diagnostics.openapi.yaml) 列出请求和权限。正式部署前按[运维手册](operations.md)停服备份程序和完整数据目录。旧版程序回退时需同时恢复旧库。

网页调试见 [管理页 API](api-console.md)。网页使用登录会话和独立令牌授权的同源入口，下面的回环地址和 Origin 限制适用于外部调用。

## 开通

默认关闭。在 Validator 主机上用服务账户创建授权文件，目录需已存在并仅服务账户可写。命令示例使用合成环境和 Share ID。将实际值替换为管理页中已经选定且允许推理的目标。脚本用 Python 3 标准库，标准输出是一次性展示的操作令牌，请直接交给私有凭据管理器，避免进入日志。

```bash
export TSV_OPS_LISTEN=127.0.0.1:8791
export TSV_OPS_GRANTS="$HOME/.tokenswitch-validator/ops-grants.json"
python3 scripts/ops-grants.py "$TSV_OPS_GRANTS" issue ci-smoke \
  --cell demo opencode opencode-zen share-demo \
  --scope read execute cancel artifacts --minutes 60 --rpm 90
```

服务进程需继承这两个环境变量。只允许独立回环监听。远端调用使用受控 SSH 隧道或内网 TLS 反向代理，禁用缓存、请求体及鉴权头日志。禁止转发到公开域名。拒绝携带 Origin 的请求。即使 Web 端本机免登录也必须提供独立 Bearer 令牌。权限文件必须是私有文件，Unix 权限建议 0600。令牌摘要为 SHA-256。重新签发同名主体会覆盖其旧授权。重复指定 --cell 可授权多个完整四元组。不要在不同调用方之间复用主体名称。

```bash
python3 scripts/ops-grants.py "$TSV_OPS_GRANTS" revoke ci-smoke
```

授权每次读取，排队、领取、获取 Share 锁后和每轮开始前复核。撤权会阻止后续调用。已发出的推理可能仍会产生费用，停止执行需用同一主体有 cancel 权限的有效令牌。SQLite 的 ops_audit 记录认证后的访问，按主体每分钟限流。执行、对账和文件清理分别推进。

| 权限 | 用途 |
|---|---|
| read | 预检、本人任务、报告、进度、对比与内联脱敏节选 |
| execute | 可消费预算的单格执行。复跑还需 read |
| cancel | 停止本人的指定任务 |
| artifacts | 下载脱敏输出。ZIP 同时要求 read |
| publish | 和 execute 合用可显式发布整格标准测试，可能改变公开结果 |
| history | 和 read 合用可查看授权格子旧版或 Web 矩阵历史摘要 |
| temporary | 和 execute 合用申请 Router 短时凭据 |

## 运行 OpenCode 与 OpenCode Zen

基础路径为 `/api/ops/v1`。以下示例由操作员在可信终端运行。预检不触发推理。运行前检查 blocked、目标、模型、协议、机器、版本和预算。基础、工具、多轮按固定顺序执行，默认全部。OpenCode 仅支持 default。推荐模式仅用于有对应内置预置的 Zen 组合。

```python
import getpass, json, urllib.request, uuid
base = 'http://127.0.0.1:8791/api/ops/v1'
token = getpass.getpass('Ops token ')
def request(path, body=None, key=None):
    headers = {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}
    if key:
        headers['Idempotency-Key'] = key
    data = json.dumps(body).encode() if body is not None else None
    with urllib.request.urlopen(urllib.request.Request(base + path, data, headers), timeout=30) as r:
        return json.load(r)

cell = request('/cells/demo/opencode/opencode-zen')
if cell['blocked'] or cell['expected_share_id'] != 'share-demo':
    raise RuntimeError('请核对预检结果')
body = {k: cell[k] for k in ('environment','agent','provider','expected_context','expected_share_id')}
body.update(purpose='diagnostic', mode='default', scenarios=['basic','tool','multi_turn'])
key = str(uuid.uuid4())
job = '/jobs/' + request('/jobs', body, key)['job_id']
while request(job + '?wait_seconds=20')['state'] in ('queued','starting','running','cancelling'):
    pass
report = request(job + '/report')
print(report['state'], report['verdict'], report['evidence_gaps'])
```

对一次提交保存请求体和幂等键。网络超时用同一个键和原请求重发。轮询超时保留任务。重启将未确认任务置为 interrupted，禁止自动重发。409 需要核对幂等冲突、目标变更或忙碌。403 检查权限，422 检查参数、协议或模式，429 检查速率、预算或冷却，503 检查维护和队列。跨主体任务返回 404。任务 completed 只表示执行流程结束，测试结论看 verdict。显式 matrix 要求 publish、全场景和原凭据。诊断沿用并发、费用、冷却限制，排除于公开矩阵、历史列表、调度新鲜度和回归比较。

## 证据与复跑

- GET jobs/{id}/report 包含任务时间线、目的、版本、预算、受控配置摘要、场景、尝试、进程轮次、argv、工具事件、stdout 和 stderr、HTTP 及建议。时间为 Unix 毫秒。配置模型、CLI 自报模型、Tap 请求模型的含义不同。供应商实际内部执行过程可能不可见。报告中 ref 为安装内 HMAC 指纹，用于判断有效配置 Key 是否轮换。temporary 时它标识签发所用的原始凭据。
- 原始 HTTP 正文、长期 Key、操作令牌和 Tap 注册秘密不提供下载。只使用可信 CLI 和合成测试数据。脱敏无法识别任意编码或恶意工具隐写的秘密。每进程每流捕获最多 2 MiB，报告内联最多 2048 字符，结构化事件最多 64 条。无效 UTF-8 或含 NUL 的输出不可下载。脱敏产物使用 SQLite 事务保存，保留天数取配置值限制在 1 至 7 天，过期立即拒绝读取并由清理任务置空。报告节选和判定随历史保留。数据库、备份和日志都按私有数据保护。
- GET jobs/{id}/artifacts/{artifact_id}?offset=0&limit=262144 以字节分段，单次上限 1 MiB，过期 410。GET jobs/{id}/bundle 返回报告和可用产物 ZIP，超过 32 MiB 用分段下载。历史缺失字段不会用当前配置补齐。
- GET jobs/{id}/events 返回最多 20 秒 SSE。CLI 完成后 Router 日志可能延迟，重取报告观察 report_version 和 reconciliation。只有精确请求 ID 才标注具体 HTTP 回执。window、mixed、conflict、unknown 均不能作为独立计费证明。suggestions 标明依据，CLI 报错不证明上游状态。
- POST jobs/{id}/cancel 幂等。POST jobs/{id}/replay 要求新幂等键并重新预检、扣预算、复核已知二进制摘要。配置变更后用新的预检创建新任务，随后 GET jobs/{旧ID}/compare/{新ID}。GET runs/{run_id}/report 对历史记录仅返回可核实的信息。

## 远程观测和临时授权

诊断默认尝试本地 Tap。SSH 默认不转发。启用 TSV_OPS_SSH_TAP=1 需要受控 Linux 执行机、已核验 SSH 主机密钥、ss、awk、允许远程端口转发并关闭 sshd GatewayPorts。每次尝试建立回环反向转发，确认远端监听地址后才注册，失败降级为直接执行并标记 unavailable_remote。Tap 缓冲响应，可能改变流式时序。

临时授权可选。Router 设置 TOKENSWITCH_DIAGNOSTIC_USER_IDS 为允许的用户 ID 列表，逗号分隔。Validator 要求目标使用已配置的环境默认用户令牌、Router HTTPS 地址及明确的直接 Share 地址。请求指定 temporary=true，仅支持 diagnostic、default 及 Chat、Messages、Responses。预检只说明本地条件，最终授权由 Router 决定。Validator 每次尝试向配置的 Router POST /v1/shares/{share_id}/diagnostic-leases，取得凭据后只交给受控 CLI，结束用 DELETE 同一路径撤销。失败不回退长期令牌。凭据限单 Share、请求路径、模型、120 秒和 8 次请求。次数包含失败，普通计费规则仍适用。仅支持标准 JSON POST，无查询串、压缩或模型路由。凭据保存在 Router 单进程内存中，需让签发和推理到达同一实例。重启失效。原始用户令牌被撤销也会阻断后续调用。Client 无需升级。

上线前用测试授权完成 scripts/smoke/preflight.sh 隔离验收。先保持两个入口关闭，确认备份、ACL、代理日志与流量预算，再由运维使用有权消费的测试 Share 进行小流量验证。
