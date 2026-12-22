# TokenSwitch Validator

[简体中文](README.md) | **English**

Provider × Agent client compatibility validator for TokenSwitch.

A single-binary Rust web application that empirically tests every cell of the "Agent CLI × provider" matrix — real CLI launches, real requests, real verdicts — and publishes the compatibility matrix as embeddable live SVG badges.

## What question it answers

"Does this agent CLI actually work with this provider's models?" Not speculation — measurement:

1. Real CLI binaries launch over SSH on execution machines (claude-code, codex, opencode, pi, grok, codebuddy, freehand…), each run in an isolated sandbox HOME/work/tmp
2. Local executions can reach the provider's Share address through a sidecar proxy (tap); remote SSH executions connect directly and do not use the local tap
3. Three scenarios run — **basic conversation**, **tool use**, **multi-turn continuation** — each judged pass/fail/error
4. Full HTTP exchanges persist to the database (SSE event counts, terminating events, request-ids, error excerpts) for reconciliation against Router request logs
5. Results flow into the matrix, published as a JSON API and as SVG badges embeddable in READMEs

For example, when OpenCode Zen uses fixed Chat models, older clients locally reject Claude Code's adaptive thinking and Codex's default cache search. Codex model-metadata fallback warnings sometimes appear before the real terminal error. Verdicts prioritize the CLI terminal state.

## Quick start

### Download a prebuilt binary

Download `tokenswitch-validator-linux-amd64` (or arm64) from [Releases](../../releases). Both are statically linked musl binaries with no runtime dependencies:

```sh
chmod +x tokenswitch-validator-linux-amd64
sudo mv tokenswitch-validator-linux-amd64 /usr/local/bin/tokenswitch-validator
```

### Build from source

```sh
./build.sh          # produces dist/tokenswitch-validator-linux-amd64 with automatic smoke verification
```

