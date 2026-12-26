export const VERSION = "0.1.0";

export interface Config {
  instances: string[];
  timeoutMs: number;
  cacheTtlMs: number;
  language: string;
  userAgent: string;
  jsonMode: "auto" | "off";
  minIntervalMs: number;
}

/**
 * Public instances that have historically allowed the JSON API.
 * They are tried in order (instances that have worked recently are preferred),
 * and any that are rate-limited, down, or behind an anti-bot challenge are
 * skipped temporarily in favour of the next one.
 */
const DEFAULT_INSTANCES = [
  "https://searxng.world",
  "https://searx.be",
  "https://search.inetol.net",
  "https://baresearch.org",
  "https://searx.work",
  "https://priv.au",
  "https://opnxng.com",
];

function normalizeBaseUrl(raw: string): string | undefined {
  try {
    const url = new URL(raw.trim());
    if (url.protocol !== "http:" && url.protocol !== "https:") return undefined;
    url.hash = "";
    url.search = "";
    return url.toString().replace(/\/+$/, "");
  } catch {
    return undefined;
  }
}

function intFromEnv(value: string | undefined, fallback: number, min: number, max: number): number {
  if (!value) return fallback;
  const parsed = Number.parseInt(value, 10);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(max, Math.max(min, parsed));
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): Config {
  const rawInstances = (env.SEARXNG_INSTANCES ?? env.SEARXNG_URL ?? "").trim();
  let instances = DEFAULT_INSTANCES;

  if (rawInstances) {
    const parsed = rawInstances
      .split(/[\s,]+/)
      .map(normalizeBaseUrl)
      .filter((value): value is string => Boolean(value));
    if (parsed.length === 0) {
      throw new Error(
        `No valid instance URL found in SEARXNG_URL/SEARXNG_INSTANCES (${rawInstances!}). Expected something like https://searx.example.com`,
      );
    }
    instances = [...new Set(parsed)];
  }

  return {
    instances,
    timeoutMs: intFromEnv(env.SEARXNG_TIMEOUT_MS, 15_000, 1_000, 60_000),
    cacheTtlMs: intFromEnv(env.SEARXNG_CACHE_TTL_MS, 300_000, 0, 3_600_000),
    language: env.SEARXNG_LANGUAGE?.trim() || "en",
    userAgent: env.SEARXNG_USER_AGENT?.trim() || `searxng-mcp/${VERSION} (MCP server)`,
    jsonMode: env.SEARXNG_JSON?.trim().toLowerCase() === "off" ? "off" : "auto",
    minIntervalMs: intFromEnv(env.SEARXNG_MIN_INTERVAL_MS, 1_000, 0, 60_000),
  };
}
