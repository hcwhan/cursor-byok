//! Global command search, accessible from the toolbar and the platform keyboard shortcut.
import { useEffect, useId, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { api } from "../api";
import { callsLocation, type Command, createCommands, filterCommands, moveSelection } from "../commands/registry";
import { appStore } from "../store/appStore";
import { publishOperatorChange, refreshOperatorViews, useOperatorRevision } from "../store/operatorViews";
import { useResource } from "../store/useResource";
import { VirtualList } from "../virtual/VirtualList";
import type { VirtualListApi } from "../virtual/virtualTypes";
import { Modal } from "./Modal";
import { Button } from "./Button";
import { TextInput } from "./FormControls";
import { EmptyState } from "./EmptyState";
import { StatusBadge } from "./StatusBadge";
import { useMessage } from "./message";
import styles from "./CommandPalette.module.scss";

export function CommandPalette() {
  const [open, setOpen] = useState(false);
  const revision = useOperatorRevision(), navigate = useNavigate();
  const faults = useResource("global-faults", api.faults, revision, 10000);
  const dialogId = useId();
  useEffect(() => {
    const shortcut = (e: KeyboardEvent) => {
      if (e.isComposing || e.repeat || !(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey || e.key.toLowerCase() !== "k") {
        return;
      }
      if (!open && document.querySelector('[aria-modal="true"]')) return;
      e.preventDefault();
      setOpen((v) => !v);
    };
    window.addEventListener("keydown", shortcut);
    return () => window.removeEventListener("keydown", shortcut);
  }, [open]);
  const n = faults.data?.rules.length ?? 0;
  return (
    <>
      {(n > 0 || faults.error) && (
        <button
          type="button"
          className={styles.lamp}
          onClick={() => navigate("/harness/cursor?panel=faults")}
        >
          <StatusBadge tone="warn">{faults.error ? t("演练状态未知") : t("演练中：{count}", { count: n })}</StatusBadge>
        </button>
      )}
      <Button
        size="small"
        className={styles.trigger}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? dialogId : undefined}
        aria-keyshortcuts="Meta+K Control+K"
        title={t("命令面板")}
        aria-label={t("打开命令面板")}
        onClick={() => setOpen(true)}
      >
        <span>{t("命令面板")}</span>
        <kbd>{document.documentElement.dataset.platform === "macos" ? "⌘K" : "Ctrl K"}</kbd>
      </Button>
      {open && <PaletteDialog id={dialogId} onClose={() => setOpen(false)} />}
    </>
  );
}

function PaletteDialog({ id, onClose }: { id: string; onClose: () => void }) {
  const navigate = useNavigate(), notify = useMessage(), revision = useOperatorRevision();
  const presets = useResource("command-presets", api.presets, revision);
  const minimal = useResource("command-minimal", () => api.minimalModeSettings(), revision);
  const [input, setInput] = useState(""), [delayed, setDelayed] = useState("");
  const [index, setIndex] = useState(0), [busy, setBusy] = useState(false), pending = useRef(false);
  const list = useRef<VirtualListApi | null>(null), listId = useId();
  const q = input.trim();
  useEffect(() => {
    const timer = window.setTimeout(() => setDelayed(q), 160);
    return () => window.clearTimeout(timer);
  }, [q]);
  const found = useResource(delayed || null, (signal) => api.calls({ q: delayed, limit: 5 }, signal));
  const commands: Command[] = filterCommands(
    createCommands({
      navigate,
      minimal: minimal.data?.enabled ?? null,
      presets: presets.data?.presets ?? [],
      activePreset: presets.data?.active_preset_id ?? null,
      refresh: async () => {
        await appStore.refresh();
        refreshOperatorViews();
        if (appStore.getSnapshot().error) throw new Error(appStore.getSnapshot().error!);
      },
      toggleMinimal: async () => {
        const saved = await publishOperatorChange(api.setMinimalMode(!minimal.data!.enabled));
        notify(saved.enabled ? t("已开启极简模式") : t("已关闭极简模式"));
      },
      clearFaults: async () => {
        await publishOperatorChange(api.clearFaults());
        notify(t("已清除全部演练"));
      },
      activate: async (preset) => {
        await publishOperatorChange(api.activatePreset(preset));
        await appStore.refresh();
        notify(t("已激活预设"));
      },
    }),
    q,
  );
  if (q) {
    commands.push({ id: "search", label: t("搜索调用记录：{query}", { query: q }), run: () => navigate(callsLocation(q)) });
    if (delayed === q) {
      for (const call of found.data ?? []) {
        commands.push({
          id: "call:" + call.call_id,
          label: call.display_name + " · " + call.call_id,
          run: () => navigate(callsLocation(call.call_id, call.call_id)),
        });
      }
    }
  }
  const selected = Math.min(index, commands.length - 1);
  const execute = async (c?: Command) => {
    if (!c || pending.current) return;
    pending.current = true;
    setBusy(true);
    try {
      await c.run();
      onClose();
    } catch (e) {
      notify(e instanceof Error ? e.message : String(e));
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };
  const move = (dir: 1 | -1) => {
    const n = moveSelection(selected, dir, commands.length);
    if (n >= 0) {
      setIndex(n);
      list.current?.scrollToIndex(n, "auto");
    }
  };
  return (
    <Modal id={id} open compact dismissOnBackdrop title={t("命令面板")} busy={busy} onClose={onClose} closeLabel={t("关闭")}>
      <div className={styles.body}>
        <TextInput
          role="combobox"
          aria-label={t("搜索命令或调用记录")}
          aria-expanded
          aria-controls={listId}
          aria-autocomplete="list"
          aria-activedescendant={selected >= 0 ? listId + "-" + selected : undefined}
          value={input}
          placeholder={t("搜索页面、命令或调用记录…")}
          onChange={(e) => {
            setInput(e.target.value);
            setIndex(0);
            list.current?.scrollToTop();
          }}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || busy) {
              return;
            }
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              move(e.key === "ArrowDown" ? 1 : -1);
            }
            if (e.key === "Enter") {
              e.preventDefault();
              void execute(commands[selected]);
            }
          }}
        />
        <div id={listId} role="listbox" aria-label={t("命令结果")}>
          <VirtualList
            items={commands}
            itemKey="id"
            estimatedItemHeight={34}
            onReady={(v) => {
              list.current = v;
            }}
            style={{ height: Math.min(commands.length * 34, 272), maxHeight: "40vh" }}
            empty={<EmptyState>{t("没有匹配的命令")}</EmptyState>}
          >
            {(c, i) => (
              <button
                type="button"
                id={listId + "-" + i}
                role="option"
                aria-selected={i === selected}
                tabIndex={-1}
                className={styles.option}
                disabled={busy}
                onPointerMove={() => setIndex(i)}
                onMouseDown={(e) =>
                  e.preventDefault()}
                onClick={() =>
                  void execute(c)}
              >
                <span>{c.label}</span>
                {i === selected && <kbd aria-hidden="true">↵</kbd>}
              </button>
            )}
          </VirtualList>
        </div>
        {(presets.error || minimal.error || (delayed === q && found.error)) && (
          <small role="status">{t("部分命令或搜索结果暂不可用")}</small>
        )}
        <small className={styles.hint}>{t("↑ ↓ 选择 · Enter 执行 · Esc 关闭")}</small>
      </div>
    </Modal>
  );
}
