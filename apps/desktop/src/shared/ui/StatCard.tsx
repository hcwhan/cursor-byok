//! Presents one headline metric with optional context and trend.
import type { ReactNode } from "react";
import { Card } from "./Card";
import { Icon } from "./Icon";
import { type TooltipAnchor, useTooltip } from "./Tooltip";
import { informationOutlineIcon } from "./icons";
import styles from "./StatCard.module.scss";
function elementAnchor(element: HTMLElement): TooltipAnchor {
  return {
    contextElement: element,
    getBoundingClientRect: () => element.getBoundingClientRect(),
  };
}

function InfoTooltip({ content }: { content: string }) {
  const { show, hide } = useTooltip();
  const open = (element: HTMLElement) =>
    show(elementAnchor(element), undefined, <div className={styles.tooltipText}>{content}</div>);

  return (
    <button
      type="button"
      className={styles.info}
      aria-label={t("查看说明")}
      onMouseEnter={(event) => open(event.currentTarget)}
      onMouseLeave={hide}
      onFocus={(event) => open(event.currentTarget)}
      onBlur={hide}
    >
      <Icon icon={informationOutlineIcon} size="1em" />
    </button>
  );
}

export function StatCard({ label, info, value, valueTitle, detail, detailTone, trend }: {
  label: string;
  info?: string;
  value: string;
  valueTitle?: string;
  detail?: ReactNode;
  detailTone?: "muted" | "warning" | "danger";
  trend?: ReactNode;
}) {
  return (
    <Card as="article" className={styles.card} data-trend={trend ? true : undefined}>
      <div className={styles.label}>
        <span>{label}</span>
        {info && <InfoTooltip content={info} />}
      </div>
      <div className={styles.value} title={valueTitle ?? value}>{value}</div>
      <div
        className={`${styles.detail} ${
          detailTone === "warning" ? styles.detailWarning : detailTone === "danger" ? styles.detailDanger : ""
        }`}
      >
        {detail}
      </div>
      {trend}
    </Card>
  );
}
