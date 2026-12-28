# SectionHeader

`import { SectionHeader } from "@basis/ui";`

The heading of a group of cards or panels within a page, with an optional count, description and actions.

For the title over a row of cards or a panel within a Page, such as "Positions" over the positions' cards. For the page's own title, Page's; for a card's, CardTitle.

## Example

```tsx
import { Button, SectionHeader } from "@basis/ui";

<SectionHeader
  title="Open orders"
  count={12}
  description="Working on the desk, as of 2:15 p.m."
  actions={
    <Button variant="outline" size="sm">
      New order
    </Button>
  }
/>;
```

## Props

```ts
interface SectionHeaderProps extends Omit<ComponentProps<"div">, "title"> {
  /** The section's title, such as "Open orders". */
  readonly title: ReactNode;
  /** A line under the title, such as what the section holds or the time it is as of. */
  readonly description?: ReactNode;
  /** How many things the section holds, shown beside the title in tabular figures, such as an `<Num>` or a number. */
  readonly count?: ReactNode;
  /** The section's actions, at the header's end, such as a Button or a ButtonGroup. */
  readonly actions?: ReactNode;
  /** The heading's level: `h2`, the default, under the page's title, or `h3` for a section within a section. */
  readonly level?: "h2" | "h3";
}
function SectionHeader({ title, description, count, actions, level, className, ...props }: SectionHeaderProps): ReactElement;
```
