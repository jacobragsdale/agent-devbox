# Dialog, DialogClose, DialogContent and parts

`import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogOverlay, DialogPortal, DialogTitle, DialogTrigger } from "@basis/ui";`

A dialog: a window over the page that holds the user until it closes. Escape, a click outside and its close button close it, and focus returns to the trigger.

For a short task that holds the user before they go back to the page, such as editing a position. For a confirmation, use AlertDialog; for a panel beside the page, Sheet; for a few fields by their button, Popover.

## Example

```tsx
import {
  Button,
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@basis/ui";

<Dialog>
  <DialogTrigger render={<Button variant="outline" />}>Edit position</DialogTrigger>
  <DialogContent>
    <DialogHeader>
      <DialogTitle>Edit position</DialogTitle>
      <DialogDescription>Change the book this position sits in.</DialogDescription>
    </DialogHeader>
    <DialogFooter>
      <DialogClose render={<Button variant="outline" />}>Close</DialogClose>
    </DialogFooter>
  </DialogContent>
</Dialog>;
```

## Props

```ts
function Dialog$1(props: Dialog.Root.Props): ReactElement;
/** The control that opens the dialog; `render={<Button />}` makes it a button. */
function DialogTrigger(props: Dialog.Trigger.Props): ReactElement;
/** Renders the dialog's popup into the page's body. `DialogContent` includes one. */
function DialogPortal(props: Dialog.Portal.Props): ReactElement;
/** A control that closes the dialog; `render={<Button variant="outline" />}` makes it a button. */
function DialogClose(props: Dialog.Close.Props): ReactElement;
/** The veil over the page behind an open dialog. */
function DialogOverlay({ className, ...props }: Dialog.Backdrop.Props): ReactElement;
/** The dialog's window, in a portal over the veil, with a close button in its corner unless `showCloseButton` is
 * false. `className` may set its width, such as `sm:max-w-lg`. */
function DialogContent({ className, children, showCloseButton, size, ...props }: Dialog.Popup.Props & {
  /** Whether the window has a close button in its corner; true by default. */
  readonly showCloseButton?: boolean;
  /** `fill` lets a dialog that shows a large diagram or image size up to the viewport without scrolling twice. */
  readonly size?: "default" | "fill";
}): ReactElement;
/** The dialog's title and description, stacked at its top. */
function DialogHeader({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The dialog's actions, on a muted band across its foot: stacked with the first last on a narrow screen, in a row
 * at the end otherwise. `showCloseButton` adds a Close button. */
function DialogFooter({ className, showCloseButton, children, ...props }: ComponentProps<"div"> & {
  /** Whether the footer ends in a Close button that closes the dialog; false by default. */
  readonly showCloseButton?: boolean;
}): ReactElement;
/** The dialog's title, which names it for assistive technology. */
function DialogTitle({ className, ...props }: Dialog.Title.Props): ReactElement;
/** A line under the title, which describes the dialog for assistive technology. */
function DialogDescription({ className, ...props }: Dialog.Description.Props): ReactElement;
```
