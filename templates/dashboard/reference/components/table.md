# Table, TableBody, TableCaption and parts

`import { Table, TableBody, TableCaption, TableCell, TableFooter, TableHead, TableHeader, TableRow } from "@basis/ui";`

A table in a container that scrolls sideways when the table is wider than its place. `density` sets its rows' height, and `striped` sets every other row on the page's background.

For a table drawn by hand, of a few rows with no sorting or selection.

## Example

```tsx
import { Money, Table, TableBody, TableCaption, TableCell, TableHead, TableHeader, TableRow } from "@basis/ui";

<Table>
  <TableCaption>Largest positions</TableCaption>
  <TableHeader>
    <TableRow>
      <TableHead>CUSIP</TableHead>
      <TableHead>Market value</TableHead>
    </TableRow>
  </TableHeader>
  <TableBody>
    <TableRow>
      <TableCell>91282CRF0</TableCell>
      <TableCell>
        <Money value={4_975_000} />
      </TableCell>
    </TableRow>
  </TableBody>
</Table>;
```

## Props

```ts
/** The table. `density` sets its rows' height: `condensed` for a long list read at a glance, `default`, and `relaxed`
 * for a few rows that hold controls. `striped` sets every other body row on the page's background, so a wide row's
 * cells read across, as parallax's grid does. */
const tableVariants: {
  readonly density?: "condensed" | "default" | "relaxed";
  readonly striped?: boolean;
};
/** A column heading. `numeric` aligns it right, over the numbers of its column. */
const tableHeadVariants: {
  readonly variant?: "default" | "numeric" | "prose";
};
/** A cell. `numeric` aligns it right in tabular figures, so the digits of a column line up by place; `prose` wraps
 * multi-word documentation cells and aligns them to the top. */
const tableCellVariants: {
  readonly variant?: "default" | "numeric" | "prose";
};
function Table({ className, density, scroll, striped, ...props }: ComponentProps<"table"> & VariantProps<typeof tableVariants> & {
  /** Whether Table wraps the table in a horizontally scrolling container; true by default. Pass false when a parent
   * figure already owns keyboard scrolling. */
  readonly scroll?: boolean;
}): ReactElement;
/** The table's header row group, holding its `TableHead` cells, on a muted band ruled off from the rows. */
function TableHeader({ className, ...props }: ComponentProps<"thead">): ReactElement;
/** The table's rows. */
function TableBody({ className, ...props }: ComponentProps<"tbody">): ReactElement;
/** The totals row or rows, on a muted band below the body. */
function TableFooter({ className, ...props }: ComponentProps<"tfoot">): ReactElement;
/** A row. `data-state="selected"` marks it selected, in the theme's `selection` colour. Its hover shows at once, with
 * no fade, since the pointer crosses many rows and each fade is frames a Citrix desktop draws and sends; in a striped
 * table every other row of the body sits on the page's background. */
function TableRow({ className, ...props }: ComponentProps<"tr">): ReactElement;
/** A column heading; `variant="numeric"` for a column of numbers. */
function TableHead({ className, variant, ...props }: ComponentProps<"th"> & VariantProps<typeof tableHeadVariants>): ReactElement;
/** A cell; `variant="numeric"` for a number, so the column's digits line up. */
function TableCell({ className, variant, ...props }: ComponentProps<"td"> & VariantProps<typeof tableCellVariants>): ReactElement;
/** The table's caption, which names it for screen readers. */
function TableCaption({ className, ...props }: ComponentProps<"caption">): ReactElement;
```
