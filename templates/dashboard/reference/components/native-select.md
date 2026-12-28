# NativeSelect, NativeSelectOptGroup, NativeSelectOption

`import { NativeSelect, NativeSelectOptGroup, NativeSelectOption } from "@basis/ui";`

A native `<select>`. `className` places its wrapper; name it with a `Label` whose `htmlFor` is its `id`.

For a short list of options where the browser's own control serves, such as on a touch screen. For the theme's popup, or items with icons or descriptions, use Select.

## Example

```tsx
import { NativeSelect, NativeSelectOption } from "@basis/ui";

<NativeSelect aria-label="Currency" defaultValue="USD">
  <NativeSelectOption value="USD">USD</NativeSelectOption>
  <NativeSelectOption value="EUR">EUR</NativeSelectOption>
</NativeSelect>;
```

## Props

```ts
/** A native select, at Input's height (`default`) or a step smaller (`sm`), which keeps the 24 px target in the
 * compact density. */
const nativeSelectVariants: {
  readonly size?: "default" | "sm";
};
type NativeSelectProps = Omit<ComponentProps<"select">, "size"> & VariantProps<typeof nativeSelectVariants>;
function NativeSelect({ className, size, ...props }: NativeSelectProps): ReactElement;
/** One `<option>`. */
function NativeSelectOption({ className, ...props }: ComponentProps<"option">): ReactElement;
/** An `<optgroup>` of options under a label. */
function NativeSelectOptGroup({ className, ...props }: ComponentProps<"optgroup">): ReactElement;
```
