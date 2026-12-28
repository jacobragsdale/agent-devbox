# Tooltip, TooltipContent, TooltipProvider and parts

`import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@basis/ui";`

A tooltip: a short label for its trigger, shown while the pointer rests on it or it has keyboard focus. It names nothing for assistive technology, so an icon-only trigger still takes an `aria-label`.

For a short label of its trigger, such as an icon-only button's name and, through TooltipContent's `shortcut`, its keys. Touch and screen reader users never see it, so nothing may depend on it; for more than a label, use HoverCard or Popover.

## Example

```tsx
import { Button, Tooltip, TooltipContent, TooltipTrigger } from "@basis/ui";

<Tooltip>
  <TooltipTrigger render={<Button variant="ghost" size="sm" />}>DV01</TooltipTrigger>
  <TooltipContent shortcut="mod+shift+d">Dollar value of a basis point</TooltipContent>
</Tooltip>;
```

## Props

```ts
/** Shares one delay among the tooltips inside it, so that after one opens its neighbours open at once. shadcn's
 * default delay, 0, is kept. */
function TooltipProvider({ delay, ...props }: Tooltip.Provider.Props): ReactElement;
function Tooltip$1(props: Tooltip.Root.Props): ReactElement;
/** The element the tooltip describes; hovering or focusing it shows the tooltip. */
function TooltipTrigger(props: Tooltip.Trigger.Props): ReactElement;
/** The label, in a portal, on the trigger's `side` (`top` by default), with an arrow pointing at the trigger, and the
 * trigger's keys after it when `shortcut` names them. */
function TooltipContent({ className, side, sideOffset, align, alignOffset, shortcut, children, ...props }: Tooltip.Popup.Props & Pick<Tooltip.Positioner.Props, "align" | "alignOffset" | "side" | "sideOffset"> & {
  /** The trigger's keys, in useShortcut's form, such as `"mod+k"`, shown after the label as Kbd in the platform's
   * names, such as Ctrl+K on Windows. */
  readonly shortcut?: string;
}): ReactElement;
```
