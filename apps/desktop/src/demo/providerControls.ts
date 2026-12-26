//! Keeps demo provider order and switching presets in memory.
import type { Model, PresetInput, Presets, ProviderPreset } from "../shared/api";
import { type DemoRoutes, fail } from "./router.ts";

export function providerControls(models: () => Model[], reorder: (ids: string[]) => string[]) {
  const initial = models();
  const state: Presets = {
    active_preset_id: null,
    presets: [
      {
        id: "daily",
        name: "Daily",
        note: "",
        model_hashes: initial.slice(0, 3).map((m) => m.model_hash),
        updated_at_ms: Date.now(),
      },
      {
        id: "low-latency",
        name: "Low latency",
        note: "",
        model_hashes: initial.slice(4, 6).map((m) => m.model_hash),
        updated_at_ms: Date.now(),
      },
    ],
  };
  const storageKey = "moonshot.demo.presets.v1";
  try {
    const saved = JSON.parse(globalThis.localStorage?.getItem(storageKey) ?? "null") as Presets | null;
    if (
      saved && Array.isArray(saved.presets) &&
      saved.presets.every((p) =>
        typeof p.id === "string" && typeof p.name === "string" &&
        typeof p.note === "string" && Array.isArray(p.model_hashes) && p.model_hashes.every((h) => typeof h === "string")
      )
    ) {
      state.presets = saved.presets;
      const active = state.presets.find((p) =>
        p.id === saved.active_preset_id && p.model_hashes.every((h) => initial.some((m) => m.model_hash === h))
      );
      state.active_preset_id = active?.id ?? null;
      if (active) reorder(active.model_hashes);
    }
  } catch { /* Demo storage may be unavailable in an embedded preview. */ }
  const persist = () => {
    try {
      globalThis.localStorage?.setItem(storageKey, JSON.stringify(state));
    } catch { /* In-memory editing still works. */ }
  };
  const exists = (hash: string) => models().some((m) => m.model_hash === hash);
  const preset = (id: string) => state.presets.find((p) => p.id === id) ?? fail(404, t("预设不存在"));
  const save = (body: unknown, id?: string) => {
    const { name, note, model_hashes } = body as PresetInput;
    if (
      !name?.trim() || !Array.isArray(model_hashes) || !model_hashes.length || !model_hashes.every(exists) ||
      new Set(model_hashes).size !== model_hashes.length
    ) fail(400, t("请填写名称并选择有效模型"));
    const value: ProviderPreset = {
      id: id ?? crypto.randomUUID(),
      name: name.trim(),
      note: note?.trim() ?? "",
      model_hashes,
      updated_at_ms: Date.now(),
    };
    if (id) Object.assign(preset(id), value);
    else state.presets.push(value);
    persist();
    return { ...state, preset: value };
  };
  const routes: DemoRoutes = {
    "GET /provider/presets": () => state,
    "POST /provider/presets": ({ body }) => save(body),
    "PUT /provider/presets/:id": ({ args: [id], body }) => save(body, id),
    "DELETE /provider/presets/:id": ({ args: [id] }) => {
      preset(id);
      state.presets = state.presets.filter((p) => p.id !== id);
      if (state.active_preset_id === id) state.active_preset_id = null;
      persist();
      return state;
    },
    "POST /provider/presets/:id/activate": ({ args: [id] }) => {
      const selected = preset(id).model_hashes;
      if (!selected.every(exists)) fail(409, t("模型配置已发生变化，请刷新后重试"));
      const applied_model_hashes = reorder(selected);
      state.active_preset_id = id;
      persist();
      return { ...state, applied_model_hashes };
    },
  };
  return {
    routes,
    presets: state,
    test() {
      return {
        duration_ms: 1284,
        first_valid_response_ms: 418,
        output_tokens: 42,
        tokens_per_second: 38.6,
        tokens_estimated: false,
        output: "Demo OK",
      };
    },
  };
}
