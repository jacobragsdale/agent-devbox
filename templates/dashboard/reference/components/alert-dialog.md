# AlertDialog, AlertDialogAction, AlertDialogCancel and parts

`import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogMedia, AlertDialogOverlay, AlertDialogPortal, AlertDialogTitle, AlertDialogTrigger } from "@basis/ui";`

An alert dialog: a dialog that asks the user to confirm or cancel an action. Unlike Dialog, a click outside does not close it; Escape and its cancel button do, and focus returns to the trigger.

For confirming an action that cannot be undone, such as cancelling an order, which the user must answer before going on. For a form or details, use Dialog.

## Example

```tsx
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
  Button,
} from "@basis/ui";
import { useState } from "react";

// The action does not close the dialog by itself: hold `open`, and close it once the action has run.
const [open, setOpen] = useState(false);

<AlertDialog open={open} onOpenChange={setOpen}>
  <AlertDialogTrigger render={<Button variant="destructive" />}>Cancel order</AlertDialogTrigger>
  <AlertDialogContent>
    <AlertDialogHeader>
      <AlertDialogTitle>Cancel this order?</AlertDialogTitle>
      <AlertDialogDescription>The order leaves the book and cannot be restored.</AlertDialogDescription>
    </AlertDialogHeader>
    <AlertDialogFooter>
      <AlertDialogCancel>Keep it</AlertDialogCancel>
      <AlertDialogAction onClick={() => { setOpen(false); }}>Cancel order</AlertDialogAction>
    </AlertDialogFooter>
  </AlertDialogContent>
</AlertDialog>;
```

## Props

```ts
function AlertDialog$1(props: AlertDialog.Root.Props): ReactElement;
/** The control that opens the alert dialog; `render={<Button variant="destructive" />}` makes it a button. */
function AlertDialogTrigger(props: AlertDialog.Trigger.Props): ReactElement;
/** Renders the alert dialog's popup into the page's body, outside the trigger's layout. `AlertDialogContent`
 * includes one. */
function AlertDialogPortal(props: AlertDialog.Portal.Props): ReactElement;
/** The veil over the page behind an open alert dialog. */
function AlertDialogOverlay({ className, ...props }: AlertDialog.Backdrop.Props): ReactElement;
/** The alert dialog's window, in a portal over the veil. `size="sm"` makes it narrow, with its text centred and its
 * two actions side by side. */
function AlertDialogContent({ className, size, children, ...props }: AlertDialog.Popup.Props & {
  /** How wide the window is; the small one centres its text and sets its two actions side by side. */
  readonly size?: "default" | "sm";
}): ReactElement;
/** The media, title and description: centred, and at the start at the default size on a wide screen. */
function AlertDialogHeader({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The actions, on a muted band across the dialog's foot: in a row at the end, or two equal columns when small. */
function AlertDialogFooter({ className, ...props }: ComponentProps<"div">): ReactElement;
/** An icon above the title, on a tile; it sizes the icon inside it. The tile is `secondary`, where shadcn's is `muted`,
 * which in this theme's dark mode is the popover's own colour. */
function AlertDialogMedia({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The alert dialog's title, which names it for assistive technology. */
function AlertDialogTitle({ className, ...props }: AlertDialog.Title.Props): ReactElement;
/** What the action does and what it cannot undo, which describes the dialog for assistive technology. */
function AlertDialogDescription({ className, ...props }: AlertDialog.Description.Props): ReactElement;
/** The action the dialog confirms: a button drawn as a Button, which does not close the dialog by itself, so its
 * handler closes it once the action has run. */
function AlertDialogAction({ className, variant, size, ...props }: Button.Props & VariantProps<typeof buttonVariants>): ReactElement;
/** The button that closes the dialog without acting, drawn as an outline Button unless `variant` says otherwise. */
function AlertDialogCancel({ className, variant, size, ...props }: AlertDialog.Close.Props & VariantProps<typeof buttonVariants>): ReactElement;
```
