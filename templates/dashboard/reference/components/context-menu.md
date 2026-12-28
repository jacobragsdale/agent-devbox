# ContextMenu, ContextMenuCheckboxItem, ContextMenuContent and parts

`import { ContextMenu, ContextMenuCheckboxItem, ContextMenuContent, ContextMenuGroup, ContextMenuItem, ContextMenuLabel, ContextMenuPortal, ContextMenuRadioGroup, ContextMenuRadioItem, ContextMenuSeparator, ContextMenuShortcut, ContextMenuSub, ContextMenuSubContent, ContextMenuSubTrigger, ContextMenuTrigger } from "@basis/ui";`

A context menu: actions on what is under the pointer, opened by a right click or a long press on its trigger, or by the keyboard's context-menu key or Shift+F10. Arrow keys move through its items, Enter or a click runs one, and Escape closes the menu.

For actions on what is under the pointer, such as a row, as a shortcut. Each action must also be reachable another way, such as the row's DropdownMenu, since few users find a right click.

## Example

```tsx
import { ContextMenu, ContextMenuContent, ContextMenuItem, ContextMenuTrigger } from "@basis/ui";

<ContextMenu>
  <ContextMenuTrigger>Right-click a position</ContextMenuTrigger>
  <ContextMenuContent>
    <ContextMenuItem onClick={() => undefined}>Allocate</ContextMenuItem>
    <ContextMenuItem onClick={() => undefined}>Copy CUSIP</ContextMenuItem>
  </ContextMenuContent>
</ContextMenu>;
```

## Props

```ts
function ContextMenu$1(props: ContextMenu.Root.Props): ReactElement;
/** Renders the context menu's popup into the page's body. `ContextMenuContent` includes one. */
function ContextMenuPortal(props: ContextMenu.Portal.Props): ReactElement;
/** The area a right click opens the menu on. */
function ContextMenuTrigger({ className, ...props }: ContextMenu.Trigger.Props): ReactElement;
/** The menu's popup, in a portal, at the pointer. */
function ContextMenuContent({ className, align, alignOffset, side, sideOffset, ...props }: ContextMenu.Popup.Props & Pick<ContextMenu.Positioner.Props, "align" | "alignOffset" | "side" | "sideOffset">): ReactElement;
/** Items that belong together, named by a ContextMenuLabel inside it. */
function ContextMenuGroup(props: ContextMenu.Group.Props): ReactElement;
/** A group's heading, inside its ContextMenuGroup. `inset` lines it up with items that have an icon. */
function ContextMenuLabel(props: ContextMenu.GroupLabel.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** An action. `variant="destructive"` marks one that deletes or cannot be undone; `inset` lines it up with items that
 * have an icon. */
function ContextMenuItem(props: ContextMenu.Item.Props & {
  readonly inset?: boolean;
  readonly variant?: "default" | "destructive";
}): ReactElement;
/** Holds a submenu: a ContextMenuSubTrigger and its ContextMenuSubContent. */
function ContextMenuSub(props: ContextMenu.SubmenuRoot.Props): ReactElement;
/** The item that opens a submenu, on hover, a click, Enter or the right arrow key. */
function ContextMenuSubTrigger(props: ContextMenu.SubmenuTrigger.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** The submenu's popup, beside its trigger. */
function ContextMenuSubContent(props: ComponentProps<typeof ContextMenuContent>): ReactElement;
/** An option that is on or off, with a check at its end when on. */
function ContextMenuCheckboxItem(props: ContextMenu.CheckboxItem.Props & {
  readonly inset?: boolean;
}): ReactElement;
/** ContextMenuRadioGroup's props: Dropdown Menu's, whose `value`, `defaultValue` and `onValueChange` take
 * `TValue`, the value of each option, where Base UI's take any value. */
type ContextMenuRadioGroupProps<TValue extends string = string> = DropdownMenuRadioGroupProps<TValue>;
/** ContextMenuRadioItem's props: Dropdown Menu's, whose `value` is a `TValue`. */
type ContextMenuRadioItemProps<TValue extends string = string> = DropdownMenuRadioItemProps<TValue>;
/** Options of which one is chosen, each a ContextMenuRadioItem. `value`, `defaultValue` and `onValueChange` take one
 * type, as DropdownMenuRadioGroup's do. */
function ContextMenuRadioGroup<TValue extends string>(props: ContextMenuRadioGroupProps<TValue>): ReactElement;
/** One option of a ContextMenuRadioGroup, with a check at its end when chosen. */
function ContextMenuRadioItem<TValue extends string>(props: ContextMenuRadioItemProps<TValue>): ReactElement;
/** A line between groups of a context menu's items. */
function ContextMenuSeparator(props: ContextMenu.Separator.Props): ReactElement;
/** An item's keyboard shortcut, at its end. It only shows the shortcut; the app binds the keys. */
function ContextMenuShortcut(props: ComponentProps<"span">): ReactElement;
```
