# ScrollArea, ScrollBar

`import { ScrollArea, ScrollBar } from "@basis/ui";`

A region that scrolls its content with a thin scrollbar of the theme's own, vertical by default. Give it a height, such as `h-72`, and it scrolls what overflows. Add a horizontal `ScrollBar` for content wider than it.

For a region of fixed height that scrolls its content, such as a long list in a popover, with the theme's thin scrollbar.

## Example

```tsx
import { ScrollArea } from "@basis/ui";

<ScrollArea className="h-48">
  <p>A long list of trades.</p>
</ScrollArea>;
```

## Props

```ts
/** A scrollbar for a `ScrollArea`, vertical by default; `ScrollArea` already holds a vertical one. */
function ScrollBar({ className, orientation, ...props }: ScrollArea.Scrollbar.Props): ReactElement;
function ScrollArea$1({ className, children, ...props }: ScrollArea.Root.Props): ReactElement;
```
