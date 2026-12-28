# Skeleton

`import { Skeleton } from "@basis/ui";`

A placeholder block. `className` gives it the size of what it stands for, such as `h-4 w-32`, or `size-8` with `variant="circle"` for an avatar.

For content still loading, in the shape of what will show. For a query, QueryState shows one itself; for an action under way, use Spinner.

## Example

```tsx
import { Skeleton } from "@basis/ui";

<Skeleton className="h-4 w-32" />;
```

## Props

```ts
/** Skeleton's shape. shadcn draws a round placeholder, as for an avatar, with `className="rounded-full"`, which
 * `shadcn/no-restyle` rejects in an app, so the circle is a variant here. It holds still, where shadcn's pulses: a
 * page of skeletons that pulse, such as a loading table, sends a Citrix desktop's screen changes for as long as it
 * loads. */
const skeletonVariants: {
  readonly variant?: "circle" | "default";
};
function Skeleton({ className, variant, ...props }: ComponentProps<"div"> & VariantProps<typeof skeletonVariants>): ReactElement;
```
