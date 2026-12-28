# Sheet, SheetClose, SheetContent and parts

`import { Sheet, SheetClose, SheetContent, SheetDescription, SheetFooter, SheetHeader, SheetTitle, SheetTrigger } from "@basis/ui";`

A sheet: a panel over the page from one edge, for a form or details beside the current page. It is a dialog: Escape, a click outside and its close button close it, and focus returns to the trigger.

For a form or details beside the current page, from one edge, such as a trade's detail. For a short task in the middle of the page, use Dialog; for a panel swiped away on a touch screen, Drawer.

## Example

```tsx
import { Button, Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle, SheetTrigger } from "@basis/ui";

<Sheet>
  <SheetTrigger render={<Button variant="outline" />}>Trade details</SheetTrigger>
  <SheetContent>
    <SheetHeader>
      <SheetTitle>Trade details</SheetTitle>
      <SheetDescription>Bought 5,000 par at 99-16.</SheetDescription>
    </SheetHeader>
  </SheetContent>
</Sheet>;
```

## Props

```ts
function Sheet(props: Dialog.Root.Props): ReactElement;
/** The control that opens the sheet; `render={<Button />}` makes it a button. */
function SheetTrigger(props: Dialog.Trigger.Props): ReactElement;
/** A control that closes the sheet; `render={<Button variant="outline" />}` makes it a button. */
function SheetClose(props: Dialog.Close.Props): ReactElement;
/** The panel, in a portal over the veil, against the edge `side` names (`right` by default), with a close button in
 * its corner unless `showCloseButton` is false. */
function SheetContent({ className, children, side, showCloseButton, ...props }: Dialog.Popup.Props & {
  /** The edge of the page the panel comes from: the right by default. */
  readonly side?: "top" | "right" | "bottom" | "left";
  /** Whether the panel has a close button at its top right corner; true by default. */
  readonly showCloseButton?: boolean;
}): ReactElement;
/** The sheet's title and description, stacked at its top. */
function SheetHeader({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The sheet's actions, at its foot. */
function SheetFooter({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The sheet's title, which names it for assistive technology. */
function SheetTitle({ className, ...props }: Dialog.Title.Props): ReactElement;
/** The sheet's description, under its title, which screen readers announce with it. */
function SheetDescription({ className, ...props }: Dialog.Description.Props): ReactElement;
```
