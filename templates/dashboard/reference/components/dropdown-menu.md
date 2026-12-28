# DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent and parts

`import { DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuLabel, DropdownMenuPortal, DropdownMenuSeparator, DropdownMenuShortcut, DropdownMenuSub, DropdownMenuSubContent, DropdownMenuSubTrigger, DropdownMenuTrigger } from "@basis/ui";`

A dropdown menu: a list of actions or options behind a button. Arrow keys move through its items, typing jumps to one, Enter or a click runs it, and Escape closes the menu and returns focus to the trigger.

For actions behind a button, such as a row's. For a form's value, use Select; for a right click, ContextMenu.

## Example

```tsx
import { Button, DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@basis/ui";

<DropdownMenu>
  <DropdownMenuTrigger render={<Button variant="outline" />}>Export</DropdownMenuTrigger>
  <DropdownMenuContent><DropdownMenuItem onClick={() => undefined}>As CSV</DropdownMenuItem></DropdownMenuContent>
</DropdownMenu>;
```

## Props

```ts
function DropdownMenu(props: Menu.Root.Props): ReactElement;
/** Renders the dropdown menu's popup into the page's body. `DropdownMenuContent` includes one. */
function DropdownMenuPortal(props: Menu.Portal.Props): ReactElement;
/** The button that opens the menu. Render it as a Button, as in `render={<Button variant="outline" />}`. */
function DropdownMenuTrigger(props: Menu.Trigger.Props): ReactElement;
/** The menu's popup, in a portal, on the `side` (`bottom` by default) of the trigger, or of `anchor` when given. */
function DropdownMenuContent({ align, alignOffset, side, sideOffset, anchor, className, ...props }: Menu.Popup.Props & Pick<Menu.Positioner.Props, "align" | "alignOffset" | "side" | "sideOffset" | "anchor">): ReactElement;
/** Items that belong together, named by a DropdownMenuLabel inside it. */
function DropdownMenuGroup(props: Menu.Group.Props): ReactElement;
/** A group's heading, inside its DropdownMenuGroup. `inset` lines it up with items that have an icon. */
function DropdownMenuLabel({ className, inset, ...props }: Menu.GroupLabel.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** An action. `variant="destructive"` marks one that deletes or cannot be undone; `inset` indents it. */
function DropdownMenuItem({ className, inset, variant, ...props }: Menu.Item.Props & {
  readonly inset?: boolean;
  readonly variant?: "default" | "destructive";
}): ReactElement;
/** Holds a submenu: a DropdownMenuSubTrigger and its DropdownMenuSubContent. */
function DropdownMenuSub(props: Menu.SubmenuRoot.Props): ReactElement;
/** The item that opens a submenu, on hover, a click, Enter or the right arrow key. */
function DropdownMenuSubTrigger({ className, inset, children, ...props }: Menu.SubmenuTrigger.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** The submenu's popup, beside its trigger. */
function DropdownMenuSubContent({ align, alignOffset, side, sideOffset, className, ...props }: ComponentProps<typeof DropdownMenuContent>): ReactElement;
/** An option that is on or off, with a check at its end when on. */
function DropdownMenuCheckboxItem({ className, children, checked, inset, ...props }: Menu.CheckboxItem.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** A line between groups of a dropdown menu's items. */
function DropdownMenuSeparator({ className, ...props }: Menu.Separator.Props): ReactElement;
/** An item's keyboard shortcut, at its end. It only shows the shortcut; the app binds the keys. */
function DropdownMenuShortcut({ className, ...props }: ComponentProps<"span">): ReactElement;
```
