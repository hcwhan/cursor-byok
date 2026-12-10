//! Formats nullable monitoring values without turning an unavailable measurement into zero.
export const percent = (ratio: number | null) =>
  ratio == null
    ? "—"
    : new Intl.NumberFormat(document.documentElement.lang, { style: "percent", maximumFractionDigits: 1 }).format(ratio);
export const count = (n: number | null) => n == null ? "—" : n.toLocaleString(document.documentElement.lang);
export const ms = (n: number | null) => n == null ? "—" : `${count(Math.round(n))} ms`;
export const money = (n: number | null, currency: string | null) =>
  n == null || !currency
    ? "—"
    : `${currency} ${n.toLocaleString(document.documentElement.lang, { maximumFractionDigits: 6 })}`;
