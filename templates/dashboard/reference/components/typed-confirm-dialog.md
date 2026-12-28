# TypedConfirmDialog

`import { TypedConfirmDialog } from "@basis/ui";`

A dialog that asks for a name to be typed before an action that cannot be undone.

For deleting or closing something with consequences, such as a book, a fund or a saved model. For an action a click may confirm, use AlertDialog.

## Example

```tsx
import { Button, TypedConfirmDialog } from "@basis/ui";
import { useState } from "react";

const [open, setOpen] = useState(false);

<>
  <Button variant="destructive" onClick={() => { setOpen(true); }}>Delete book</Button>
  <TypedConfirmDialog
    open={open}
    onOpenChange={setOpen}
    title="Delete the book Rates?"
    description="Its positions move to Unassigned. This cannot be undone."
    confirmText="Rates"
    actionLabel="Delete book"
    onConfirm={() => undefined}
  />
</>;
```

## Props

```ts
interface TypedConfirmDialogProps {
  /** Whether the dialog is open; the page holds it, as the action's button opens it. */
  readonly open: boolean;
  /** Called to open or close it: Cancel, Escape and a confirmed action close it. */
  readonly onOpenChange: (open: boolean) => void;
  /** What is asked, such as "Delete the book Rates?". */
  readonly title: string;
  /** What the action does and what it cannot undo. */
  readonly description: ReactNode;
  /** Optional structured review summary shown above the typed input, such as a DescriptionList of trade terms. */
  readonly summary?: ReactNode;
  /** The text to type, such as the book's name; it must match exactly, case and all, its runs of spaces read as one,
   * as the label shows them. An empty text never matches, so the action stays off until there is a subject. */
  readonly confirmText: string;
  /** The button's words, such as "Delete book". */
  readonly actionLabel: string;
  /** The cancel button's words; "Cancel" unless set. */
  readonly cancelLabel?: string;
  /** The confirm button's look: `destructive` by default, or `default` for non-destructive high-stakes actions such as
   * booking a trade.
   * @default "destructive" */
  readonly variant?: "destructive" | "default";
  /** Runs once the text matches and the button is pressed; async promises keep the dialog open with a spinner until
   * resolved, and show an ErrorAlert if rejected. */
  readonly onConfirm: () => void | Promise<void>;
}
function TypedConfirmDialog({ open, onOpenChange, title, description, summary, confirmText, actionLabel, cancelLabel, variant, onConfirm }: TypedConfirmDialogProps): ReactElement;
```
