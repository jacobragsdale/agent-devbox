# RadioGroup, RadioGroupItem

`import { RadioGroup, RadioGroupItem } from "@basis/ui";`

A set of radio items, one of which is chosen. Name it with `aria-labelledby` pointing at its legend or label. Its `value`, `defaultValue` and `onValueChange` take one type, `TValue`, so a group of `"buy" | "sell"` hands `onValueChange` a side, and each item's `value` is one when typed as `RadioGroupItem<Side>`.

For one choice of a few, about two to five, that should all show at once. For more, use Select; for a choice that changes a view at once, ToggleGroup.

## Example

```tsx
import { Field, FieldLabel, RadioGroup, RadioGroupItem } from "@basis/ui";

<RadioGroup defaultValue="buy" aria-label="Side">
  <Field orientation="horizontal">
    <RadioGroupItem id="side-buy" value="buy" />
    <FieldLabel htmlFor="side-buy">Buy</FieldLabel>
  </Field>
  <Field orientation="horizontal">
    <RadioGroupItem id="side-sell" value="sell" />
    <FieldLabel htmlFor="side-sell">Sell</FieldLabel>
  </Field>
</RadioGroup>;
```

## Props

```ts
/** RadioGroup's props: Base UI's, whose `value`, `defaultValue` and `onValueChange` take `TValue`. */
type RadioGroupProps<TValue extends string = string> = RadioGroup.Props<TValue> & {
  readonly className?: string;
};
/** RadioGroupItem's props: Base UI's radio, whose `value` is a `TValue`. */
type RadioGroupItemProps<TValue extends string = string> = Radio.Root.Props<TValue> & {
  readonly className?: string;
};
function RadioGroup$1<TValue extends string>({ className, ...props }: RadioGroupProps<TValue>): ReactElement;
/** One choice in a RadioGroup, named by a `<label>` around it or a `Label` whose `htmlFor` is its `id`. */
function RadioGroupItem<TValue extends string>({ className, ...props }: RadioGroupItemProps<TValue>): ReactElement;
```
