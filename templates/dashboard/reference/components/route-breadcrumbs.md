# RouteBreadcrumbs

`import { RouteBreadcrumbs } from "@basis/ui";`

The trail to the page shown, from the titles its routes set in `staticData`. `AppShell` puts it in the header.

AppShell shows one in its header; use it alone only in a layout of the app's own. For a trail built by hand, use Breadcrumb.

## Example

```tsx
import { RouteBreadcrumbs } from "@basis/ui";

<RouteBreadcrumbs />;
```

## Props

```ts
function RouteBreadcrumbs(): ReactElement;
```
