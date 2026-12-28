# StatusDot

`import { StatusDot } from "@basis/ui";`

A status shown as a small dot in its colour, with its label beside it or an `aria-label` that names it.

For a status that should stand out, use Badge; for a message, Alert.

## Example

```tsx
import { StatusDot } from "@basis/ui";

<>
  <StatusDot variant="success">Settled</StatusDot>
  <StatusDot variant="warning" aria-label="Pending allocation" />
</>;
```

## Props

```ts
/** The dot's colour by its status: each status's text token, step 11, drawn whole, which holds 3:1 on every surface as
 * a mark must; `neutral` takes the muted text's colour. Its size is the spacing scale's `2`, 6 px in the compact
 * density and 8 px in the comfortable. */
const statusDotVariants: {
  readonly variant?: "destructive" | "info" | "neutral" | "success" | "warning";
};
type StatusDotBase = Omit<ComponentProps<"span">, "children" | "aria-label"> & VariantProps<typeof statusDotVariants>;
/** A dot with its label beside it, which names the status to everyone. */
interface LabelledStatusDot extends StatusDotBase {
  /** The status's label, shown beside the dot, such as "Settled". */
  readonly children: ReactNode;
  readonly "aria-label"?: undefined;
}
/** A dot alone, named for a screen reader; its row's text or a column's heading says the rest. */
interface NamedStatusDot extends StatusDotBase {
  readonly children?: undefined;
  /** The status's name, read by a screen reader, such as "Settled", where no label is shown. */
  readonly "aria-label": string;
}
type StatusDotProps = LabelledStatusDot | NamedStatusDot;
function StatusDot({ variant, children, className, ...props }: StatusDotProps): ReactElement;
```
