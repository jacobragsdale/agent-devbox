# Chart, ParallaxProvider

`import { Chart, ParallaxProvider } from "@basis/ui/analytics";`

A line, area, bar, scatter, heatmap, histogram, pie or waterfall chart of rows the page holds.

For every chart: give it the rows, its `kind`, the `x` column and the `y` column or columns.

Put `ParallaxProvider` around it, as `frontend/src/pages/overdue-chart.tsx` does, and give its parent a height.

## Example

```tsx
import { Chart } from "@basis/ui/analytics";

const curve = [
  { tenor: "2Y", yield: 0.0412 },
  { tenor: "10Y", yield: 0.0438 },
];

<div className="h-80">
  <Chart
    rows={curve}
    kind="line"
    x="tenor"
    y="yield"
    settings={{ axis: "tenor" }}
    name="Treasury yields"
  />
</div>;
```

## Words and numbers on a chart

- **Two or more values side by side** need one row per value and a `series` column with the words for the legend, such
  as `{ month: "Jan 2026", kind: "Joiners", people: 14 }` with `y="people"` and `series="kind"`. With a list of `y`
  columns the legend says `sum(joiners)`.
- **A bar's `x` is shown as it is in the rows**, in their order. Give a month as text, such as `"Jan 2026"`.
- **A line or an area needs dates**, such as `"2026-01-01"`, or numbers along `x`. It writes the months itself.
- **Set `formats` for every number**, such as `formats={{ people: { decimals: 0 } }}`. There is no currency sign: put it
  in the heading, such as `Cost by vendor ($)`.

## Props

```ts
/** `settings`, each one optional. */
interface ChartSettings {
  /** Bars or areas of several `y` columns or a `series` on top of each other. */
  readonly stacked?: boolean;
  /** Bars that run sideways, for long names. */
  readonly horizontal?: boolean;
  /** `false` draws a full pie instead of a ring. */
  readonly donut?: boolean;
  /** Writes each value on its bar or slice. */
  readonly labels?: boolean;
  /** Columns drawn against a second axis on the right. */
  readonly y_right?: readonly string[];
  readonly log_y?: boolean;
  /** `"tenor"` spaces 2Y, 5Y and 10Y by their length. */
  readonly axis?: "value" | "tenor";
}
/** `kind`: "line" | "area" | "bar" | "scatter" | "heatmap" | "histogram" | "pie" | "waterfall" */
/** `formats`: how one column's numbers are written. */
interface ColumnFormat {
  /** 2 unless set. */
  readonly decimals?: number;
  /** Writes a fraction as a percentage: 0.05 is 5%. */
  readonly percent?: boolean;
  /** 84000 is 84K with `"thousands"`. */
  readonly abbreviate?: "thousands" | "millions" | "billions";
}
/** What a small chart draws: its kind, its x column, its y column or columns, and a column that splits it. */
interface SmallChart<TColumn extends string = string> {
  /** What to draw, such as `line`, `bar` or `scatter`, as a layout's `chart.kind` names it. */
  readonly kind: LayoutChart["kind"];
  /** The column along the x axis, or of a bar chart's or a pie's categories. */
  readonly x: TColumn;
  /** The column of values, or the columns, each a series; a grouped chart sums each by `x`. */
  readonly y: TColumn | readonly TColumn[];
  /** The column whose values split the rows into series, each in its own colour. */
  readonly series?: TColumn;
}
/** `<Chart>` over rows the page holds. The rows determine which columns the chart may plot. */
interface RowsChartProps<TRow extends AnyRow = AnyRow> extends ChartOptions<TRow>, SmallChart<ColumnOf<NoInfer<TRow>>> {
  /** The rows, such as an API's; the chart reads only its x, y and series columns, each a number, text, a
   * `YYYY-MM-DD` date or a boolean, and null or absent where a row has none. */
  readonly rows: readonly TRow[];
  /** More of the chart's settings, such as `stacked` bars or a `donut: false` pie. */
  readonly settings?: ChartSettings<NoInfer<TRow>>;
  /** How the engine formats the columns' values, as a layout's `formats` say. */
  readonly formats?: Partial<Record<ColumnOf<TRow>, ColumnFormat>>;
  /** What the rows are, for the status line and the text alternative: "rows" by default. */
  readonly name?: string;
}
/** What every form of `<Chart>` takes besides its data. */
interface ChartOptions<TRow extends AnyRow = AnyRow> {
  /** Called with the layout the chart changed (a series hidden or shown, or a zoom). */
  readonly onLayoutChange?: (layout: ChangedLayout<TRow>) => void;
  /** Takes the reason the chart shows in place of its data whenever it changes, and null once it clears. */
  readonly onError?: (error: string | null) => void;
  /** The filters a Shift-drag brush selects, for linked views; null once the brush is cleared. */
  readonly onBrush?: (filters: readonly LayoutFilter[] | null) => void;
  /** The group whose bar or slice was clicked, or the scatter's dot by its id; null once cleared. */
  readonly onSelect?: (selection: ChartSelection | null) => void;
  /** Whether the status line shows under the chart; on by default. */
  readonly status?: boolean;
  /** The chart's name for a screen reader; by default the chart says what it draws, of what and from where. */
  readonly label?: string;
  /** Whether the chart has a Maximize button, and Alt+Enter; on by default. */
  readonly maximize?: boolean;
  /** Placement classes, such as `flex-1` or `h-80`. */
  readonly className?: string;
}
```
