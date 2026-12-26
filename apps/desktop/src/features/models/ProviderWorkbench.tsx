//! Exposes preset commands in the model page header, including its selected preset.
import { useSearchParams } from "react-router-dom";
import { useKeepAliveContext } from "keepalive-for-react";
import { api, type Model } from "../../shared/api";
import { useOperatorRevision } from "../../shared/store/operatorViews";
import { useResource } from "../../shared/store/useResource";
import { Button } from "../../shared/ui/Button";
import { StatusBadge } from "../../shared/ui/StatusBadge";
import { PageActions } from "../../shell/PageActions";
import { PresetsPanel } from "./PresetsPanel";

export function ProviderWorkbench({ models }: { models: Model[] }) {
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
      </PageActions>
      {active && panel === "presets" && <PresetsPanel models={models} onClose={() => show(null)} />}
    </>
  );
}
