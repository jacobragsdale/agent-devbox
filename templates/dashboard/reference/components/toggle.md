# Toggle

`import { Toggle } from "@basis/ui";`

A toggle button, with `aria-pressed` while it is on. An icon-only toggle takes an `aria-label`.

For a button that turns one thing on or off where it stands, such as a filter in a toolbar. For a setting, use Switch; for several toggles side by side, ToggleGroup.

## Example

```tsx
import { Toggle } from "@basis/ui";

<Toggle variant="outline" aria-label="Show matured bonds">
  Matured
</Toggle>;
```

## Props

```ts
function Toggle$1({ className, variant, size, ...props }: Toggle.Props & VariantProps<typeof toggleVariants> & {
  readonly className?: string;
}): ReactElement;
```
