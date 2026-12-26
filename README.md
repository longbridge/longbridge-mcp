<p align="center">
  <img src="https://raw.githubusercontent.com/longbridge/longbridge-mcp/main/docs/logo.png" alt="Longbridge" width="120" height="120">
</p>

<h1 align="center">Longbridge MCP Server</h1>

<p align="center">
  <a href="https://chatgpt.com"><img alt="ChatGPT App" src="https://img.shields.io/badge/ChatGPT-App-10a37f?logo=openai&logoColor=white"></a>
  <a href="https://claude.ai/settings/connectors"><img alt="Claude Connector" src="https://img.shields.io/badge/Claude-Connector-d97757?logo=claude&logoColor=white"></a>
  <a href="https://registry.modelcontextprotocol.io/v0/servers/com.longbridge%2Fmcp/versions"><img alt="Official MCP Registry" src="https://img.shields.io/badge/MCP%20Registry-com.longbridge%2Fmcp-0a66c2"></a>
  <a href="https://lobehub.com/mcp/longbridge-longbridge-mcp"><img alt="LobeHub" src="https://lobehub.com/badge/mcp/longbridge-longbridge-mcp"></a>
  <a href="https://glama.ai/mcp/servers/longbridge/longbridge-mcp"><img alt="longbridge-mcp MCP server" src="https://glama.ai/mcp/servers/longbridge/longbridge-mcp/badges/score.svg"></a>
  <a href="https://github.com/longbridge/longbridge-mcp/blob/main/LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <a href="https://longbridge.com"><img alt="Longbridge" src="https://img.shields.io/badge/brokerage-Longbridge-ffe000?labelColor=000"></a>
  <a href="https://www.tensorblock.co/mcp/servers/github-longbridge-longbridge-mcp-7482daa0"><img src="https://mcp-index.tensorblock.co/v1/servers/github-longbridge-longbridge-mcp-7482daa0/badge.svg" alt="Indexed on TensorBlock MCP Index" /></a>
</p>

