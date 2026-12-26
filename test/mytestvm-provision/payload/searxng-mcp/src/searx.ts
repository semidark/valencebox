import * as cheerio from "cheerio";
import type { Config } from "./config.js";
import type {
  InstanceStatus,
  SearchHit,
  SearchOutcome,
  SearchParams,
} from "./types.js";

interface CacheEntry {
  expiresAt: number;
  value: SearchOutcome;
}

interface InstanceState {
  baseUrl: string;
  cooldownUntil: number;
  jsonUnsupported: boolean;
  lastError?: string;
  lastRequestAt: number;
  lastOkAt?: number;
}

interface FetchResult {
  status: number;
  contentType: string;
  body: string;
  retryAfterMs?: number;
}

interface HtmlParseResult {
  results: SearchHit[];
  suggestions: string[];
  corrections: string[];
  isSearchPage: boolean;
}

class InstanceError extends Error {
  constructor(
    message: string,
    readonly cooldownMs: number,
  ) {
    super(message);
    this.name = "InstanceError";
  }
}

class BlockedError extends InstanceError {
  constructor() {
    super(
      "blocked by an anti-bot challenge (needs a JavaScript-capable browser)",
      10 * 60_000,
    );
    this.name = "BlockedError";
  }
}

class RateLimitError extends InstanceError {
  constructor(retryAfterMs: number) {
    super("rate limited (HTTP 429)", Math.min(Math.max(retryAfterMs, 10_000), 15 * 60_000));
    this.name = "RateLimitError";
  }
}

class UnsupportedJsonError extends InstanceError {
  constructor(message: string) {
    super(message, 0);
    this.name = "UnsupportedJsonError";
  }
}

const BLOCK_MARKERS = [
  "verifying your browser",
  "making sure you're not a bot",
  "making sure you&#39;re not a bot",
  "security check - ",
  "checking your browser",
  "just a moment...",
  "enable javascript and cookies to continue",
  "cf-challenge",
  "challenge-platform",
  "/.within.website/",
  "anubis",
];

const CACHE_LIMIT = 200;

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function parseRetryAfter(header: string | null): number | undefined {
  if (!header) return undefined;
  const seconds = Number(header);
  if (Number.isFinite(seconds) && seconds >= 0) {
    return Math.min(seconds * 1000, 15 * 60_000);
  }
  const date = Date.parse(header);
  if (Number.isFinite(date)) {
    return Math.min(Math.max(0, date - Date.now()), 15 * 60_000);
  }
  return undefined;
}

function cacheKey(params: SearchParams): string {
  return [
    params.query.trim().toLowerCase(),
    params.limit,
    params.categories ?? "",
    params.engines ?? "",
    params.language,
    params.pageno,
    params.timeRange ?? "",
    params.safesearch,
  ].join("\u001f");
}

function looksBlocked(body: string, contentType: string): boolean {
  if (contentType.toLowerCase().includes("json")) return false;
  const sample = body.slice(0, 20_000).toLowerCase();
  return BLOCK_MARKERS.some((marker) => sample.includes(marker));
}

function str(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function cleanText(input: string): string {
  return input
    .replace(/<[^>]*>/g, " ")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, '"')
    .replace(/&#0?39;|&apos;/gi, "'")
    .replace(/\s+/g, " ")
    .trim();
}

function clip(input: string, maxLength: number): string {
  if (input.length <= maxLength) return input;
  return `${input.slice(0, maxLength - 1).trimEnd()}…`;
}

function normalizeResultUrl(href: string | undefined, baseUrl: string): string {
  if (!href) return "";
  const raw = href.trim();
  if (!raw || raw.startsWith("#") || raw.toLowerCase().startsWith("javascript:")) return "";
  try {
    const url = new URL(raw, baseUrl);
    if (url.protocol !== "http:" && url.protocol !== "https:") return "";
    // Some instances wrap result links in a redirect endpoint.
    if (/\/(redirect|url)\/?$/.test(url.pathname)) {
      const target = url.searchParams.get("url");
      if (target) return target;
    }
    return url.toString();
  } catch {
    return "";
  }
}

function normalizeEngines(raw: Record<string, unknown>): string[] {
  if (Array.isArray(raw.engines)) {
    return [...new Set(raw.engines.filter((item): item is string => typeof item === "string"))];
  }
  if (typeof raw.engine === "string" && raw.engine) return [raw.engine];
  return [];
}

function normalizeStringList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value
    .map((item) => (typeof item === "string" ? cleanText(item) : ""))
    .filter(Boolean);
}

