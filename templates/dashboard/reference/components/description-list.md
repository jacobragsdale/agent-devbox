# DescriptionItem, DescriptionList

`import { DescriptionItem, DescriptionList } from "@basis/ui";`

A list of facts, each a term and its value.

For a detail page's facts, such as a bond's coupon, maturity and issuer, or an order's fields once placed; for a figure with its change, StatCard.

## Example

```tsx
import { DescriptionList, Money, Pct } from "@basis/ui";

<DescriptionList
  columns={2}
  items={[
    { term: "Coupon", description: <Pct value={0.04125} decimals={3} /> },
    { term: "Maturity", description: "2036-05-15" },
    { term: "Outstanding", description: <Money value={42_000_000_000} abbreviate="B" /> },
    { term: "Day count", description: "30/360" },
  ]}
/>;
```

## Props

```ts
/** One fact: its term, and its value. */
interface DescriptionItem {
  readonly term: ReactNode;
  readonly description: ReactNode;
  /** A stable key, where the term is not text; the term's text unless set. */
  readonly key?: string;
}
/** The grid's columns for each count, one on a narrow screen. */
const columnClasses: {
  readonly 1: "grid-cols-1";
  readonly 2: "md:grid-cols-2";
  readonly 3: "md:grid-cols-2 xl:grid-cols-3";
};
type Layout = "beside" | "above" | "grid";
interface DescriptionListProps extends Omit<ComponentProps<"dl">, "children"> {
  /** The facts, in order. */
  readonly items: readonly DescriptionItem[];
  /** How many columns of facts it lays out in; one unless set, and at most three. */
  readonly columns?: keyof typeof columnClasses;
  /** Each term beside its value, the default, with the value at the row's end; above it, for long values or a
   * narrow panel; or `grid`, a dense property grid with the terms in one column and the values aligned in the next,
   * starting at one edge, for a record's many fields. */
  readonly layout?: Layout;
}
function DescriptionList({ items, columns, layout, className, ...props }: DescriptionListProps): ReactElement;
```
