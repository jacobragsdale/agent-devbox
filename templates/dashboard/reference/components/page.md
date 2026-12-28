# Page

`import { Page } from "@basis/ui";`

A page of the app in AppShell: a header with its title, description and actions, and optionally an eyebrow over the title, facts beside it and line tabs along its foot, and its content, which scrolls or fills the window. Its `breadcrumb` titles the last breadcrumb from its data.

For every page an app's route shows inside AppShell: the shell keeps the sidebar and breadcrumbs, the page its header and content. For a heading inside a page, use TypographyH2 or a Card's title.

## Example

```tsx
import { Badge, Button, Card, CardContent, Page } from "@basis/ui";

// A page that fills the window: its one child takes the height with flex-1, as a grid would.
<Page
  eyebrow="Rates desk"
  title="Trades"
  meta={
    <Badge variant="success" dot>
      Live
    </Badge>
  }
  description="The desk's trades today, newest first."
  actions={<Button variant="outline">Export</Button>}
  layout="fill"
>
  <Card className="flex-1">
    <CardContent>The trades</CardContent>
  </Card>
</Page>;
```

## Props

```ts
interface PageProps {
  /** The page's title, its one level-1 heading. */
  readonly title: string;
  /** A small label over the title, such as the desk or the kind of record the page shows: "Desk · Rates". */
  readonly eyebrow?: ReactNode;
  /** Facts beside the title, such as a Badge of the record's state or the data's as-of date. */
  readonly meta?: ReactNode;
  /** A line under the title on what the page shows. */
  readonly description?: ReactNode;
  /** A TabsList with `variant="line"`, in its Tabs, set along the header's bottom rule, for a page of several
   * views; the panels go in the page's content. */
  readonly tabs?: ReactNode;
  /** The page's own buttons and menus, at the header's end, such as "Export" or "Book a trade". */
  readonly actions?: ReactNode;
  /** How the content takes the height below the header: `scroll`, a column that scrolls, for cards, forms and small
   * tables; or `fill`, the window's height and no more, for a grid, a pivot or a chart, which fills it and scrolls
   * itself; other content takes the height with `flex-1`.
   * @default "scroll" */
  readonly layout?: "scroll" | "fill";
  /** The page's breadcrumb from its data, such as the bond's name on `/bonds/$security` once its query has it, in
   * place of the route's title; the route's title while it is `undefined`. */
  readonly breadcrumb?: string;
  /** The page's content, in a column with the theme's gap. */
  readonly children?: ReactNode;
}
function Page({ title, eyebrow, meta, description, tabs, actions, layout, breadcrumb, children }: PageProps): ReactElement;
```