function normalizeAnswers(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const answers: string[] = [];
  for (const item of value) {
    if (typeof item === "string") {
      const text = cleanText(item);
      if (text) answers.push(text);
    } else if (item && typeof item === "object") {
      const answer = (item as Record<string, unknown>).answer;
      if (typeof answer === "string") {
        const text = cleanText(answer);
        if (text) answers.push(text);
      }
    }
  }
  return answers;
}

function normalizeUnresponsive(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    if (typeof item === "string") out.push(item);
    else if (Array.isArray(item)) {
      const engine = typeof item[0] === "string" ? item[0] : "engine";
      const reason = typeof item[1] === "string" ? item[1] : "unresponsive";
      out.push(`${engine}: ${reason}`);
    }
  }
  return out;
}

function outcomeFromJson(
  instance: string,
  params: SearchParams,
  data: Record<string, unknown>,
): SearchOutcome {
  if (!Array.isArray(data.results)) {
    throw new UnsupportedJsonError("JSON response has no results array");
  }

  const results: SearchHit[] = [];
  for (const raw of data.results) {
    if (results.length >= params.limit) break;
    if (!raw || typeof raw !== "object") continue;
    const item = raw as Record<string, unknown>;
    const url = str(item.url).trim();
    if (!url) continue;
    const title = cleanText(str(item.title)) || url;
    const hit: SearchHit = {
      title,
      url,
      snippet: clip(cleanText(str(item.content) || str(item.snippet)), 700),
      engines: normalizeEngines(item),
    };
    const published = str(item.publishedDate) || str(item.published_date);
    if (published) hit.published = published;
    const category = str(item.category);
    if (category) hit.category = category;
    if (typeof item.score === "number") hit.score = item.score;
    results.push(hit);
  }

  const outcome: SearchOutcome = {
    query: params.query,
    instance,
    via: "json",
    results,
    answers: normalizeAnswers(data.answers),
    suggestions: normalizeStringList(data.suggestions),
    corrections: normalizeStringList(data.corrections),
    unresponsiveEngines: normalizeUnresponsive(data.unresponsive_engines),
  };
  if (typeof data.number_of_results === "number") {
    outcome.totalResults = data.number_of_results;
  }
  return outcome;
}

function parseHtml(body: string, limit: number): HtmlParseResult {
  const $ = cheerio.load(body);
  const results: SearchHit[] = [];
  const seen = new Set<string>();

  $("article.result").each((_, element) => {
    if (results.length >= limit) return false;
    const $el = $(element);

    const $heading = $el.find("h3").first();
    const $headingLink = $heading.find("a[href]").first();
    const $link = $headingLink.length
      ? $headingLink
      : $el.find("a.result__a, a.result-link, a.url_header, a[href]").first();
    const href = $link.attr("href") ?? $el.find("a[href]").first().attr("href");
    const url = normalizeResultUrl(href, "https://example.invalid/");
    if (!url || seen.has(url)) return;

    const title =
      cleanText($link.text()) ||
      cleanText($el.find("img[alt]").first().attr("alt") ?? "") ||
      url;
    const snippet = cleanText(
      $el
        .find(".result__snippet, p.content, .content, .result-content")
        .first()
        .text(),
    );
    const engines = [
      ...new Set(
        $el
          .find(".engine, .engines span")
          .toArray()
          .map((node) => cleanText($(node).text()))
          .filter(Boolean),
      ),
    ];
    const timeEl = $el.find("time").first();
    const published = timeEl.attr("datetime")?.trim() || cleanText(timeEl.text()) || undefined;
    const classAttr = $el.attr("class") ?? "";
    const category = /(?:^|\s)category-([a-z0-9_-]+)/i.exec(classAttr)?.[1];

    const hit: SearchHit = {
      title,
      url,
      snippet: clip(snippet, 700),
      engines,
    };
    if (published) hit.published = published;
    if (category) hit.category = category;
    seen.add(url);
    results.push(hit);
  });

  const suggestions = $(".suggestions a, #suggestions a, .suggestion a")
    .toArray()
    .map((node) => cleanText($(node).text()))
    .filter(Boolean);
  const corrections = $(".correction, #correction")
    .toArray()
    .map((node) => cleanText($(node).text()))
    .filter(Boolean);
  const isSearchPage =
    results.length > 0 || $("input[name='q'], #search_form, form.search").length > 0;

  return { results, suggestions, corrections, isSearchPage };
}

function outcomeFromHtml(
  instance: string,
  params: SearchParams,
  parsed: HtmlParseResult,
): SearchOutcome {
  return {
    query: params.query,
    instance,
    via: "html",
    results: parsed.results,
    answers: [],
    suggestions: parsed.suggestions,
    corrections: parsed.corrections,
    unresponsiveEngines: [],
  };
}

