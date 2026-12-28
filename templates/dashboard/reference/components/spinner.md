# Spinner

`import { Spinner } from "@basis/ui";`

A loading indicator, an icon's size in the density, 16 px square in the comfortable density and 14 in the compact, unless `className` sizes it, as with `size-6`. It is a status named "Loading"; give it an `aria-label` that says what is loading, such as "Loading positions", when the page shows more than one.

For an action or a load under way whose length is unknown, such as a Button's while it submits. For content still loading, use Skeleton; for a known share done, Progress.

## Example

```tsx
import { Spinner } from "@basis/ui";

<Spinner />;
```

## Props

```ts
function Spinner({ className, ...props }: ComponentProps<"output">): ReactElement;
```
