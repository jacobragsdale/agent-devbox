# Collapsible, CollapsibleContent, CollapsibleTrigger

`import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@basis/ui";`

A section that shows and hides its content. `open` and `onOpenChange` control it, or `defaultOpen` starts it.

For one section the user shows and hides, such as a filter panel. For several, use Accordion.

## Example

```tsx
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@basis/ui";

<Collapsible>
  <CollapsibleTrigger>Show the cash flows</CollapsibleTrigger>
  <CollapsibleContent>Coupons on 15 May and 15 November.</CollapsibleContent>
</Collapsible>;
```

## Props

```ts
function Collapsible$1(props: Collapsible.Root.Props): ReactElement;
/** The button that opens and closes the content, with `aria-expanded` and `aria-controls` set. Enter and Space
 * toggle it, as on any button. */
function CollapsibleTrigger(props: Collapsible.Trigger.Props): ReactElement;
/** What the collapsible shows when open and hides when closed, sliding open and shut. */
function CollapsibleContent({ className, ...props }: Collapsible.Panel.Props): ReactElement;
```
