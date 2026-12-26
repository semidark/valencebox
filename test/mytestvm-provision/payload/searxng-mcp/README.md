# searxng-mcp

MCP server (stdio transport) that lets agents search the web through public
[SearXNG](https://searxng.world/) instances.

## Tools

| Tool | Purpose |
| --- | --- |
| `search` | Query SearXNG and return JSON results (`title`, `url`, `snippet`, `engines`, optional `published`/`category`), plus `answers`, `suggestions`, and `corrections`. Supports `categories`, `engines`, `language`, `pageno`, `time_range` (`day`/`week`/`month`/`year`), and `safesearch` (0-2). |
| `instances` | Show configured instances, cooldown/JSON state, and (optionally) live `/healthz` probe results. |

### Reliability and etiquette

- **JSON first, HTML fallback**: uses `format=json`; if an instance ignores it
  or returns HTML, the result page is parsed instead.
- **Instance fallback**: rotates across configured instances, skips instances
  that are cooling down, and remembers which one worked most recently.
- **Cooldowns**: HTTP 429 (honours `Retry-After`), anti-bot challenges, 5xx
  errors, and network failures put an instance in a temporary cooldown.
- **Caching**: identical queries are cached for a short time (default 5 min) to
  reduce load on public instances.
- **Pacing**: at least 1 request/second per instance by default.
- **Honest User-Agent**: `searxng-mcp/<version> (MCP server)`; override with
  `SEARXNG_USER_AGENT` if an instance requires something else.

Some public instances sit behind anti-bot challenges (Anubis, "Verifying your
browser", etc.) that block non-browser clients. Those are detected and skipped.
See <https://searx.space> for the public instance list.

## Configuration

Set environment variables in the MCP server entry (or shell):

| Variable | Default | Description |
| --- | --- | --- |
| `SEARXNG_URL` | — | Base URL of a single instance, e.g. `https://searxng.world`. |
| `SEARXNG_INSTANCES` | built-in list | Comma- or space-separated list of instance base URLs; takes precedence over `SEARXNG_URL`. |
| `SEARXNG_LANGUAGE` | `en` | Default search language (`all` to let instances decide). |
| `SEARXNG_TIMEOUT_MS` | `15000` | Per-request timeout. |
| `SEARXNG_CACHE_TTL_MS` | `300000` | Result cache TTL; `0` disables caching. |
| `SEARXNG_MIN_INTERVAL_MS` | `1000` | Minimum delay between requests to the same instance. |
| `SEARXNG_JSON` | `auto` | Set to `off` to force HTML scraping (skip the JSON API). |
| `SEARXNG_USER_AGENT` | `searxng-mcp/0.1.0 (MCP server)` | Override the `User-Agent` header. |

Default instance list (in order):

1. `https://searxng.world`
2. `https://searx.be`
3. `https://search.inetol.net`
4. `https://baresearch.org`
5. `https://searx.work`
6. `https://priv.au`
7. `https://opnxng.com`

Instances that allow the JSON API vary over time and by client IP; configure
your own preferred instance with `SEARXNG_URL` if needed.

## Build and run

Requires Node.js 20+ (installed here via nvm at `/root/.nvm`).

```sh
cd /root/searxng-mcp
npm install
npm run build
```

Run the MCP server (stdio):

```sh
/root/.local/bin/searxng-mcp
# or
npm start
```

Debug without an MCP client:

```sh
node dist/index.js --search "linux containers"
node dist/index.js --instances
npm run smoke        # end-to-end MCP client test
```

## OpenCode configuration

`~/.config/opencode/opencode.json`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "websearch": false,
  "mcp": {
    "servers": {
      "searxng": {
        "type": "local",
        "command": ["/root/.local/bin/searxng-mcp"],
        "environment": {
          // optional overrides
          // "SEARXNG_URL": "https://searxng.world",
          // "SEARXNG_LANGUAGE": "en"
        }
      }
    }
  }
}
```

With Code Mode enabled (default), the tools are available as
`tools.searxng.search(...)` and `tools.searxng.instances(...)` inside
`execute`. `"websearch": false` removes OpenCode's built-in web search tool so
searches go through SearXNG; `webfetch` (fetching a single URL) is unaffected.
