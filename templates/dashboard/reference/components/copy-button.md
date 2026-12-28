# CopyButton

`import { CopyButton } from "@basis/ui";`

An icon or labelled button that copies `value` to the clipboard, its icon a check for a second after.

For an identifier the user pastes elsewhere, such as a CUSIP, an ISIN or a trade's id, beside it in a table, a DescriptionList or a detail's header. for an action with a word, Button.

## Example

```tsx
import { CopyButton } from "@basis/ui";

<p className="flex items-center gap-1">
  912828XG0
  <CopyButton value="912828XG0" label="Copy CUSIP" />
</p>;
```

## Props

```ts
interface CopyButtonProps extends Omit<Button.Props, "children" | "value" | "aria-label" | "onCopy">, VariantProps<typeof buttonVariants> {
  /** The text it copies, such as a CUSIP. */
  readonly value: string;
  /** Its name, which a screen reader reads, such as "Copy CUSIP". When `text` is set, the label must contain it. */
  readonly label: string;
  /** Words shown beside the icon, such as "Copy Markdown"; icon-only otherwise. */
  readonly text?: string;
  /** Called with the value once it is on the clipboard. */
  readonly onCopied?: ((value: string) => void);
}
function CopyButton({ value, label, text, onCopied, variant, size, className, onClick, ...props }: CopyButtonProps): ReactElement;
```
