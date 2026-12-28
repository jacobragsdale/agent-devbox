# Input

`import { Input } from "@basis/ui";`

A text input, at the select's two sizes: `size="sm"` for a dense row. With `aria-invalid` its outline turns the destructive colour; a `FieldError` beside it says why.

For a line of text, such as a name or a CUSIP. For an amount or a rate, use AmountInput; for a date, AsOfDatePicker; for several lines, Textarea; for a search an API answers, EntityPicker.

## Example

```tsx
import { Field, FieldLabel, Input } from "@basis/ui";

<Field>
  <FieldLabel htmlFor="book">Book</FieldLabel>
  <Input id="book" placeholder="Rates" />
</Field>;
```

## Props

```ts
function Input({ className, type, size, ...props }: Omit<ComponentProps<"input">, "size"> & VariantProps<typeof inputVariants>): ReactElement;
```
