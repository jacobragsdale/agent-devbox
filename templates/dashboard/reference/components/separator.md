# Separator

`import { Separator } from "@basis/ui";`

A line between groups of content, horizontal by default. Screen readers announce it as a separator.

For a line between groups of content, such as in a toolbar or a card. A menu takes its own separator part, such as DropdownMenuSeparator, and a form FieldSeparator.

## Example

```tsx
import { Separator } from "@basis/ui";

<>
  <p>Rates</p>
  <Separator />
  <p>Credit</p>
</>;
```

## Props

```ts
function Separator$1({ className, orientation, ...props }: Separator.Props): ReactElement;
```
