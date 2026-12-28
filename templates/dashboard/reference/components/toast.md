# Toast, ToastAction, ToastClose and parts

`import { Toast, ToastAction, ToastClose, ToastContent, ToastDescription, ToastPortal, ToastProvider, ToastTitle, ToastViewport, Toaster } from "@basis/ui";`

The provider and the viewport, with every toast the manager raises: the app's `toast` unless `toastManager` names another. Render it once, around the app or beside it. `limit` (3 by default) caps how many show at once, and `timeout` (5000 ms) how long each stays.

Render it once, as BasisApp does, and raise a toast with `toast` for a passing message, such as "Trade booked". For a message that stays, use Alert; for a query's error on the page, ErrorAlert.

## Example

```tsx
import { Button, Toaster, toast } from "@basis/ui";

<>
  <Toaster />
  <Button
    onClick={() => {
      toast.add({ description: "Bought 5,000 par at 99-16.", title: "Trade booked", type: "success" });
    }}
  >
    Book
  </Button>
</>;
```

## Props

```ts
/** The provider every toast part needs. `<Toaster />` includes one; use this to build a list of your own. */
function ToastProvider(props: Toast.Provider.Props): ReactElement;
/** Renders the toasts into the page's body. `Toaster` includes one. */
function ToastPortal(props: Toast.Portal.Props): ReactElement;
/** Where the toasts appear: the bottom right corner, or across the bottom on a narrow screen, over every popup and
 * dialog's veil, so a toast raised while a dialog is open is read and clicked. */
function ToastViewport({ className, ...props }: Toast.Viewport.Props): ReactElement;
/** One toast, drawn in the look its `type` picks. */
function Toast$1({ className, toast: toastObject, ...props }: Toast.Root.Props): ReactElement;
/** A toast's text and action, inside the toast. */
function ToastContent({ className, ...props }: Toast.Content.Props): ReactElement;
/** The toast's title, which also names it. It shows the toast's `title` unless given children. */
function ToastTitle({ className, ...props }: Toast.Title.Props): ReactElement;
/** A toast's text, under its title. */
function ToastDescription({ className, ...props }: Toast.Description.Props): ReactElement;
/** The toast's action, a small outline Button, shown when the toast has `actionProps`, as in
 * `toast.add({ title: "Order cancelled", actionProps: { children: "Undo", onClick: restore } })`. */
function ToastAction({ className, render, ...props }: Toast.Action.Props): ReactElement;
/** A ghost icon Button, named "Close notification", that closes the toast. */
function ToastClose({ className, children, render, ...props }: Toast.Close.Props): ReactElement;
function Toaster({ children, toastManager, ...props }: Toast.Provider.Props): ReactElement;
```
