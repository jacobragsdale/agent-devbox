# MultiSelect, MultiSelectOption

`import { MultiSelect, MultiSelectOption } from "@basis/ui";`

A select of several options, with "Select all" and a count. Label it with a `FieldLabel` whose `htmlFor` is its `id`, or with `aria-label`.

For choosing several of a short list the page holds, such as books, desks or currencies. For one choice, use Select; for a search an API answers, EntityPicker with `multiple`; for a hierarchy, TreeSelect.

## Example

```tsx
import { Field, FieldLabel, MultiSelect } from "@basis/ui";

const books = [
  { label: "Rates", value: "rates" },
  { label: "Credit", value: "credit" },
  { label: "Agency", value: "agency" },
] as const;

<Field>
  <FieldLabel htmlFor="books">Books</FieldLabel>
  <MultiSelect id="books" options={books} noun="books" defaultValue={["rates", "credit"]} />
</Field>;
```

## Props

```ts
/** One option: its value and the words it shows. */
interface MultiSelectOption<TValue extends string> {
  readonly value: TValue;
  readonly label: string;
}
interface MultiSelectProps<TValue extends string> extends VariantProps<typeof selectTriggerVariants> {
  /** The options, in the order the list shows them. */
  readonly options: readonly MultiSelectOption<TValue>[];
  /** The values chosen, in the options' order, when the app controls them. */
  readonly value?: readonly TValue[];
  /** The values an uncontrolled select starts with; none unless set. */
  readonly defaultValue?: readonly TValue[];
  /** Called with the values chosen, in the options' order, each time one is chosen or cleared. */
  readonly onValueChange?: ((value: readonly TValue[]) => void);
  /** What the options are, in the plural, for the count, such as "books"; "items" unless set. */
  readonly noun?: string;
  /** What the trigger says while none is chosen; "None" unless set. */
  readonly placeholder?: string;
  /** The trigger's id, which a `FieldLabel`'s `htmlFor` names. */
  readonly id?: string;
  /** The trigger's name for assistive technology, where no label names it. */
  readonly "aria-label"?: string;
  /** Whether the select is disabled. */
  readonly disabled?: boolean;
  /** Whether the list is open, when the app controls it, with `onOpenChange`. */
  readonly open?: boolean;
  /** Whether the list starts open, when the select keeps it. */
  readonly defaultOpen?: boolean;
  /** Called with whether the list is open each time it opens or closes. */
  readonly onOpenChange?: ((open: boolean) => void);
  /** The ids of the elements that describe the trigger, such as its field's description and error. */
  readonly "aria-describedby"?: string;
  /** Marks the trigger invalid, as its field's validation finds it. */
  readonly "aria-invalid"?: boolean;
  /** Called when the focus leaves the trigger, as a form marks its field touched. */
  readonly onBlur?: (() => void);
  /** Places the select, as with `w-64`; its look is fixed. */
  readonly className?: string;
}
function MultiSelect<TValue extends string>({ options, value, defaultValue, onValueChange, noun, placeholder, disabled, open, defaultOpen, onOpenChange, ...trigger }: MultiSelectProps<TValue>): ReactElement;
```
