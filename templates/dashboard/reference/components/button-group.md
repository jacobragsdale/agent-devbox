# ButtonGroup, ButtonGroupSeparator, ButtonGroupText

`import { ButtonGroup, ButtonGroupSeparator, ButtonGroupText } from "@basis/ui";`

A group of buttons, inputs or selects drawn as one control. Name it with `aria-label` when its purpose is not plain from its buttons. Groups nest, with a gap between them.

For buttons, inputs or selects that act together and read as one control, such as a split button or a pager. For options of which one or several are on, use ToggleGroup.

## Example

```tsx
import { Button, ButtonGroup, ButtonGroupSeparator } from "@basis/ui";

<ButtonGroup aria-label="Order side">
  <Button variant="outline">Buy</Button>
  <ButtonGroupSeparator />
  <Button variant="outline">Sell</Button>
</ButtonGroup>;
```

## Props

```ts
/** How a button group joins its children: in a row (`horizontal`) or a column (`vertical`), with the borders between
 * them merged and only the outer corners rounded. */
const buttonGroupVariants: {
  readonly orientation?: "horizontal" | "vertical";
};
function ButtonGroup({ className, orientation, ...props }: ComponentProps<"div"> & VariantProps<typeof buttonGroupVariants>): ReactElement;
/** Text inside a button group, such as a unit or a prefix, on the muted surface. `render` makes it another element,
 * such as a `<label>` for the group's input. */
function ButtonGroupText({ className, render, ...props }: useRender.ComponentProps<"div">): ReactElement;
/** A line between a group's buttons, for groups whose buttons have no border of their own. */
function ButtonGroupSeparator({ className, orientation, ...props }: Separator.Props & {
  readonly className?: string;
}): ReactElement;
```
