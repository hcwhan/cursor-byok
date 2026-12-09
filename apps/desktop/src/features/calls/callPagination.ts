//! Translates call filters into server requests and consumes one lookahead row for pagination.
import type { CallFiltersQuery } from "../../shared/api";

export type CallFilters = {
  from: string;
  to: string;
  status: NonNullable<CallFiltersQuery["status"]>;
  model: string;
  error_kind: string;
  q: string;
};

export const EMPTY_CALL_FILTERS: CallFilters = {
  from: "", to: "", status: "all", model: "", error_kind: "", q: "",
};

const PAGE_SIZE = 50;

export function callPageQuery(filters: CallFilters, page: number, cutoff: number): CallFiltersQuery {
  return {
    limit: PAGE_SIZE + 1,
    offset: (page - 1) * PAGE_SIZE,
    from_ms: filters.from ? new Date(filters.from).getTime() : undefined,
    to_ms: filters.to ? Math.min(new Date(filters.to).getTime(), cutoff) : cutoff,
    status: filters.status,
    model: filters.model.trim() || undefined,
    error_kind: filters.error_kind || undefined,
    q: filters.q.trim() || undefined,
  };
}

export function readCallPage<T>(rows: T[]) {
  return { calls: rows.slice(0, PAGE_SIZE), hasMore: rows.length > PAGE_SIZE };
}
