# ButtonLink

`import { ButtonLink } from "@basis/ui";`

A link that looks like a Button: an `<a>`, or the element `render` names, with `data-slot="button"` so that it sits in a button group as a Button does, and its variant and size as `data-variant` and `data-size`.

For a link that looks like a button, such as "View trades": it stays a link, so it opens in a new tab and reads as one. For an action that stays on the page, use Button.

## Example

```tsx
import { ButtonLink } from "@basis/ui";

<ButtonLink href="/trades" variant="outline">
  View trades
</ButtonLink>;
```

## Props

```ts
function ButtonLink({ className, variant, size, render, ...props }: useRender.ComponentProps<"a"> & VariantProps<typeof buttonVariants>): ReactElement;
```
