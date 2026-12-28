# HoverCard, HoverCardContent, HoverCardTrigger

`import { HoverCard, HoverCardContent, HoverCardTrigger } from "@basis/ui";`

A hover card: a preview of what a link leads to, shown while the pointer rests on the link or the link has keyboard focus. It is for sighted pointer users; what it shows must also be reachable by following the link.

For a preview of what a link leads to, such as an issuer's summary on its name. For a short label, use Tooltip; for content a touch or keyboard user must reach, Popover.

## Example

```tsx
import { HoverCard, HoverCardContent, HoverCardTrigger } from "@basis/ui";

<HoverCard>
  <HoverCardTrigger href="/bonds/US91282CRF04">US91282CRF04</HoverCardTrigger>
  <HoverCardContent>Treasury 4.125% 2036</HoverCardContent>
</HoverCard>;
```

## Props

```ts
function HoverCard(props: PreviewCard.Root.Props): ReactElement;
/** The link the card previews: an `<a>`, which takes `href`. */
function HoverCardTrigger(props: PreviewCard.Trigger.Props): ReactElement;
/** The card, in a portal, on the trigger's `side` (`bottom` by default). `className` may set its width. */
function HoverCardContent({ className, side, sideOffset, align, alignOffset, ...props }: PreviewCard.Popup.Props & Pick<PreviewCard.Positioner.Props, "align" | "alignOffset" | "side" | "sideOffset">): ReactElement;
```
