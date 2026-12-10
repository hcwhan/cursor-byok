//! Ranks localized command names and keywords without changing the order of equal matches.
export interface Command {
  id: string;
  label: string;
  keywords?: string;
  run: () => void | Promise<void>;
}
const normalize = (s: string) => s.normalize("NFD").replace(/\p{M}/gu, "").toLocaleLowerCase().trim();
function score(text: string, query: string) {
  if (text === query) return 0;
  const start = text.indexOf(query);
  if (start >= 0) return 1 + start / (text.length + 1);
  let index = -1, gaps = 0;
  for (const char of query) {
    const next = text.indexOf(char, index + 1);
    if (next < 0) return Infinity;
    gaps += next - index - 1;
    index = next;
  }
  return 2 + gaps / (text.length + 1);
}
export function filterCommands<T extends Pick<Command, "label" | "keywords">>(items: T[], input: string): T[] {
  const query = normalize(input);
  if (!query) return items;
  return items.map((item) => ({
    item,
    rank: Math.min(score(normalize(item.label), query), 3 + score(normalize(item.keywords ?? ""), query)),
  }))
    .filter(({ rank }) => Number.isFinite(rank)).sort((a, b) => a.rank - b.rank).map(({ item }) => item);
}
export function moveSelection(index: number, direction: 1 | -1, count: number) {
  return count ? (index + direction + count) % count : -1;
}

type CommandContext = {
  navigate: (to: string) => void;
  minimal: boolean | null;
  toggleMinimal: () => Promise<void>;
  refresh: () => Promise<void>;
  clearFaults: () => Promise<void>;
  activate: (id: string) => Promise<void>;
  presets: { id: string; name: string }[];
  activePreset: string | null;
};
export function callsLocation(q: string, call?: string) {
  const params = new URLSearchParams({ q });
  if (call) params.set("call", call);
  return "/calls?" + params;
}
export function createCommands(ctx: CommandContext): Command[] {
  const pages = [
    ["/", t("数据概览"), "overview home"],
    ["/calls", t("调用详细"), "calls traces"],
    ["/snapshot", t("态势快照"), "snapshot health"],
    ["/harness/cursor", "Grok Build", "grok build cursor models providers"],
    ["/agent", t("Agent 设置"), "agent minimal semantic search browser devtools local run"],
    ["/plugins", t("插件配置"), "plugins"],
    ["/settings", t("系统设置"), "settings"],
  ];
  return [
    ...pages.map(([path, label, keywords]) => ({ id: path, label, keywords, run: () => ctx.navigate(path) })),
    { id: "refresh", label: t("刷新总览"), keywords: "refresh overview", run: ctx.refresh },
    ...(ctx.minimal === null ? [] : [{
      id: "minimal",
      label: ctx.minimal ? t("关闭极简模式") : t("开启极简模式"),
      keywords: "minimal mode",
      run: ctx.toggleMinimal,
    }]),
    { id: "clear-drills", label: t("清除全部演练"), keywords: "clear faults drills", run: ctx.clearFaults },
    ...ctx.presets.filter((p) => p.id !== ctx.activePreset).map((p) => ({
      id: "preset:" + p.id,
      label: t("激活预设：{name}", { name: p.name }),
      keywords: "activate preset " + p.name,
      run: () => ctx.activate(p.id),
    })),
  ];
}