Requires Rust 1.94+; musl static builds need `cargo-zigbuild` and zig (the script degrades gracefully with a hint when missing). See [Local builds](#local-builds) for the caching strategy.

### Run

```sh
./tokenswitch-validator
```

The default listener is `127.0.0.1:8790` with data in `$HOME/.tokenswitch-validator/`. Non-loopback listeners require an administrator password. Set one before proxying any traffic to the local port. See the [operations guide](docs/operations.md).

Pin the data directory before upgrading. If `data/validator.db` exists in the working directory and the default database is missing, startup requires an explicit directory. Use `--data-dir ./data` to keep the old database. Schema v9 retains legacy remote results as history and requires fresh validation after machine changes.

Existing `./data` installations are not moved automatically. Pass the absolute path of the old directory with `--data-dir` to keep using that database.

```sh
./tokenswitch-validator --admin-password 'your-secret-password'
```

### Open the panel

1. Open `http://127.0.0.1:8790/admin` locally.
2. Sign in with the initial password and use the sidebar to change it. The stored credential survives restarts.
3. Browser writes validate the origin. Preserve the external Host and port when proxying.

## Version management and upgrades

The "Settings → Version" card provides service self-management (modeled on the Router mechanism of the same name):

- **Info**: current version/commit/build time, uptime, binary path, service mode (systemd or nohup), last upgrade outcome
- **Check for updates**: HEAD check against the `tokenswitch-validator-linux-<arch>` asset of the GitHub `latest` release; the cache refreshes automatically every 30 minutes in the background
- **Upgrade**: downloads the release binary plus its `.sha256` checksum file, and after verification backs up the current binary as `<binary>.bak`, atomically replaces it, and restarts. Live progress logs in the page; the page recovers automatically after the restart. Therefore every release **must also upload the `.sha256` sidecar** (`build.sh` already produces it)
- **Restart**: Linux uses `exec` to reload the installed executable while preserving the PID, arguments, working directory, environment and log output. Verify uptime, build commit and upgrade outcome. Restart through the service manager to pick up unit or environment file changes.
- **Rollback** replaces the binary only. Restore a matching database backup offline when changing schema versions.

Upgrades span processes: pre-restart progress is written to `<data-dir>/self-upgrade.json`, the new process verifies the binary sha256 at boot and writes the outcome to `<data-dir>/self-upgrade-outcome.json` for display on the card. Note that **restarting clears in-memory sessions** — all administrators must log in again.

## Configuration

Every flag has an environment variable; the command line wins:

| Flag | Environment variable | Default | Description |
|---|---|---|---|
| `--listen` | `TSV_LISTEN` | `127.0.0.1:8790` | HTTP listen address |
| `--data-dir` | `TSV_DATA_DIR` | `$HOME/.tokenswitch-validator` | Data directory (SQLite, artifacts, sandboxes) |
| `--public-base-url` | `TSV_PUBLIC_BASE_URL` | empty | Public address, e.g. `https://validator.example.org` |
| `--trusted-proxies` | `TSV_TRUSTED_PROXIES` | empty | Trusted proxy IPs/CIDRs, comma-separated |
| `--client-ip-header` | `TSV_CLIENT_IP_HEADER` | empty | Header a trusted proxy uses to pass the client IP |
| `--admin-password` | `TSV_ADMIN_PASSWORD` | empty | Admin password. Empty only for local use before initial setup; only seeds the initial password on first boot, afterwards the database wins (UI changes are never overwritten) |
| — | `RUST_LOG` | `info` | Log level |

### About `--public-base-url`

**Most deployments do not need it.** When unset:

- The landing page's embed snippets and the SVG footer links derive from the request `Host` header (`x-forwarded-proto` honored) — visiting through any domain or bare IP:port yields snippets matching that visit path

Set it explicitly when you are behind an HTTPS reverse proxy and want embed snippets to always render the canonical https address. It seeds the `public_base_url` setting, which can then be changed live in the admin panel.

## Core concepts

```
Router connection           one Router and its auto-discovered Share resources
  ├── Agent CLI             claude-code / codex / opencode / pi / grok / codebuddy / freehand
  └── Provider + Target     a provider and its Share address/protocol/models (managed on one page)
        └── Cell            one Agent × Provider intersection
              └── Run       one measured test: per-scenario execution, verdict, evidence; operation audit on the same page
```

### Setting up a matrix

1. **Router**: on the "Providers" page click "Add Router" — you only need the Router address, admin email, and admin password, then "Save and connect-import". The password is used only for that login; the system registers a device key, retrieves a user API token, and imports **every invocable Share in the account as Share cards**
2. **Select a Share** from the synchronized catalog. Changing the target clears its dedicated key and requires fresh results.
3. **Execution machines** support SSH username and port. Use a restricted account with key access to the CLI under `/data/<cli>/bin`.
4. **First run**. Enable inference in the environment and open the cell to run it. Publishing is a separate choice, off by default.

Synchronization keeps a fixed Share. Revocation clears its target and preserves provider history. Bind a new session when switching Router accounts. Route resolution and buyer lease checks are read-only. A confirmed live test can use multiple candidates and consume quota outside the CLI budget.

Advanced manual Target/Agent templates remain in the collapsed section; the normal Router-import + machine-scan flow needs no configuration.

### The three verdict scenarios

| Scenario | What it does | pass requirement |
|---|---|---|
| `basic` | single-turn Q&A (arithmetic) | the answer contains the correct result |
| `tool` | a question requiring a file read | the answer contains the planted secret string (proving a real tool call) |
| `multi_turn` | two-turn context | the second turn remembers the first turn's number |

Verdicts are pass, fail, or inconclusive. Confirmed HTTP 400s are recorded as `fail/http_400`. Authentication, quota, rate-limit, timeout, and upstream-unavailable outcomes each carry their reason. Isolated metadata warnings or recovered reconnects do not affect correct answers. When the first continuation turn definitively fails, the second turn is skipped.

### OpenCode Zen's two connection modes

The [official OpenCode documentation](https://opencode.ai/docs/console/models/#endpoints) requires free chat models to be used in OpenCode. After receiving `free_lane_gate`, testing should stop — waiting for it to end does not grant access.

With the unmodified built-in Codex template, both the original configuration and the recommended connection set `stream_max_retries=0` only in the Zen test sandbox, avoiding long CLI reconnect waits without a terminal state. The original mode keeps model, tool, parameter, and directory settings. Database templates, global CLI configuration, custom templates, and other providers are unaffected. When Zen tests hit rate limits, the remaining scenarios of that round are skipped. When a Codex terminal state reports only an HTTP status and request ID, the Validator uses Router logs with the same ID to distinguish free-lane requirements from local cooldowns, and the admin panel shows a fixed classification hint.

1. Update the Client and Router first, then start the new Validator. Back up the database before starting. Upgrading keeps existing verdicts and custom templates. Re-sync the test environment's Shares to obtain each App's remote bindings.
2. In the admin matrix, open the OpenCode Zen Codex or Claude Code cell. The default run uses the original configuration with the database template. Switch to "recommended connection" to run the three scenarios separately. The two groups display separate recent results and history; scheduling and the public JSON/SVG use only the original configuration.
3. The recommended connection only recognizes unmodified built-in templates. It queries the current catalog with `expectedShareId` and `expectedProviderId` from imported HTTPS Shares, checking tools, reasoning tiers, models, and catalog freshness. When bindings change, the catalog expires, models are missing, or the template was modified, it shows the preflight reason without rewriting the template or the user's global configuration.
4. Codex uses the Share's native model list, carries the detected `client_version` during preflight, and sets top-level `web_search = "disabled"` in the isolated configuration. Claude Code uses the catalog tier with output capped at 32,000, disables native thinking and deferred tool discovery in the sandbox, and keeps local Read. The first turn and continuation share one configuration.

In "Runs", open the relevant run number and click the agent detail to see the model and verdict for that run. Old records show v2 review only when the redacted output excerpt contains a terminal state. For completed legacy Zen records, "read-only Router log review" re-verifies request counts with the environment's read permission. Read-only review launches no CLI and changes neither the original verdict nor the counts. Only HTTP errors confirmed by the same request ID are added to the terminal diagnosis.

Attempt counts, process counts, and Router log entries are computed separately. Reconciliation matches request IDs by scenario time, Share, App, operation, client, and version, deduplicated and excluding health checks. Overlapping runs stay unconfirmed when IDs are missing or logs are incomplete. A match means the corresponding request was observed — even HTTP 400s can match. If `free_lane_gate` appears, respect the upstream free-model usage terms and retry timing, and pause real-lane acceptance. Diagnostics are only shown in the admin panel; restrict admin access according to your deployment environment.

### Scheduling and execution control

**Strictly manual by default: the service never runs any matrix cell automatically after boot.** Turn on the global "auto-schedule" switch at the top of the matrix and the schedule scope automatically covers **provider-native CLI cells** — pairings of a provider with its own product CLI, derived by name: `claude_oauth` × Claude Code, `codex_oauth` × Codex, `codebuddy_oauth` × CodeBuddy, `opencode_zen` × OpenCode. Provider types without a same-name CLI (currently devin / workbuddy / deepseek) produce no native cells; they activate automatically once a same-name CLI joins the fleet.

- Native cells **participate by default**; hover a cell to opt out individually (click again to rejoin)
- Cross-product combinations (e.g. Grok × Anthropic) are **never auto-scheduled** — the "non-native" marker on the cell explains why; manual "Start" remains available for any runnable cell
- While a cell is running or queued, hovering offers "Stop": unstarted queue items are removed outright, executing CLIs receive cooperative cancellation
- With auto mode on, the scheduler keeps its original daily schedule, stale re-verification, version-change re-verification, 24h cooldown, budget, and disk guardrails

## API console

Open [API](docs/api-console.md) in the admin sidebar (`/admin/api`) to query the public matrix, preview embeds and download OpenAPI definitions. Sign in and bind a [diagnostic token](docs/diagnostics.md) to check targets, run a cell, follow progress and review redacted evidence within the granted scopes.

## Embedding badges

The landing page (`/`) provides three copy-paste embed snippets. Markdown example:

```markdown
[![TokenSwitch compatibility matrix](https://your-address/embed/matrix.svg?env=default&theme=auto)](https://your-address/)
```

- `theme=auto|light|dark`: auto follows `prefers-color-scheme`, looking good in both GitHub light and dark modes
- The SVG carries an ETag; conditional client requests return 304, cache-friendly
- Compatible with the `camo` proxy (GitHub's image cache)

### Public endpoints

| Endpoint | Content |
|---|---|
| `/` | Landing page + embed snippets (explains when no public environment exists) |
| `/embed/matrix.svg?env=<slug>&theme=<t>` | Live SVG badge |
| `/embed/matrix.md?env=<slug>` | Matrix as a Markdown plain-text table (for crawlers/AI, fixed vocabulary) |
| `/embed/failures.md?env=<slug>` | Failure report: per-step results and redacted errors for failing combinations (for client/router troubleshooting) |
| `/api/v1/matrix?env=<slug>` | Matrix JSON (public environments only, redacted) |
| `/api/v1/status` | Service status JSON |
| `/llms.txt` | AI discovery entry: matrix data links + project links (llms.txt convention) |
| `/robots.txt` | Crawler permission declaration (except `/admin`) |
| `/healthz` | Health check |

The public surface is read-only and never leaks keys; data of non-public environments appears on no public endpoint.

## Production deployment

### Reverse proxy (nginx + TLS recommended)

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

Three notes:

1. **`Host` pass-through recommended** — embed snippets derive from the request Host, so passed-through hosts produce valid snippet addresses for visitors
2. Session cookies carry no `Secure` flag, so plain-HTTP LAN/intranet access can log in normally
3. Set `--trusted-proxies` to the proxy IPs and `--client-ip-header X-Real-IP`, so login rate-limiting groups by the real client IP

### Example systemd unit

This example pins the data directory with `--data-dir`. To use `$HOME/.tokenswitch-validator` for the `validator` account, remove that option, unset `TSV_DATA_DIR` and ensure the account has a writable home directory.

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

## Security model at a glance

**Remote listeners require authentication**. Keep unauthenticated loopback ports private.

- Passwords are stored as argon2id hashes; the startup flag only seeds the initial password and never overrides UI changes
- Login rate-limiting: 5/min per IP, 20/15min globally with lockout
- Cross-site browser writes are rejected. Use HTTPS for remote access. Session cookies use HttpOnly and SameSite=Lax.
- Sandbox execution: every scenario gets its own HOME/work/tmp, process-group kills, forced timeout kills, artifact redaction (keys never land in stored excerpts)
- Single-file SQLite database, 0600 permissions; same for backups

## Local builds

`./build.sh`'s caching strategy keeps the target directory from growing unboundedly:

- Release builds use the isolated `.build-release/` directory, never polluting `cargo test`'s dev cache
- When the `Cargo.lock` hash changes, the cache is wiped and rebuilt automatically (stale artifacts from dependency turnover are the only unbounded growth source)
- With an unchanged hash, incremental reuse — a no-change rerun takes about 0.5 seconds
- `--clean` forces a cold build; `--arch arm64` cross-compiles; `--no-smoke` skips smoke verification

```sh
./build.sh                  # default amd64 + smoke
./build.sh --arch arm64     # cross arm64 (needs zigbuild+qemu for smoke)
./build.sh --clean          # cold build
```

Artifacts: `dist/tokenswitch-validator-linux-<arch>` + `.sha256`, static musl — `ldd` reports "not a dynamic executable".

## Development

```sh
cargo test
cargo check
```

Release pipeline (GitHub Actions): pushes to `main` automatically build dual-architecture musl binaries, smoke them, and publish the mutable `latest` release; `workflow_dispatch` can publish immutable releases for any commit on main. Design documents live in [docs/](docs/README.md).
