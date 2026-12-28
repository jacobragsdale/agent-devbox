# Slider

`import { Slider } from "@basis/ui";`

A slider. Give it `value` and `onValueChange`, or `defaultValue`; an array of two values draws a range. Name it with `aria-label`, which names each thumb. `onValueChange` hands back what `value` is: a number for a number, a list for a range.

For a value or a range on a scale where the position matters more than the exact figure, such as a threshold. For an exact amount, use AmountInput.

## Example

```tsx
import { Slider } from "@basis/ui";

<Slider defaultValue={25} aria-label="Hedge ratio" />;
```

## Props

```ts
/** A slider's value: one number, for one thumb, or a number for each thumb of a range. */
type SliderValue = number | readonly number[];
/** Slider's props: Base UI's, whose `value`, `defaultValue`, `onValueChange` and `onValueCommitted` take `TValue`, a
 * number or a list of them, so a slider given a number hands back a number. */
type SliderProps<TValue extends SliderValue = SliderValue> = Slider.Root.Props<TValue> & {
  readonly className?: string;
};
function Slider$1<TValue extends SliderValue>({ className, "aria-label": ariaLabel, ...props }: SliderProps<TValue>): ReactElement;
```
