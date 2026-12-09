//! Renders a lightweight action or a real download link with the same keyboard affordance.
import type { ComponentProps } from "react";
import styles from "./Primitives.module.scss";
type Props = (ComponentProps<"button"> & { href?: never }) | (ComponentProps<"a"> & { href: string });
export function TextButton(props: Props) {
  if (props.href !== undefined) {
    const { className, ...rest } = props;
    return <a {...rest} className={[styles.textButton, className].filter(Boolean).join(" ")} />;
  }
  const { className, type = "button", ...rest } = props;
  return <button {...rest} type={type} className={[styles.textButton, className].filter(Boolean).join(" ")} />;
}
