//! Translates call filters and time-range presets into server page and summary queries.
import type { CallFilterAgent, CallFiltersQuery } from "../../shared/api";

export type CallRangePreset = "today" | "7d" | "30d" | "all" | "custom";

export type CallFilters = {
  range: CallRangePreset;
  from: string;
  to: string;
  status: NonNullable<CallFiltersQuery["status"]>;
  model: string;
  conversation_id: string;
  agent: string;
  error_kind: string;
  q: string;
};

export const EMPTY_CALL_FILTERS: CallFilters = {
  range: "today",
  from: "",
  to: "",
  status: "all",
  model: "",
  conversation_id: "",
  agent: "",
  error_kind: "",
  q: "",
};

export const CALL_PAGE_SIZE = 50;
const DAY_MS = 24 * 60 * 60_000;

export function callTimeBounds(filters: Pick<CallFilters, "range" | "from" | "to">, cutoff: number): {
  from_ms: number | undefined;
  to_ms: number;
} {
  if (filters.range === "custom") {
    return {
      from_ms: filters.from ? new Date(filters.from).getTime() : undefined,
      to_ms: filters.to ? Math.min(new Date(filters.to).getTime(), cutoff) : cutoff,
    };
  }
  if (filters.range === "today") {
    const start = new Date(cutoff);
    start.setHours(0, 0, 0, 0);
    return { from_ms: start.getTime(), to_ms: cutoff };
  }
  if (filters.range === "7d") {
    return { from_ms: cutoff - 7 * DAY_MS, to_ms: cutoff };
  }
  if (filters.range === "30d") {
    return { from_ms: cutoff - 30 * DAY_MS, to_ms: cutoff };
  }
  return { from_ms: undefined, to_ms: cutoff };
}

export function callSummaryQuery(filters: CallFilters, cutoff: number): CallFiltersQuery {
  const { from_ms, to_ms } = callTimeBounds(filters, cutoff);
  return {
    from_ms,
    to_ms,
    status: filters.status,
    model: filters.model.trim() || undefined,
    conversation_id: filters.conversation_id.trim() || undefined,
    agent: filters.agent.trim() || undefined,
    error_kind: filters.error_kind || undefined,
    q: filters.q.trim() || undefined,
  };
}

export function callPageQuery(filters: CallFilters, page: number, cutoff: number): CallFiltersQuery {
  return {
    ...callSummaryQuery(filters, cutoff),
    limit: CALL_PAGE_SIZE + 1,
    offset: (page - 1) * CALL_PAGE_SIZE,
  };
}

export function readCallPage<T>(rows: T[]) {
  return { calls: rows.slice(0, CALL_PAGE_SIZE), hasMore: rows.length > CALL_PAGE_SIZE };
}

export function callAgentFilterCounts(agents: CallFilterAgent[]) {
  const counts = { root: 0, subagent: 0, unknown: 0 };
  for (const agent of agents) {
    if (agent.run_kind === "root") {
      counts.root += agent.calls;
    } else if (agent.run_kind === "subagent") {
      counts.subagent += agent.calls;
    } else {
      counts.unknown += agent.calls;
    }
  }
  return counts;
}