Official MCP server for the [Longbridge](https://longbridge.com) brokerage. **205 tools** across real-time quotes, options, order routing, fundamentals, analyst ratings, calendars, IPO, price alerts, DCA plans, grid trading, portfolio analytics and community sharelists — covering **US, HK and A-share markets**. Real-time quotes for Singapore securities are not available through this server (as for the Longbridge API and CLI); use the Longbridge app or desktop client for SG quotes. Built with Rust using [rmcp](https://github.com/anthropics/rmcp) and [axum](https://github.com/tokio-rs/axum).

---

<h2 align="center">Now live in ChatGPT and Claude</h2>

<p align="center">
  <b>Longbridge is officially listed in the ChatGPT Apps directory and the Claude Connectors directory.</b><br>
  Talk to the markets in plain language — quotes, options, fundamentals, and your own portfolio —<br>
  with no config files to edit and no tokens to paste.
</p>

| | Add it in one place | Then just ask |
|---|---|---|
| **ChatGPT** | Settings → **Apps & Connectors** → add **Longbridge** | *"How's NVDA trading today?"* · *"Show my HK positions"* |
| **Claude** | Settings → **Connectors** → add **Longbridge** (web · desktop · mobile) | *"Compare AAPL and MSFT valuations"* · *"Any IPOs this week?"* |

Sign in once with your Longbridge account. Every request runs over the same hosted, OAuth 2.1–secured endpoint documented below — read-only market data plus full account, portfolio, and trading tools, all gated by your own credentials.

---

## Highlights

- **205 tools, one endpoint** — quotes, options, order routing, fundamentals, analyst research, screeners, IPO, alerts, DCA, grid trading and portfolio analytics across **US, HK and A-share markets** (no Singapore real-time quotes).
- **Stateless by design** — every request forwards its Bearer token straight to the Longbridge SDK. No sessions, no database, nothing stored server-side.
- **OAuth 2.1, auto-discovered** — RFC 9728 protected-resource and RFC 8414 authorization-server metadata; clients complete the flow with no token to paste.
- **Clean, typed responses** — snake_case fields, RFC 3339 timestamps, human-readable symbols, and typed response schemas available as MCP resources.

Built in Rust with [rmcp](https://github.com/anthropics/rmcp) and [axum](https://github.com/tokio-rs/axum).

## Filter tool responses with jq

Every tool accepts an optional `_jq` string in its arguments. The expression runs
on the complete returned JSON, after the normal response serialization. The `_jq`
name is reserved for response filtering to avoid conflicts with business parameters.
Usage guidance is sent once in the MCP `initialize` response's `instructions`;
each tool schema declares only the optional parameter name and type.
For example:

```json
{
  "name": "quote",
  "arguments": {
    "symbols": ["AAPL.US", "MSFT.US"],
    "_jq": "map({symbol, last_done})"
  }
}
```

Use `.data[:5]` to take the first five entries of a `data` array,
`.data | map(select(.price > 10))` to select rows, or `{total: .total}` to
project fields. Expressions use the embedded [jaq](https://github.com/01mf02/jaq)
engine's jq-compatible syntax; no separate `jq` executable is needed.

- Omit `_jq` (or pass `null`) to preserve the original response.
- One output value is returned directly, multiple values as an array, and no
  values as `[]`. The text content holds the filter's output; `structuredContent`
  carries the same value under `jq_result` (see [Output contract](#output-contract)).
- Plain text responses are available as JSON strings. Multiple content blocks
  without structured content are available as an array.
- Tool errors and permission/no-data explanations remain unfiltered.
- Empty, invalid, or non-string expressions are rejected before the tool runs.
  If filtering fails at runtime, the response explicitly says the tool already
  executed. Do not automatically retry writes such as placing an order.
- Environment access, filesystem imports, and logging filters are unavailable.
  Filter output is limited to 10,000 values and 8 MiB; exceeding either returns
  an error. Output over the response size cap (below) comes back trimmed, like
  any tool result, with a note telling you to narrow the filter or append a
  slice to it.

## Output contract

Every tool publishes an `outputSchema` in `tools/list`, and every successful
call returns `structuredContent` that matches it. MCP requires the schema root
to be an object, so the schema is an object with one branch per outcome.
Every branch requires `_outcome`, a constant naming it (`data`, `array`, `jq`,
`error`, `dry_run` or `unvalidated`), so a client can tell the branches apart;
it is set in `structuredContent` only, never in the text content:

- **Data** (`data`): the tool's response when it is an object, as it is.
- **Array** (`array`): a tool whose response is a JSON array (for example
  `quote` or `candlesticks`) puts it under `items`. The text content is
  unchanged: it still holds the top-level array.
- **`_jq`**: the filter's output, any JSON value, under `jq_result`.
- **Error**: an error reported without failing the call (no data, no
  market-data access) is the error envelope itself: `error_code`,
  `error_reason` (a fixed list, branch on it), `message`, `recoverable`
  (`backoff`, `reauth`, `unauthorized`, `fix_params` or `none`) and
  `retryable` (whether the identical call could succeed later; a `fix_params`
  error is still meant to be called again with corrected arguments). A call
  with `_jq` gets this branch too: errors are never filtered.
- **Dry run**: the preview of a write that needs confirmation, with
  `dry_run: true` and the `confirmation_code`, with or without `_jq`.
- **Unvalidated**: a response that does not match the declared schema is still
  delivered, under `unvalidated` with a `schema_violation` naming the mismatch,
  and counted so the schema gets fixed.

Responses are capped at 36,000 bytes of text, published per tool as
`_meta.max_response_bytes`. A larger response is trimmed by shortening its
longest arrays, keeping valid JSON. The text starts with a `[TRUNCATED …]` note,
and a machine-readable `_truncated` marker (`arrays[{path, kept, total,
kept_items, rest_jq}]`, `full_bytes`) appears in the result `_meta` and in
`structuredContent` next to the data, `items` or `jq_result`; its schema is
defined once per tool under `$defs` and referenced from both branches. `rest_jq` is a
`_jq` slice of the full response that returns the items left out.

A size argument outside its published range (`limit`, `count`, `page_size`,
`size`) is clamped into it and reported in `_meta.clamped`; an AP order list
cut to a page reports `_meta.page`. Clients never show the model `_meta`, so
both are also repeated in a `Note:` text block: after the data, or inside the
`[TRUNCATED …]` note when the result was trimmed, so the first block keeps its
place. Clients that show the model `structuredContent` instead (Claude Code)
do not see the note; the order tools' descriptions say that a full page may
have more, and a size is only clamped past the maximum the input schema
publishes.

A parameter sent as a string where it takes a number or boolean (`"20"`,
`"true"`) is converted before the call, which also keeps an older parameter
name working for clients that send it as a string.

`structuredContent` repeats the data that is already in the text content, so a
client that reads both receives roughly twice the payload. Clients that pass
tool results to a model should pass one of the two.

A client that hands `structuredContent` to code written against the plain
response (a code-mode sandbox, for example) gets that response back by branch:
`array` → `items`, `jq` → `jq_result`, `unvalidated` → `unvalidated`, and any
other outcome → the object without `_outcome`. Unwrap by `_outcome`, never by
shape.

Typed data schemas, without the outcome branches, also remain available through
`resources/list` and `resources/read` at `lb://tools/{tool-name}/output-schema`.

## Connect your own client

Longbridge runs a hosted endpoint at **`https://mcp.longbridge.com`** — point any MCP client at it and complete OAuth when prompted. Authorization is auto-discovered via RFC 9728; there is no token to paste.

**Claude Code**

```bash
claude mcp add --transport http longbridge https://mcp.longbridge.com
```

**Claude Desktop** — add to `claude_desktop_config.json`, then restart:

```json
{ "mcpServers": { "longbridge": { "url": "https://mcp.longbridge.com" } } }
```

**Codex** — add the server, then complete OAuth in the browser:

```bash
codex mcp add longbridge --url https://mcp.longbridge.com
codex mcp login longbridge
```

**Cursor · Cline · Windsurf · Zed · other clients** — point them at `https://mcp.longbridge.com` with transport `streamable-http`.

<details>
<summary>More Claude Code commands</summary>

```bash
# Local self-hosted instance (see Self-hosting below)
claude mcp add --transport http longbridge-local http://localhost:8000/mcp

claude mcp list                  # registered servers
claude mcp get longbridge        # config + auth status
claude mcp remove longbridge     # unregister
claude mcp logout longbridge     # re-trigger OAuth after revocation
```

On first use, the client reads the `WWW-Authenticate` challenge, fetches `/.well-known/oauth-protected-resource` (RFC 9728), and opens your browser for the Longbridge OAuth flow. Tokens are cached per session and refreshed automatically.

</details>

## The 205 tools

Twenty-five categories spanning market data, trading, research and account management.

| Category | Count | Coverage |
|----------|-------|----------|
| **Quote** | 32 | Real-time and historical quotes, candlesticks, depth, brokers, options, warrants, watchlists, capital flow, market temperature, short positions, option volume |
| **Fundamental** | 32 | Financial statements/reports, business segments, institutional views, industry peers/valuation, dividends, EPS forecasts, valuations & valuation comparison, company info/executives, shareholders, corporate actions, operating metrics |
| **Fund** | 28 | Mutual funds: catalogue, filters, NAV, performance, holdings and analysis; fund positions, dividends and P&L; order validate/submit/cancel and order history |
| **Trade** | 16 | Order submission/cancellation/replacement, multi-leg option combination orders, positions, balance, executions, cash flow, margin, risk assessment |
| **Market** | 15 | Market status, industry/top-mover rank, broker holdings, A/H premium, trade statistics, anomalies, short trades/margin, index constituents |
| **Grid** | 10 | Grid trading order submit/replace/cancel/suspend/restart, list/detail/trigger-history reads, per-symbol setup info |
| **DCA** | 9 | Dollar-cost averaging plan create/update/pause/resume/stop, execution history, statistics, support check |
| **Sharelist** | 8 | Community sharelist CRUD, member add/remove/sort, popular lists |
| **ATM** | 9 | Bank cards, deposit and withdrawal records and their details, eDDA authorizations and status, stock transfers in/out |
| **IPO** | 7 | IPO subscriptions, calendar, listed stocks, order detail, profit/loss analysis |
| **Content** | 7 | News list/detail, discussion topic CRUD and replies |
| **Alert** | 5 | Price alert CRUD (add, delete, enable, disable, list) |
| **Screener** | 5 | Stock screener search, indicators, strategy recommendation/management |
| **Portfolio** | 4 | Exchange rates, profit/loss analysis (summary, detail, realized) |
| **Reward** | 3 | Reward records, coupons and coupon orders |
| **Signal** | 3 | Trading signals, signal detail, security facts (signals and signal detail are not available to Hong Kong accounts: channel `lb` / `lb_hk`, or a paper-trading account on the Hong Kong app, `app_id` `longbridge`) |
| **Macrodata** | 2 | Macroeconomic indicator list and detail |
| **Search** | 2 | News search, community topic search |
| **Statement** | 2 | Account statement listing and export |
| **Calendar** | 1 | Finance calendar (earnings, dividends, IPOs, macro data, closures) |
| **FX** | 1 | Currency conversion rates |
| **Profile** | 1 | The signed-in Longbridge account |
| **Quant** | 1 | Run a quant indicator script against historical K-line data |
| **Authenticate** | 1 | OAuth code exchange for clients that can't complete a browser redirect |
| **Utility** | 1 | Current UTC time |

## Self-hosting

Prefer your own instance? Run the published image:

```bash
docker run -p 8443:8443 \
  -v /path/to/certs:/certs:ro \
  ghcr.io/longbridge/longbridge-mcp \
  --bind 0.0.0.0:8443 \
  --base-url https://mcp.example.com \
  --tls-cert /certs/cert.pem \
  --tls-key /certs/key.pem
```

> **Set `--base-url`** to your externally reachable URL on any public deployment — it is published in the OAuth metadata clients use to discover the authorization server. It defaults to `http://localhost:{port}`, which remote clients cannot use.

Or build from source: `cargo build --release && ./target/release/longbridge-mcp`.

<details>
<summary>Configuration &amp; environment variables</summary>

Config lives at `~/.longbridge/mcp/config.json` (override the directory with `LONGBRIDGE_MCP_CONFIG_DIR`). CLI flags take precedence. When `tls_cert` and `tls_key` are both set the server runs HTTPS, otherwise HTTP; `base_url` defaults to `https://localhost:{port}` with TLS or `http://localhost:{port}` without.

| Option | Config Key | CLI Flag | Default | Description |
|--------|-----------|----------|---------|-------------|
| Bind address | `bind` | `--bind` | `127.0.0.1:8000` | HTTP server listen address |
| Metrics address | `metrics_bind` | `--metrics-bind` | `--bind` IP on `9090`; `127.0.0.1:9090` with TLS | Internal Prometheus listener serving `/metrics`, or `off`. Must not be routed publicly. An address you set (flag or config key) that overlaps `--bind` (same port on the same IP, or either side a wildcard) or cannot be bound stops startup, naming that setting; the default address degrades to no metrics instead, and the banner says why |
| Base URL | `base_url` | `--base-url` | auto | Public base URL for resource metadata |
| Log directory | `log_dir` | `--log-dir` | *(stderr)* | Directory for rolling log files |
| TLS certificate | `tls_cert` | `--tls-cert` | *(none)* | PEM certificate file for HTTPS |
| TLS private key | `tls_key` | `--tls-key` | *(none)* | PEM private key file for HTTPS |
| Canary upstream | `canary` | `--canary` | `false` | Talk to the Longbridge canary environment (`*.longbridge.xyz`). `--canary=false` forces production even when the config file enables it |

The mainland-China environment (`*.longbridge.cn`) is not a flag: it is auto-selected when `LONGBRIDGE_REGION=cn` is set (the same variable the SDK uses), so a mainland cluster needs no dedicated setting.

**Upstream endpoints** are fixed by the selected environment:

| | Production (default) | Canary (`--canary`) | Mainland (`LONGBRIDGE_REGION=cn`) |
|---|---|---|---|
| OpenAPI | `https://openapi.longbridge.com` | `https://openapi-global.longbridge.xyz` | `https://openapi.longbridge.cn` |
| Quote WebSocket | `wss://openapi-quote.longbridge.com/v2` | `wss://openapi-global-quote.longbridge.xyz/v2` | `wss://openapi-quote.longbridge.cn/v2` |
| Trade WebSocket | `wss://openapi-trade.longbridge.com/v2` | `wss://openapi-global-trade.longbridge.xyz/v2` | `wss://openapi-trade.longbridge.cn/v2` |
| OAuth / connect page | `openapi.longbridge.com` / `open.longbridge.com` | `openapi-global.longbridge.xyz` / `open.longbridge.xyz` | `openapi.longbridge.cn` / `open.longbridge.cn` |

Canary uses the `-global` gateway, not `openapi.longbridge.xyz`: only the former is CloudFront-fronted and performs `x-dc-region` data-center routing, which this server depends on to serve `us_`- and `ap_`-prefixed credentials from one process.

Canary and mainland pin every URL above at startup; production defers to the SDK's own resolution except that a `us_` credential with no upstream override is pinned to the global `.com` gateway. See [`src/endpoints.rs`](src/endpoints.rs) for the exact selection rules.

Advanced environment variables — most deployments never touch these; they exist for SDK debugging and edge/global-entry deployments.

| Variable | Default | Description |
|----------|---------|-------------|
| `LONGBRIDGE_MCP_CONFIG_DIR` | `~/.longbridge/mcp` | Config file directory |
| `LONGBRIDGE_PUBLIC_HOSTS` | *(none)* | Comma-separated hostnames accepted from the edge-injected `X-Host` header; matching requests echo that host in the 401 challenge / RFC 9728 metadata. Unset = `X-Host` ignored |
| `LONGBRIDGE_GLOBAL_OAUTH_URL` | *(none)* | Authorization-server URL advertised to requests arriving via an allowlisted `X-Host` (global single-domain entry). Unset = fall back to the mode's OpenAPI base URL |
| `LONGBRIDGE_MCP_QUOTE_WS_IDLE_TTL_SECS` | `600` | Idle seconds before a cached quote WebSocket context is evicted |
| `LONGBRIDGE_MCP_QUOTE_WS_MAX_CONTEXTS` | `1024` | Maximum cached quote WebSocket contexts per server process |
| `LONGBRIDGE_MCP_SKILLS_DIR` | *(unset; `/opt/longbridge/skills` in the Docker image)* | Directory of [Agent Skills](https://github.com/longbridge/skills) served over MCP (one folder per skill). Unset = no skills |
| `LONGBRIDGE_MCP_SKILLS_CACHE_DIR` | system temp dir | Where the MCP-rewritten copies of the skills are written. Must be writable (e.g. an `emptyDir` on a read-only root filesystem) |
| `LONGBRIDGE_MCP_SKILLS_RELOAD_SECS` | *(unset)* | Re-read the skills every N seconds, for a directory mounted from outside the image (e.g. a ConfigMap) |
| `LONGBRIDGE_MCP_LOG_PAYLOADS` | *(unset)* | `1` lifts the payload log caps (see below). Never set this in production |
| `LONGBRIDGE_LOG_PATH` | *(none)* | SDK internal log path. **Leave unset in production** — the SDK writes unfiltered request/response bodies there |

</details>

<details>
<summary>Logging &amp; customer data</summary>

MCP requests and responses carry customer data — cash balances, positions, order history — and upstream SDK frames carry access tokens. None of it belongs in a log file, so the server caps the log targets that would print it, independent of `RUST_LOG`:

| Target | Cap | What it would otherwise print |
|--------|-----|-------------------------------|
| `longbridge_httpcli` | `warn` | OpenAPI request and full response bodies (INFO) |
| `longbridge_wscli` | `warn` | Every WebSocket frame, auth token included (INFO) |
| `longbridge::trade` | `warn` | Order push events (INFO) |
| `rmcp` | `info` | Decoded MCP requests and full tool results (DEBUG), raw JSON-RPC frames (TRACE) |

So raising verbosity is safe: `RUST_LOG=debug` (or `trace`) gives you the server's own logs without leaking customer data. Two switches defeat this, both off by default — `LONGBRIDGE_MCP_LOG_PAYLOADS=1` (removes the caps; use only against a test account locally) and `LONGBRIDGE_LOG_PATH` (makes the SDK write unfiltered bodies to that directory; the server warns at startup when set).

</details>

<details>
<summary>HTTP endpoints, authentication &amp; metrics</summary>

The server expects a Longbridge OAuth access token in `Authorization: Bearer <token>`. On missing or invalid auth it returns `401` with a `WWW-Authenticate` header pointing to the protected-resource metadata, which directs clients to the Longbridge OAuth authorization server.

Send `x-papertrading: true` (or `1`) on a request to run it against the paper-trading environment. Upstream rejects a paper-trading request made with a real-money token, so the header is a safety guard rather than a routing switch: it can only narrow what a token may do. `LONGBRIDGE_PAPERTRADING=true` turns it on for the whole deployment instead.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/.well-known/oauth-protected-resource` | Protected Resource Metadata (RFC 9728) |
| GET | `/.well-known/oauth-authorization-server` | Authorization Server Metadata (RFC 8414); advertises direct Longbridge authorize/register and proxied token/revoke endpoints |
| POST | `/oauth2/token` | OAuth token proxy; derives `x-dc-region` from the code/refresh token, defaulting to AP |
| POST | `/oauth2/revoke` | OAuth revocation proxy; derives `x-dc-region` from the token, defaulting to AP |
| POST/GET/DELETE | `/mcp` | MCP Streamable HTTP endpoint (requires Bearer token) |
| POST | `/public` | Login-free MCP endpoint for a gateway: read-only market data, fundamentals, news and research tools only, stateless JSON responses. The caller's `Authorization: Bearer` token is forwarded to OpenAPI as-is on every request; a missing or upstream-rejected token gets `401` with `WWW-Authenticate: Bearer error="invalid_token"` (no OAuth metadata). Upstream 403/429/5xx come back as `isError` tool results and are never retried. Only `Accept-Language` (sent upstream as `en`, `zh-CN` or `zh-HK` by its preferred tag; English when the caller sends none, `*` or another language), `X-Forwarded-For`, `X-Real-IP`, `X-Request-Id`, `traceparent` and `tracestate` are forwarded |
| GET | `/public/tools.json` | Tool manifest for `/public` |

Prometheus metrics are served at `GET /metrics` on a separate internal listener, never on the public port (there `/metrics` returns `404`): `--metrics-bind` (default: the `--bind` IP on port `9090`, so `0.0.0.0:9090` in the container; `127.0.0.1:9090` when TLS is on, since the server then faces the internet; `off` disables it). Point the scraper there and do not route that port publicly. If an address you set overlaps `--bind` or cannot be bound, startup fails; if the default does, the server runs without metrics and the startup banner says why. Without TLS but reachable from the internet (e.g. a VM behind a load balancer that terminates TLS), set `--metrics-bind 127.0.0.1:9090` or `off`, since the default follows the `--bind` IP. Locally on macOS, a Prometheus already listening on `*:9090` does not stop the default `127.0.0.1:9090` from binding, and `localhost:9090` then reaches this server; pass `--metrics-bind` with another port, or `off`. Metrics (labelled by `client`, `tool_name` and similar; no account or user data): `mcp_auth_expired_total`, `mcp_fx_rate_cache_total`, `mcp_oauth_authorize_total`, `mcp_oauth_revoke_total`, `mcp_oauth_token_total`, `mcp_skill_requests_total`, `mcp_task_requests_total`, `mcp_tool_backoff_retries_total`, `mcp_tool_call_duration_seconds`, `mcp_tool_call_errors_total`, `mcp_tool_calls_total`, `mcp_tool_jq_errors_total`, `mcp_tool_legacy_param_total`, `mcp_tool_output_schema_violations_total`, `mcp_tool_response_bytes`, `mcp_tool_response_truncated_total`, `mcp_tool_terminal_degraded_total`.

</details>

## Development

```bash
cargo +nightly fmt      # format
cargo clippy            # lint
cargo test              # test
```

## License

Released under the [MIT License](LICENSE).
