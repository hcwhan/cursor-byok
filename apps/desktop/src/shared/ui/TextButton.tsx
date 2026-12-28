//! Renders a lightweight text action with consistent keyboard affordance.
import type { ComponentProps } from "react";
import styles from "./Primitives.module.scss";
export function TextButton(props: ComponentProps<"button">) {
  const { className, type = "button", ...rest } = props;
  return <button {...rest} type={type} className={[styles.textButton, className].filter(Boolean).join(" ")} />;
}
