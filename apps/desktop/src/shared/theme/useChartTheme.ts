//! Resolves theme variables to concrete colors and font stacks for canvas renderers.
import { useMemo } from "react";
export function useChartTheme(dark: boolean) {
  return useMemo(() => {
    const css = getComputedStyle(document.documentElement);
    const ink = (name: string) => css.getPropertyValue(name).trim();
    return {
      darkMode: dark,
      accent: ink("--oa-chart-accent"),
      muted: ink("--vscode-descriptionForeground"),
      uiFont: ink("--oa-ui-font"),
      grid: ink("--oa-chart-grid"),
      line: ink("--vscode-sideBar-border"),
      pointer: ink("--oa-chart-pointer"),
    };
  }, [dark]);
}
