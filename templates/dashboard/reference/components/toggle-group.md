# ToggleGroup, ToggleGroupItem

`import { ToggleGroup, ToggleGroupItem } from "@basis/ui";`

A group of toggles in one look and size. `spacing` is the gap between them in steps of the spacing scale; at 0 they join into one control. Name the group with `aria-label`.

For a set of toggles of which one, or several with `multiple`, are on, such as a chart's period. For a choice a form submits, use RadioGroup; for actions, ButtonGroup.

## Example

```tsx
import { ToggleGroup, ToggleGroupItem } from "@basis/ui";

<ToggleGroup variant="outline" defaultValue={["1m"]} aria-label="Range">
  <ToggleGroupItem value="1m">1M</ToggleGroupItem>
  <ToggleGroupItem value="3m">3M</ToggleGroupItem>
  <ToggleGroupItem value="1y">1Y</ToggleGroupItem>
</ToggleGroup>;
```

## Props

```ts
/** A group's direction, Base UI's: `horizontal` or `vertical`. */
type Orientation = NonNullable<ToggleGroup.Props["orientation"]>;
/** ToggleGroup's props: Base UI's, whose `value`, `defaultValue` and `onValueChange` take a list of `TValue`, the
 * values of the toggles pressed, and its look and spacing. */
type ToggleGroupProps<TValue extends string = string> = ToggleGroup.Props<TValue> & VariantProps<typeof toggleVariants> & {
  readonly className?: string;
  /** The gap between the toggles, in steps of the spacing scale: 2 by default, and 0 joins them into one control. */
  readonly spacing?: number;
  /** Whether the toggles run in a row or a column, which the arrow keys follow: a row by default. */
  readonly orientation?: Orientation;
};
/** ToggleGroupItem's props: Base UI's toggle, whose `value` is a `TValue`, and its look. */
type ToggleGroupItemProps<TValue extends string = string> = Toggle.Props<TValue> & VariantProps<typeof toggleVariants> & {
  readonly className?: string;
};
function ToggleGroup$1<TValue extends string>({ className, variant, size, spacing, orientation, children, ...props }: ToggleGroupProps<TValue>): ReactElement;
/** One toggle in a ToggleGroup, in the group's variant and size when the group sets them. */
function ToggleGroupItem<TValue extends string>({ className, children, variant, size, ...props }: ToggleGroupItemProps<TValue>): ReactElement;
```
