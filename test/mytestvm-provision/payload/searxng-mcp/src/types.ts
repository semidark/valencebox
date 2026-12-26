export type TimeRange = "day" | "week" | "month" | "year";

export interface SearchParams {
  query: string;
  limit: number;
  categories?: string;
  engines?: string;
  language: string;
  pageno: number;
  timeRange?: TimeRange;
  safesearch: 0 | 1 | 2;
}

export interface SearchHit {
  title: string;
  url: string;
  snippet: string;
  engines: string[];
  published?: string;
  category?: string;
  score?: number;
}

export interface SearchOutcome {
  query: string;
  instance: string;
  via: "json" | "html";
  results: SearchHit[];
  answers: string[];
  suggestions: string[];
  corrections: string[];
  unresponsiveEngines: string[];
  totalResults?: number;
  cached?: boolean;
}

export interface InstanceHealth {
  ok: boolean;
  status?: number;
  latencyMs: number;
  error?: string;
}

export interface InstanceStatus {
  url: string;
  cooldownSeconds: number;
  jsonUnsupported: boolean;
  lastError?: string;
  lastOkAt?: string;
  health?: InstanceHealth;
}
