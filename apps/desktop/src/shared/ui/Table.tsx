//! Bounded, semantic data tables leave vertical scrolling to the page or dialog.
import { type ReactNode, useState } from "react";
import { EmptyState } from "./EmptyState";
import { Pagination } from "./Pagination";
import styles from "./Primitives.module.scss";
export type Column<T> = { label: string; cell: (row: T) => ReactNode; numeric?: boolean };
export function Table<T>({ label, columns, rows, rowKey, empty }: {
  label: string;
  columns: Column<T>[];
  rows: T[];
  rowKey: (row: T) => string | number;
  empty?: string;
}) {
  const [page, setPage] = useState(1), [size, setSize] = useState(10);
  if (!rows.length) return <EmptyState>{empty ?? t("暂无数据")}</EmptyState>;
  const count = Math.ceil(rows.length / size), current = Math.min(count, page);
  return (
    <>
      <table className={styles.table} aria-label={label}>
        <thead>
          <tr>{columns.map((c) => <th key={c.label} scope="col" data-numeric={c.numeric}>{c.label}</th>)}</tr>
        </thead>
        <tbody>
          {rows.slice((current - 1) * size, current * size).map((row) => (
            <tr key={rowKey(row)}>
              {columns.map((c) => <td key={c.label} data-numeric={c.numeric}>{c.cell(row)}</td>)}
            </tr>
          ))}
        </tbody>
      </table>
      {rows.length > 10 && (
        <Pagination
          page={current}
          pageSize={size}
          total={rows.length}
          pageCount={count}
          pageSizes={[10, 25, 50]}
          onPageChange={setPage}
          onPageSizeChange={(n) => {
            setSize(n);
            setPage(1);
          }}
        />
      )}
    </>
  );
}
