# Field, FieldContent, FieldDescription and parts

`import { Field, FieldContent, FieldDescription, FieldError, FieldGroup, FieldLabel, FieldLegend, FieldSeparator, FieldSet, FieldTitle } from "@basis/ui";`

One field: a label, its control, and the field's description and error. Mark it `data-invalid` while its value is invalid.

For every form control that has a label, a description or an error: it lays them out and marks the field invalid. A control that needs only a name takes a Label or an `aria-label`.

## Example

```tsx
import { Field, FieldDescription, FieldGroup, FieldLabel, FieldLegend, FieldSet, Input } from "@basis/ui";

<FieldSet>
  <FieldLegend>Ticket</FieldLegend>
  <FieldGroup>
    <Field>
      <FieldLabel htmlFor="cusip">CUSIP</FieldLabel>
      <Input id="cusip" aria-describedby="cusip-help" />
      <FieldDescription id="cusip-help">Nine characters, check digit last.</FieldDescription>
    </Field>
  </FieldGroup>
</FieldSet>;
```

## Props

```ts
/** A field's layout: its label above its control (`vertical`), beside it (`horizontal`), or beside it once the field
 * group is wide enough (`responsive`). An invalid field, marked `data-invalid`, draws its label in the destructive
 * colour; its `FieldError` says why in words. */
const fieldVariants: {
  readonly orientation?: "horizontal" | "responsive" | "vertical";
};
/** A fieldset's legend: a heading for the set (`legend`), or a label's size for a set of choices (`label`). */
const fieldLegendVariants: {
  readonly variant?: "label" | "legend";
};
/** A `<fieldset>`: a set of fields under one `FieldLegend`, such as a trade's settlement details. */
function FieldSet({ className, ...props }: ComponentProps<"fieldset">): ReactElement;
/** A fieldset's `<legend>`. `variant="label"` sizes it as a label, for a set of checkboxes or radios. */
function FieldLegend({ className, variant, ...props }: ComponentProps<"legend"> & VariantProps<typeof fieldLegendVariants>): ReactElement;
/** Fields stacked with the form's spacing. A `responsive` field lays its label beside its control once the group is
 * wide enough. */
function FieldGroup({ className, ...props }: ComponentProps<"div">): ReactElement;
function Field({ className, orientation, ...props }: ComponentProps<"div"> & VariantProps<typeof fieldVariants>): ReactElement;
/** A horizontal field's label and description, stacked beside its control. */
function FieldContent({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A field's `<label>`. Wrapping a whole `Field`, it becomes a choice card, tinted while its control is checked. */
function FieldLabel({ className, ...props }: ComponentProps<"label">): ReactElement;
/** A title in a field's content that is not a `<label>`, such as a choice card's heading. */
function FieldTitle({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A field's or fieldset's help text, in the muted colour. */
function FieldDescription({ className, ...props }: ComponentProps<"p">): ReactElement;
/** A line between groups of fields, with optional text on it, such as "or". */
function FieldSeparator({ children, className, ...props }: ComponentProps<"div"> & {
  /** Text on the line, such as "or"; without it, the line is drawn alone. */
  readonly children?: ReactNode;
}): ReactElement;
/** One error as TanStack Form or a schema reports it, or as text, such as a detail `fieldErrors` returns. */
type FieldErrorEntry = {
  readonly message?: string;
} | string;
/** An error, or a validator's list of them: TanStack Form types a field's errors as each validator's result, which
 * is a list when a form validator returns several for one field, and flattens them only when it runs. */
type FieldErrors = readonly (FieldErrorEntry | readonly FieldErrorEntry[])[];
/** The field's errors in words, in the destructive colour, announced as they appear. Pass TanStack Form's
 * `field.state.meta.errors` as `errors`, or the field's entry from `fieldErrors`; it shows one error as a line and
 * several as a list, each message once, and nothing while there is no error. Its own `children` replace them. */
function FieldError({ className, children, errors, ...props }: ComponentProps<"div"> & {
  /** The field's errors: TanStack Form's `field.state.meta.errors`, the field's entry from `fieldErrors`, or a schema's
   * issues. Nothing shows while there are none. */
  readonly errors?: FieldErrors;
}): ReactElement | null;
```
