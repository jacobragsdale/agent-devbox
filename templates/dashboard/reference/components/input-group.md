# InputGroup, InputGroupAddon, InputGroupButton and parts

`import { InputGroup, InputGroupAddon, InputGroupButton, InputGroupInput, InputGroupText, InputGroupTextarea } from "@basis/ui";`

An input's outline holding the input and its addons. Name the input itself, with a `<label>` or `aria-label`.

For an input with an icon, a unit, text or a button inside its outline, such as a search box with its icon. For a plain input, use Input; for controls side by side, ButtonGroup.

## Example

```tsx
import { InputGroup, InputGroupAddon, InputGroupInput, InputGroupText } from "@basis/ui";

<InputGroup>
  <InputGroupInput aria-label="Notional" placeholder="0" />
  <InputGroupAddon align="inline-end">
    <InputGroupText>USD</InputGroupText>
  </InputGroupAddon>
</InputGroup>;
```

## Props

```ts
/** Where an addon sits: before or after the input on its line (`inline-start`, `inline-end`), or on a line of its own
 * above or below it (`block-start`, `block-end`). */
const inputGroupAddonVariants: {
  readonly align?: "block-end" | "block-start" | "inline-end" | "inline-start";
};
/** An input group's button sizes, which are smaller than Button's so the button fits inside the group's outline. They
 * apply over Button's own classes, so the button keeps Button's variants. Sizes below `h-8` keep the 24 px target in
 * the compact density. */
const inputGroupButtonVariants: {
  readonly size?: "icon-sm" | "icon-xs" | "sm" | "xs";
};
function InputGroup({ className, size, ...props }: ComponentProps<"div"> & {
  /** The group's height: the select's default, or `sm` for a dense row. */
  readonly size?: "default" | "sm";
}): ReactElement;
/** Text, an icon or a button inside the group, before or after the input or on a line above or below it. */
function InputGroupAddon({ className, align, ...props }: ComponentProps<"div"> & VariantProps<typeof inputGroupAddonVariants>): ReactElement;
/** A button inside the group, such as a search or copy button, in Button's variants at the group's sizes. It is
 * `type="button"` unless told otherwise, so it never submits the form by accident. */
function InputGroupButton({ className, type, variant, size, ...props }: Omit<Button.Props, "type" | "className"> & Pick<VariantProps<typeof buttonVariants>, "variant"> & VariantProps<typeof inputGroupButtonVariants> & {
  readonly className?: string;
  /** The button's type: `button` by default, so it never submits the form it is in. */
  readonly type?: ComponentProps<"button">["type"];
}): ReactElement;
/** Text inside the group, such as a unit or a currency, in the muted colour. */
function InputGroupText({ className, ...props }: ComponentProps<"span">): ReactElement;
/** The group's input: an Input without its own outline. */
function InputGroupInput({ className, ...props }: ComponentProps<"input">): ReactElement;
/** The group's textarea: a Textarea without its own outline, with addons above or below it. */
function InputGroupTextarea({ className, ...props }: ComponentProps<"textarea">): ReactElement;
```