export class SearxClient {
  private readonly states: InstanceState[];
  private readonly cache = new Map<string, CacheEntry>();

  constructor(private readonly config: Config) {
    this.states = config.instances.map((baseUrl) => ({
      baseUrl,
      cooldownUntil: 0,
      jsonUnsupported: false,
      lastRequestAt: 0,
    }));
  }

  async search(params: SearchParams): Promise<SearchOutcome> {
    const key = cacheKey(params);
    const cached = this.cache.get(key);
    if (cached) {
      if (cached.expiresAt > Date.now()) return { ...cached.value, cached: true };
      this.cache.delete(key);
    }

    const now = Date.now();
    const ready = this.states.filter((state) => state.cooldownUntil <= now);
    const cooling = this.states.filter((state) => state.cooldownUntil > now);

    // If everything is cooling down, still try whichever recovers soonest rather
    // than failing outright.
    let candidates =
      ready.length > 0
        ? ready
        : [...cooling].sort((a, b) => a.cooldownUntil - b.cooldownUntil).slice(0, 1);

    candidates = [...candidates].sort((a, b) => {
      const aOk = a.lastOkAt ?? 0;
      const bOk = b.lastOkAt ?? 0;
      if (aOk !== bOk) return bOk - aOk;
      const aJson = a.jsonUnsupported ? 1 : 0;
      const bJson = b.jsonUnsupported ? 1 : 0;
      if (aJson !== bJson) return aJson - bJson;
      return 0;
    });

    const failures: string[] = [];
    for (const state of candidates) {
      try {
        const outcome = await this.searchInstance(state, params);
        state.lastOkAt = Date.now();
        state.lastError = undefined;
        this.cacheSet(key, outcome);
        return outcome;
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        state.lastError = message;
        if (err instanceof InstanceError && err.cooldownMs > 0) {
          state.cooldownUntil = Date.now() + err.cooldownMs;
        }
        failures.push(`${state.baseUrl}: ${message}`);
      }
    }

    throw new Error(
      `All SearXNG instances failed. ${failures.join("; ")}. ` +
        'Check the "instances" tool for status, or set SEARXNG_URL / SEARXNG_INSTANCES to a working instance (see https://searx.space).',
    );
  }

  async instanceStatuses(probe: boolean): Promise<InstanceStatus[]> {
    return Promise.all(
      this.states.map(async (state): Promise<InstanceStatus> => {
        let health: InstanceStatus["health"];
        if (probe) {
          const startedAt = Date.now();
          try {
            const response = await this.request(
              state,
              `${state.baseUrl}/healthz`,
              "text/plain",
            );
            health = {
              ok: response.status === 200,
              status: response.status,
              latencyMs: Date.now() - startedAt,
            };
          } catch (err) {
            health = {
              ok: false,
              latencyMs: Date.now() - startedAt,
              error: err instanceof Error ? err.message : String(err),
            };
          }
        }

        const status: InstanceStatus = {
          url: state.baseUrl,
          cooldownSeconds: Math.max(0, Math.ceil((state.cooldownUntil - Date.now()) / 1000)),
          jsonUnsupported: state.jsonUnsupported,
        };
        if (state.lastError) status.lastError = state.lastError;
        if (state.lastOkAt) status.lastOkAt = new Date(state.lastOkAt).toISOString();
        if (health) status.health = health;
        return status;
      }),
    );
  }

  private async searchInstance(
    state: InstanceState,
    params: SearchParams,
  ): Promise<SearchOutcome> {
    if (this.config.jsonMode !== "off" && !state.jsonUnsupported) {
      try {
        return await this.searchJson(state, params);
      } catch (err) {
        if (!(err instanceof UnsupportedJsonError)) throw err;
        state.jsonUnsupported = true;
      }
    }
    return await this.searchHtml(state, params);
  }

  private async searchJson(state: InstanceState, params: SearchParams): Promise<SearchOutcome> {
    const url = this.buildUrl(state, params, true);
    const response = await this.request(state, url, "application/json, text/plain;q=0.5");
    const { status, contentType, body } = response;

    if (status === 429) throw new RateLimitError(response.retryAfterMs ?? 60_000);
    if (status === 400 || status === 403 || status === 404 || status === 405) {
      if (looksBlocked(body, contentType)) throw new BlockedError();
      throw new UnsupportedJsonError(`JSON API unavailable (HTTP ${status})`);
    }
    if (status >= 500) throw new InstanceError(`server error (HTTP ${status})`, 60_000);
    if (status !== 200) throw new InstanceError(`unexpected HTTP ${status}`, 30_000);

    const lowerType = contentType.toLowerCase();
    if (lowerType.includes("json") || body.trimStart().startsWith("{")) {
      let parsed: unknown;
      try {
        parsed = JSON.parse(body);
      } catch {
        throw new UnsupportedJsonError("JSON API returned invalid JSON");
      }
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        throw new UnsupportedJsonError("JSON API returned unexpected data");
      }
      return outcomeFromJson(
        state.baseUrl,
        params,
        parsed as Record<string, unknown>,
      );
    }

