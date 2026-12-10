//! Presents loading, empty or failed states without inventing sample values.
import type { ReactNode } from "react";
import styles from "./Primitives.module.scss";
export function EmptyState(
  { children, error = false, action }: { children: ReactNode; error?: boolean; action?: ReactNode },
) {
  return <div className={styles.empty} role={error ? "alert" : "status"}>{children}{action}</div>;
}
