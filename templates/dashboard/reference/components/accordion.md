# Accordion, AccordionContent, AccordionItem and parts

`import { Accordion, AccordionContent, AccordionItem, AccordionTrigger } from "@basis/ui";`

A stack of sections, each opened by its trigger. One opens at a time unless `multiple` is set.

For several sections the user opens one or a few at a time, such as a form's advanced settings. For one section, use Collapsible; for panels shown one at a time under a row of names, Tabs.

## Example

```tsx
import { Accordion, AccordionContent, AccordionItem, AccordionTrigger } from "@basis/ui";

<Accordion>
  <AccordionItem value="terms">
    <AccordionTrigger>Terms</AccordionTrigger>
    <AccordionContent>Semi-annual coupon, 30/360.</AccordionContent>
  </AccordionItem>
</Accordion>;
```

## Props

```ts
function Accordion$1({ className, ...props }: Accordion.Root.Props): ReactElement;
/** One section: a trigger and the content it shows, with a line between it and the next. */
function AccordionItem({ className, ...props }: Accordion.Item.Props): ReactElement;
/** The section's heading: a button, named by its text, that Enter and Space open and close, with a chevron that
 * points down when closed and up when open. Tab moves between the triggers: Base UI 1.9 dropped arrow-key focus
 * between them, as the WAI-ARIA authoring practices did. */
function AccordionTrigger({ className, children, ...props }: Accordion.Trigger.Props): ReactElement;
/** The section's content, a region named by its trigger, which slides open and fades in. */
function AccordionContent({ className, children, ...props }: Accordion.Panel.Props): ReactElement;
```
