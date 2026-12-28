# Switch

`import { Switch } from "@basis/ui";`

A switch that turns a setting on or off at once. Name it with a `<label>` around it or a `Label` whose `htmlFor` is its `id`. `size="sm"` draws a smaller track.

For a setting that takes effect at once, such as showing closed positions. For a choice a form submits, use Checkbox.

## Example

```tsx
import { Field, FieldLabel, Switch } from "@basis/ui";

<Field orientation="horizontal">
  <Switch id="live-prices" defaultChecked />
  <FieldLabel htmlFor="live-prices">Live prices</FieldLabel>
</Field>;
```

## Props

```ts
function Switch$1({ className, size, ...props }: Switch.Root.Props & {
  readonly className?: string;
  /** How large the track and its thumb are drawn. */
  readonly size?: "sm" | "default";
}): ReactElement;
```
