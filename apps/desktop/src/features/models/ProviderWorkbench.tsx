//! Exposes preset and drill commands in the model page header, including its selected preset.
import { useSearchParams } from "react-router-dom";
import { useKeepAliveContext } from "keepalive-for-react";
import { api, type Model } from "../../shared/api";
import { useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { Button } from "../../shared/ui/Button";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { PageActions } from "../../shell/PageActions";
import { type DrillTarget, FaultPanel } from "./FaultPanel";
import { PresetsPanel } from "./PresetsPanel";

export function ProviderWorkbench({ models, targets }: { models: Model[]; targets: DrillTarget[] }) {
  const { active } = useKeepAliveContext();
  const [params, setParams] = useSearchParams();
  const list = useResource(active ? "model-presets" : null, api.presets, useOperatorRevision());
  const selected = list.data?.presets.find((p) => p.id === list.data?.active_preset_id);
  const panel = params.get("panel");
  const show = (next: string | null) =>
    setParams((old) => {
      const p = new URLSearchParams(old);
      if (next) p.set("panel", next);
      else p.delete("panel");
      return p;
    }, { replace: true });
  return (
    <>
      <PageActions>
        <Button size="small" aria-haspopup="dialog" onClick={() => show("presets")}>
          {t("供应商预设")}
          {selected && <StatusBadge tone="success">{selected.name}</StatusBadge>}
        </Button>
        <Button size="small" aria-haspopup="dialog" onClick={() => show("faults")}>{t("故障演练")}</Button>
      </PageActions>
      {active && panel === "presets" && <PresetsPanel models={models} onClose={() => show(null)} />}
      {active && panel === "faults" && <FaultPanel models={targets} onClose={() => show(null)} />}
    </>
  );
}
