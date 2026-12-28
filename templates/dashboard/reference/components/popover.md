# Popover, PopoverContent, PopoverDescription and parts

`import { Popover, PopoverContent, PopoverDescription, PopoverHeader, PopoverTitle, PopoverTrigger } from "@basis/ui";`

A popover: a panel anchored to its trigger, for a short form or details. Escape and a click outside close it, and focus moves into it and returns to the trigger.

For a short form or details anchored to their trigger, such as a filter's options. For a task that holds the user, use Dialog; for a label, Tooltip; for a list of actions, DropdownMenu.

## Example

```tsx
import { Button, Popover, PopoverContent, PopoverHeader, PopoverTitle, PopoverTrigger } from "@basis/ui";

<Popover>
  <PopoverTrigger render={<Button variant="outline" />}>Columns</PopoverTrigger>
  <PopoverContent>
    <PopoverHeader>
      <PopoverTitle>Columns shown</PopoverTitle>
    </PopoverHeader>
  </PopoverContent>
</Popover>;
```

## Props

```ts
function Popover$1(props: Popover.Root.Props): ReactElement;
/** The control that opens the popover; `render={<Button variant="outline" />}` makes it a button. */
function PopoverTrigger(props: Popover.Trigger.Props): ReactElement;
/** The panel, in a portal, on the trigger's `side` (`bottom` by default) at `sideOffset` pixels from it. `className`
 * may set its width, such as `w-80`. */
function PopoverContent({ className, align, alignOffset, side, sideOffset, ...props }: Popover.Popup.Props & Pick<Popover.Positioner.Props, "align" | "alignOffset" | "side" | "sideOffset">): ReactElement;
/** The popover's title and description, stacked at its top. */
function PopoverHeader({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The popover's title, which names it for assistive technology. */
function PopoverTitle({ className, ...props }: Popover.Title.Props): ReactElement;
/** The popover's description, under its title. */
function PopoverDescription({ className, ...props }: Popover.Description.Props): ReactElement;
```
