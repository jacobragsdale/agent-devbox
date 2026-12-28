# Badge

`import { Badge } from "@basis/ui";`

A badge: a `<span>`, or the element `render` names, with `data-slot="badge"` and its variant as `data-variant`. `dot` puts a small circle in its status colour before the label.

For a short status or count beside text, such as a trade's state in a table. For something the user turns on, use Toggle; for a message, Alert.

## Example

```tsx
import { Badge } from "@basis/ui";

<Badge variant="success" dot>
  Settled
</Badge>;
```

## Props

```ts
/** Badge's look. The status variants sit on their status's `-subtle` tint, with the status colour as text, a pair the
 * theme holds to 5.5:1; show the status with an icon, a dot or a word as well as the colour. Its height is its text's
 * line and its one-pixel border either side, the same in both densities, where a fixed `h-5` took 15 px in the compact one and
 * clipped the text's descenders. A badge is no control, so it holds no 24 px target. */
const badgeVariants: {
  readonly variant?: "default" | "destructive" | "ghost" | "info" | "link" | "outline" | "secondary" | "success" | "warning";
};
function Badge({ className, variant, dot, render, ...props }: useRender.ComponentProps<"span"> & VariantProps<typeof badgeVariants> & {
  /** Puts a small circle in the badge's text colour before its label, a shape beside the colour for a status. The
   * label is the badge's children, also with `render`. */
  readonly dot?: boolean;
}): ReactElement;
```
