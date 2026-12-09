//! Shows the actionable error or pending state for an operator view.
import { EmptyState } from "./EmptyState";
import { TextButton } from "./TextButton";
export function ResourceState({ error, reload }: { error?: string; reload: () => void }) {
  return (
    <EmptyState error={Boolean(error)} action={error && <TextButton onClick={reload}>{t("重试")}</TextButton>}>
      {error || t("正在加载…")}
    </EmptyState>
  );
}
