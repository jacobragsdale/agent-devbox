# Empty, EmptyContent, EmptyDescription and parts

`import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from "@basis/ui";`

An empty state, centred in the space it fills: EmptyHeader, then EmptyContent for what to do next. `outline` draws a dashed border round it.

For a page or a panel with nothing to show yet, saying why and what to do next. For a query, QueryState shows one itself.

## Example

```tsx
import { Button, Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyTitle } from "@basis/ui";

<Empty>
  <EmptyHeader>
    <EmptyTitle>No trades today</EmptyTitle>
    <EmptyDescription>Trades booked today show here.</EmptyDescription>
  </EmptyHeader>
  <EmptyContent>
    <Button variant="outline">Book a trade</Button>
  </EmptyContent>
</Empty>;
```

## Props

```ts
/** Empty's look. shadcn draws its outlined empty state with `className="border border-dashed"`, which
 * `shadcn/no-restyle` rejects in an app, so the dashed border is the `outline` variant here. */
const emptyVariants: {
  readonly variant?: "default" | "outline";
};
/** EmptyMedia's look: an illustration as it is, or an icon on a small muted tile. */
const emptyMediaVariants: {
  readonly variant?: "default" | "icon";
};
function Empty({ className, variant, ...props }: ComponentProps<"div"> & VariantProps<typeof emptyVariants>): ReactElement;
/** The media, title and description. */
function EmptyHeader({ className, ...props }: ComponentProps<"div">): ReactElement;
/** An illustration, or an icon on a tile with `variant="icon"`. */
function EmptyMedia({ className, variant, ...props }: ComponentProps<"div"> & VariantProps<typeof emptyMediaVariants>): ReactElement;
/** The empty state's title. */
function EmptyTitle({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A line under the empty state's title saying why it is empty and what to do. */
function EmptyDescription({ className, ...props }: ComponentProps<"div">): ReactElement;
/** What the user can do next, such as a Button that clears the filters. */
function EmptyContent({ className, ...props }: ComponentProps<"div">): ReactElement;
```
