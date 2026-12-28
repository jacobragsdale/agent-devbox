# Breadcrumb, BreadcrumbEllipsis, BreadcrumbItem and parts

`import { Breadcrumb, BreadcrumbEllipsis, BreadcrumbItem, BreadcrumbLink, BreadcrumbList, BreadcrumbPage, BreadcrumbSeparator } from "@basis/ui";`

The trail of links to the current page: a navigation landmark named "breadcrumb".

For a trail to the page built by hand. In an app on AppShell, RouteBreadcrumbs builds it from the routes.

## Example

```tsx
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@basis/ui";

<Breadcrumb>
  <BreadcrumbList>
    <BreadcrumbItem>
      <BreadcrumbLink href="/bonds">Bonds</BreadcrumbLink>
    </BreadcrumbItem>
    <BreadcrumbSeparator />
    <BreadcrumbItem>
      <BreadcrumbPage>US91282CRF04</BreadcrumbPage>
    </BreadcrumbItem>
  </BreadcrumbList>
</Breadcrumb>;
```

## Props

```ts
function Breadcrumb({ className, ...props }: ComponentProps<"nav">): ReactElement;
/** The ordered list of the trail's items and separators. */
function BreadcrumbList({ className, ...props }: ComponentProps<"ol">): ReactElement;
/** One step of the trail: a `BreadcrumbLink`, or the `BreadcrumbPage` for the current page. */
function BreadcrumbItem({ className, ...props }: ComponentProps<"li">): ReactElement;
/** A link to an earlier page: an `<a>`, or the router's link through `render`, as in
 * `<BreadcrumbLink render={<Link to="/desks" />}>Desks</BreadcrumbLink>`. */
function BreadcrumbLink({ className, render, ...props }: useRender.ComponentProps<"a">): ReactElement;
/** The current page, which is not a link: marked `aria-current="page"`. shadcn also gives it `role="link"` and
 * `aria-disabled`, which announce a link that cannot be followed or focused; it is plain text here. */
function BreadcrumbPage({ className, ...props }: ComponentProps<"span">): ReactElement;
/** The mark between two items, a chevron unless it is given children. Assistive technology skips it. */
function BreadcrumbSeparator({ children, className, ...props }: ComponentProps<"li">): ReactElement;
/** Stands for the items left out of a long trail, often as a menu's trigger. */
function BreadcrumbEllipsis({ className, ...props }: ComponentProps<"span">): ReactElement;
```
