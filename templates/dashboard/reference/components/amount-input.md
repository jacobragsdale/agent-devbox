# AmountInput

`import { AmountInput } from "@basis/ui";`

An amount or rate field. Label it with a FieldLabel's `htmlFor` and this `id`, and put it in a `Field`; it draws the line under the input that echoes the number and the error line.

For an amount, a par or a rate the user types, such as `1.5MM` or `25bp`: a rate input, such as a yield, a coupon or a spread in percent or basis points, takes `rateSuffixes`. For text, use Input; for a value on a scale, Slider.

## Example

```tsx
import { AmountInput, Field, FieldLabel, parSuffixes } from "@basis/ui";

<Field>
  <FieldLabel htmlFor="par">Par</FieldLabel>
  <AmountInput id="par" suffixes={parSuffixes} onValueChange={() => undefined} />
</Field>;
```

## Props

```ts
type FieldErrors = NonNullable<ComponentProps<typeof FieldError>["errors"]>;
interface AmountInputProps extends Omit<ComponentProps<"input">, "value" | "defaultValue" | "onChange" | "type" | "children" | "size"> {
  /** The field's height: the select's default, or `sm` for a dense row. */
  readonly size?: "default" | "sm";
  /** The number, `null` for an empty field, or the text while it reads as no number. Leave it out for
   * an uncontrolled field. A parent that keeps only numbers may pass `null`, or its last number, for text: the text
   * stays as typed. */
  readonly value?: number | string;
  /** The value an uncontrolled field starts with, as `value` takes it. */
  readonly defaultValue?: number | string;
  /** Called with the new value as the person types, once each time it changes. */
  readonly onValueChange?: ((value: number | string | null) => void);
  /** The suffixes the field accepts; `amountSuffixes` unless set. */
  readonly suffixes?: Suffixes;
  /** The form's errors for the field, such as TanStack Form's `field.state.meta.errors`, shown under the input. */
  readonly errors?: FieldErrors;
}
function AmountInput({ className, errors, size, ...props }: AmountInputProps): ReactElement;
```
