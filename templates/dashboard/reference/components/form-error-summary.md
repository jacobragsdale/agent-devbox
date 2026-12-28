# FormErrorSummary, SummaryFieldError

`import { FormErrorSummary, SummaryFieldError } from "@basis/ui";`

Summarizes invalid fields in a long form as one destructive alert whose links jump focus directly to each offending control. Renders nothing when `errors` is empty.

At the top or bottom of multi-section order tickets or settlement forms when submit validation fails. Pair with `focusFirstInvalidField` inside your form's `onSubmitInvalid` handler.

## Example

```tsx
import { FormErrorSummary } from "@basis/ui";

<FormErrorSummary
  errors={[{ label: "Face amount", message: "Enter an amount.", name: "face" }]}
/>;
```

## Props

```ts
/** One invalid field shown in `FormErrorSummary`. */
interface SummaryFieldError {
  /** Field `name` attribute (or element `id`) to focus when clicked. */
  readonly name: string;
  /** Human-readable label shown before the message; defaults to `name` when omitted. */
  readonly label?: string;
  /** The validation error message. */
  readonly message: string;
}
interface FormErrorSummaryProps {
  /** Invalid fields to list; renders nothing while empty. */
  readonly errors: readonly SummaryFieldError[];
  /** Alert heading; defaults to a count such as "Fix 2 fields to continue". */
  readonly title?: string;
  /** Places the summary above or below the form. */
  readonly className?: string;
}
function FormErrorSummary({ errors, title, className }: FormErrorSummaryProps): ReactElement | null;
```
