# Card, CardAction, CardContent and parts

`import { Card, CardAction, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@basis/ui";`

A card: a raised panel on the `card` surface. `variant="flat"` drops its shadow, for a card inside a card or a panel, and `variant="inset"` makes it a muted well; `size="sm"` tightens its spacing.

For a panel that holds one subject on a page, such as a KPI or a form. Inside another card or a panel, use `variant="flat"`; for a well that holds a list inside a panel, `variant="inset"`. For a row in a list, use Item; for a message, Alert.

## Example

```tsx
import { Card, CardContent, CardDescription, CardHeader, CardTitle, Money } from "@basis/ui";

<Card>
  <CardHeader>
    <CardTitle>Market value</CardTitle>
    <CardDescription>At yesterday's close</CardDescription>
  </CardHeader>
  <CardContent>
    <Money value={1_234_567.89} />
  </CardContent>
</Card>;
```

## Props

```ts
/** Card's look (`variant`) and spacing (`size`). `default` is raised off the page by an edge and the theme's raised
 * shadow; `flat` keeps the edge and drops the shadow, for a card inside a card or a panel, where a second shadow
 * reads as clutter; `inset` is a muted well with neither, such as a pivot's list of fields. A header band
 * (`CardHeader variant="band"`) takes the card's top padding into itself. */
const cardVariants: {
  readonly variant?: "default" | "flat" | "inset";
  readonly size?: "default" | "sm";
};
/** CardHeader's look. `band` sets the title on a muted strip across the card's top, ruled off from the body, for a
 * card that holds a chart or a grid; `rule` marks the header with a 2 px brand bar along its start edge. */
const cardHeaderVariants: {
  readonly variant?: "band" | "default" | "rule";
};
function Card({ className, variant, size, ...props }: ComponentProps<"div"> & VariantProps<typeof cardVariants>): ReactElement;
/** The card's title, description and action. With an action, the action takes a column of its own at the end.
 * `variant="band"` sets them on a muted strip across the card's top, ruled off from the body, for a card that holds
 * a chart or a grid. */
function CardHeader({ className, variant, ...props }: ComponentProps<"div"> & VariantProps<typeof cardHeaderVariants>): ReactElement;
/** The card's title, in the body's size at the heading's weight, so weight rather than size sets it off. */
function CardTitle({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A line under the card's title saying what the card shows. */
function CardDescription({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A control at the header's end, such as a menu button, beside the title and description. */
function CardAction({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The card's body. */
function CardContent({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The card's last row, for its actions or a note. */
function CardFooter({ className, ...props }: ComponentProps<"div">): ReactElement;
```
