#!/usr/bin/env node
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { z } from "zod";
import { loadConfig, VERSION } from "./config.js";
import { SearxClient } from "./searx.js";
import type { SearchParams } from "./types.js";

const SEARCH_DESCRIPTION = [
  "Search the web through public SearXNG metasearch instances (which aggregate Google, Bing, DuckDuckGo, Wikipedia and others).",
  "Returns JSON with query, the instance used, and results [{title, url, snippet, engines, published?, category?}], plus answers, suggestions and corrections when available.",
  "Handles instance fallback, short-lived caching and per-instance rate-limit cooldowns automatically.",
  "Cite the result URLs you rely on, and use the \"instances\" tool if searches fail.",
].join(" ");

const INSTRUCTIONS = [
  "Use the searxng server's search tool for web searches instead of any built-in web search.",
  "It queries public SearXNG instances and returns titles, URLs and snippets; cite the URLs in your answers.",
  "Prefer specific queries and add categories/time_range when helpful. Avoid repeating identical queries, since public instances rate-limit aggressively.",
].join(" ");

async function main(): Promise<void> {
  const config = loadConfig();
  const client = new SearxClient(config);

  // Small CLI escape hatches for debugging without an MCP client.
  const args = process.argv.slice(2);
  if (args[0] === "--search") {
    const query = args.slice(1).join(" ").trim();
    if (!query) {
      console.error('Usage: searxng-mcp --search "your query"');
      process.exit(2);
    }
    const outcome = await client.search({
      query,
      limit: 10,
      language: config.language,
      pageno: 1,
      safesearch: 0,
    });
    process.stdout.write(`${JSON.stringify(outcome, null, 2)}\n`);
    return;
  }
  if (args[0] === "--instances") {
    const instances = await client.instanceStatuses(true);
    process.stdout.write(`${JSON.stringify({ instances }, null, 2)}\n`);
    return;
  }

  const server = new McpServer(
    { name: "searxng", version: VERSION },
    { instructions: INSTRUCTIONS },
  );

  server.registerTool(
    "search",
    {
      title: "Search the web with SearXNG",
      description: SEARCH_DESCRIPTION,
      inputSchema: {
        query: z
          .string()
          .min(1)
          .describe(
            "Search query. Supports engine operators such as quoted phrases, site:example.com, -term and !bang.",
          ),
        limit: z
          .number()
          .int()
          .min(1)
          .max(30)
          .default(10)
          .describe("Maximum number of results to return (1-30, default 10)."),
        categories: z
          .string()
          .optional()
          .describe(
            "Comma-separated SearXNG categories, e.g. general, news, images, science, it.",
          ),
        engines: z
          .string()
          .optional()
          .describe("Comma-separated engine names, e.g. google,duckduckgo,wikipedia."),
        language: z
          .string()
          .optional()
          .describe(
            "Language code such as en, de or all. Defaults to the server setting.",
          ),
        pageno: z
          .number()
          .int()
          .min(1)
          .max(10)
          .default(1)
          .describe("Result page number (default 1)."),
        time_range: z
          .enum(["day", "week", "month", "year"])
          .optional()
          .describe("Restrict results to the last day, week, month or year."),
        safesearch: z
          .number()
          .int()
          .min(0)
          .max(2)
          .default(0)
          .describe("Safe search level: 0 off, 1 moderate, 2 strict."),
      },
    },
    async (raw) => {
      const params: SearchParams = {
        query: raw.query,
        limit: raw.limit ?? 10,
        language: raw.language?.trim() || config.language,
        pageno: raw.pageno ?? 1,
        safesearch: (raw.safesearch ?? 0) as 0 | 1 | 2,
      };
      if (raw.categories?.trim()) params.categories = raw.categories.trim();
      if (raw.engines?.trim()) params.engines = raw.engines.trim();
      if (raw.time_range) params.timeRange = raw.time_range;

      try {
        const outcome = await client.search(params);
        return {
          content: [{ type: "text" as const, text: JSON.stringify(outcome, null, 2) }],
        };
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        return {
          content: [{ type: "text" as const, text: `SearXNG search failed: ${message}` }],
          isError: true,
        };
      }
    },
  );

  server.registerTool(
    "instances",
    {
      title: "Check SearXNG instances",
      description:
        "List the configured SearXNG instances with their cooldown/JSON-API state, and (by default) run a live /healthz check. Useful when a search fails or to verify which instance is being used.",
      inputSchema: {
        probe: z
          .boolean()
          .default(true)
          .describe("Perform a live health check against each instance (default true)."),
      },
    },
    async (raw) => {
      const instances = await client.instanceStatuses(raw.probe ?? true);
      return {
        content: [{ type: "text" as const, text: JSON.stringify({ instances }, null, 2) }],
      };
    },
  );

  const transport = new StdioServerTransport();
  await server.connect(transport);
  console.error(
    `searxng-mcp ${VERSION} ready (${config.instances.length} configured instance${config.instances.length === 1 ? "" : "s"})`,
  );
}

main().catch((err) => {
  console.error(`searxng-mcp failed to start: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
