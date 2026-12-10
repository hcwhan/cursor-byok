//! Labels a discrete state; its meaning never depends on the color alone.
import type { ReactNode } from "react";
import styles from "./Primitives.module.scss";
export type Tone = "neutral" | "accent" | "success" | "warn" | "danger";
export function StatusBadge({ tone = "neutral", children }: { tone?: Tone; children: ReactNode }) {
  return <span className={styles.badge} data-tone={tone}>{children}</span>;
}
