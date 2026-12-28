# Button

`import { Button } from "@basis/ui";`

A button. `render` swaps its element but keeps a button's role, so a link that should look like a button is a `ButtonLink` instead.

For an action on the page, such as submitting a form or opening a dialog. For a link to another page, use ButtonLink; for something the user turns on and off, Toggle.

## Example

```tsx
import { Button } from "@basis/ui";

<Button variant="outline" size="sm" onClick={() => undefined}>
  Export
</Button>;
```

## Props

```ts
interface ButtonProps extends Button.Props, VariantProps<typeof buttonVariants> {
  /** Shows a leading spinner, marks the button `aria-busy` and disables clicks while an async action runs. */
  readonly pending?: boolean;
  /** Explains why a disabled button is unavailable, keeping it keyboard-focusable with a tooltip. */
  readonly disabledReason?: string;
}
function Button$1({ className, variant, size, pending, disabledReason, disabled, focusableWhenDisabled, children, ...props }: ButtonProps): ReactElement;
```
