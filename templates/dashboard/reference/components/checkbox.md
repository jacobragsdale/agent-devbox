# Checkbox

`import { Checkbox } from "@basis/ui";`

A checkbox. Name it with a `<label>` around it or a `Label` whose `htmlFor` is its `id`. `indeterminate`, for a checkbox over others of which some are checked, fills the box and draws a dash in place of the check.

For a choice a form submits, or for choosing items in a list. For a setting that takes effect at once, use Switch; for one choice of a few, RadioGroup.

## Example

```tsx
import { Checkbox, Field, FieldLabel } from "@basis/ui";

<Field orientation="horizontal">
  <Checkbox id="include-matured" defaultChecked />
  <FieldLabel htmlFor="include-matured">Include matured bonds</FieldLabel>
</Field>;
```

## Props

```ts
function Checkbox$1({ className, ...props }: Checkbox.Root.Props & {
  readonly className?: string;
}): ReactElement;
```
