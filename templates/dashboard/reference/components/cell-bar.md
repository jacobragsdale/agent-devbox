# CellBar

`import { CellBar } from "@basis/ui";`

A table cell's text over a bar of its value.

For a value's size against its column's largest, behind its text in a table cell, such as P&L.

## Example

```tsx
import { CellBar, Num } from "@basis/ui";

// A loss of 2.5 million in a column whose largest magnitude is 10 million.
<CellBar value={-2_500_000} max={10_000_000} signed>
  <Num value={-2_500_000} />
</CellBar>;
```

## Props

```ts
interface CellBarProps extends Omit<ComponentProps<"span">, "children"> {
  /** The value the bar stands for. */
  readonly value: number;
  /** The largest magnitude in the column, which fills the bar's whole room. */
  readonly max: number;
  /** Bars grow both ways from the middle, for a column that holds negative values. */
  readonly signed?: boolean;
  /** Which colour a rise takes in a signed column: gain for a gain, or loss, as a rising yield is to a holder. */
  readonly rising?: "gain" | "loss";
  /** The cell's text, over the bar, such as the value through `Num` or `Money`. */
  readonly children: ReactNode;
}
function CellBar({ value, max, signed, rising, className, children, ...props }: CellBarProps): ReactElement;
```
