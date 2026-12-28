# StatCard, StatChange, StatComparison

`import { StatCard, StatChange, StatComparison } from "@basis/ui";`

For a KPI at the top of a dashboard or a page; `size="sm"` for a row of many. For a figure inside a table, use the number components.

## Props

```ts
/** A value's change, and how to show it. */
interface StatChange {
  /** The change, as the API sends it: a fraction for `pct`, such as 0.021 for 2.1%. */
  readonly value: NumericValue;
  /** How it is written: a percentage, the default, basis points, or a number like the value's. */
  readonly as?: "pct" | "bps" | "num";
  /** Digits after the point; the format's default unless set. */
  readonly decimals?: number;
  /** What it is measured against, such as "vs yesterday". */
  readonly label?: string;
  /** Which colour a rise takes: the gain colour, or the loss colour, as a rising yield or a rising loss is to the desk. */
  readonly rising?: "gain" | "loss";
}
/** A figure the value is set beside, such as last month's or the target, and how far the value is from it. */
interface StatComparison {
  /** What the figure is, such as "Target" or "Prior month". */
  readonly label: string;
  /** The figure, as one of the number components, such as `<Money value={target} abbreviate="M" />`. */
  readonly value: ReactNode;
  /** The value's distance from the figure, as the API sends it, signed and coloured as a change is, without an
   * arrow; none unless set. */
  readonly difference?: NumericValue;
  /** How the difference is written: a percentage, the default, basis points, or a number like the value's. */
  readonly as?: "pct" | "bps" | "num";
  /** Digits after the point of the difference; the format's default unless set. */
  readonly decimals?: number;
  /** Which colour a value above the figure takes: the gain colour, or the loss colour. */
  readonly rising?: "gain" | "loss";
}
interface StatCardProps extends Omit<ComponentProps<"div">, "children"> {
  /** What the figure is, such as "NAV". */
  readonly label: string;
  /** The figure, as one of the number components, such as `<Money value={nav} abbreviate="M" />`. */
  readonly value: ReactNode;
  /** The figure's change, with an arrow and a sign beside its colour. */
  readonly change?: StatChange;
  /** A figure the value is set beside, such as the target or the prior period's, with the value's signed distance
   * from it. */
  readonly comparison?: StatComparison;
  /** `default`, or `sm`, a smaller value and tighter spacing, for a row of many figures.
   * @default "default" */
  readonly size?: "default" | "sm";
  /** A line under the figure, such as the time it is as of. */
  readonly footnote?: ReactNode;
  /** Shows a skeleton of the figure and its change while the data loads. */
  readonly loading?: boolean;
}
function StatCard({ label, value, change, comparison, size, footnote, loading, className, ...props }: StatCardProps): ReactElement;
```