    // Some instances ignore format=json and serve the HTML results page instead.
    const html = parseHtml(body, params.limit);
    if (html.results.length > 0 || html.isSearchPage) {
      state.jsonUnsupported = true;
      return outcomeFromHtml(state.baseUrl, params, html);
    }
    if (looksBlocked(body, contentType)) throw new BlockedError();
    throw new UnsupportedJsonError("JSON API unavailable (got HTML instead of JSON)");
  }

  private async searchHtml(state: InstanceState, params: SearchParams): Promise<SearchOutcome> {
    const url = this.buildUrl(state, params, false);
    const response = await this.request(
      state,
      url,
      "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
    );
    const { status, contentType, body } = response;

    if (status === 429) throw new RateLimitError(response.retryAfterMs ?? 60_000);
    if (status >= 500) throw new InstanceError(`server error (HTTP ${status})`, 60_000);
    if (status !== 200) {
      if (looksBlocked(body, contentType)) throw new BlockedError();
      throw new InstanceError(`unexpected HTTP ${status}`, 30_000);
    }

    const html = parseHtml(body, params.limit);
    if (html.results.length === 0) {
      if (looksBlocked(body, contentType)) throw new BlockedError();
      if (!html.isSearchPage) throw new InstanceError("unrecognized response page", 60_000);
    }
    return outcomeFromHtml(state.baseUrl, params, html);
  }

  private buildUrl(state: InstanceState, params: SearchParams, json: boolean): string {
    const url = new URL(`${state.baseUrl}/search`);
    url.searchParams.set("q", params.query);
    if (params.categories) url.searchParams.set("categories", params.categories);
    if (params.engines) url.searchParams.set("engines", params.engines);
    if (params.language) url.searchParams.set("language", params.language);
    if (params.pageno > 1) url.searchParams.set("pageno", String(params.pageno));
    if (params.timeRange) url.searchParams.set("time_range", params.timeRange);
    url.searchParams.set("safesearch", String(params.safesearch));
    if (json) url.searchParams.set("format", "json");
    return url.toString();
  }

  private async request(
    state: InstanceState,
    url: string,
    accept: string,
  ): Promise<FetchResult> {
    const waitMs = this.config.minIntervalMs - (Date.now() - state.lastRequestAt);
    if (waitMs > 0) await sleep(waitMs);
    state.lastRequestAt = Date.now();

    try {
      const response = await fetch(url, {
        headers: {
          "User-Agent": this.config.userAgent,
          Accept: accept,
        },
        redirect: "follow",
        signal: AbortSignal.timeout(this.config.timeoutMs),
      });
      const body = await response.text();
      return {
        status: response.status,
        contentType: response.headers.get("content-type") ?? "",
        body,
        retryAfterMs: parseRetryAfter(response.headers.get("retry-after")),
      };
    } catch (err) {
      let reason: string;
      if (
        err instanceof Error &&
        (err.name === "TimeoutError" || err.name === "AbortError")
      ) {
        reason = `timed out after ${Math.round(this.config.timeoutMs / 1000)}s`;
      } else if (err instanceof Error) {
        const cause = (err as Error & { cause?: unknown }).cause;
        reason = cause instanceof Error ? `${err.message}: ${cause.message}` : err.message;
      } else {
        reason = String(err);
      }
      throw new InstanceError(reason, 30_000);
    }
  }

  private cacheSet(key: string, value: SearchOutcome): void {
    const ttl = this.config.cacheTtlMs;
    if (ttl <= 0) return;

    if (this.cache.size >= CACHE_LIMIT) {
      const now = Date.now();
      for (const [entryKey, entry] of this.cache) {
        if (entry.expiresAt <= now) this.cache.delete(entryKey);
      }
      while (this.cache.size >= CACHE_LIMIT) {
        const oldestKey = this.cache.keys().next().value;
        if (oldestKey === undefined) break;
        this.cache.delete(oldestKey);
      }
    }
    this.cache.set(key, { expiresAt: Date.now() + ttl, value });
  }
}
