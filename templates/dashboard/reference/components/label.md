# Label

`import { Label } from "@basis/ui";`

A label. Point `htmlFor` at the control's `id`, or wrap the control in it.

For naming a control outside a Field, such as a Checkbox or a Switch beside its text. Inside a Field, use FieldLabel.

## Example

```tsx
import { Input, Label } from "@basis/ui";

<>
  <Label htmlFor="desk">Desk</Label>
  <Input id="desk" />
</>;
```

## Props

```ts
function Label({ className, ...props }: ComponentProps<"label">): ReactElement;
```
