# Metric, MetricStrip

`import { Metric, MetricStrip } from "@basis/ui";`

A row of figures, each a label over its value with an optional change, split by vertical rules.

For several figures seen at once, such as a portfolio's market value, DV01, yield and duration over its positions, or a trade's figures in its detail. For one headline figure with a trend, use StatCard; for a record's facts that are not figures, DescriptionList.

## Example

```tsx
import { MetricStrip, Money, Num, Pct } from "@basis/ui";

<MetricStrip
  metrics={[
    { label: "Market value", value: <Money value={412_800_000} abbreviate="M" /> },
    { label: "DV01", value: <Money value={182_400} />, change: { value: 0.012, label: "vs yesterday" } },
    { label: "Yield", value: <Pct value={0.04312} decimals={2} /> },
    { label: "Duration", value: <Num value={6.42} decimals={2} /> },
  ]}
/>;
```

## Props

```ts
/** A metric's value by the strip's `size`: `default` a step under StatCard's figure, `sm` for a strip inside a card or
 * a detail's header. */
const metricStripVariants: {
  readonly size?: "default" | "sm";
};
/** One figure of the strip. */
interface Metric {
  /** What the figure is, such as "DV01". */
  readonly label: string;
  /** The figure, as one of the number components, such as `<Money value={dv01} />`. */
  readonly value: ReactNode;
  /** Its change, with an arrow and a sign beside its colour, as StatCard's. */
  readonly change?: StatChange;
  /** A stable key, where two figures share a label; the label unless set. */
  readonly key?: string;
}
interface MetricStripProps extends Omit<ComponentProps<"dl">, "children">, VariantProps<typeof metricStripVariants> {
  /** The figures, in order. */
  readonly metrics: readonly Metric[];
}
function MetricStrip({ metrics, size, className, ...props }: MetricStripProps): ReactElement;
```
