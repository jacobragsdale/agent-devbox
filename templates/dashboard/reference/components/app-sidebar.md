# AppSidebar

`import { AppSidebar } from "@basis/ui";`

The sidebar of an app's pages, from the titles and groups its routes set in `staticData`. `AppShell` holds one.

AppShell holds one; use it alone only in a layout of the app's own. For a sidebar of links built by hand, use SidebarMenu.

## Example

```tsx
import { AppSidebar, SidebarInset, SidebarProvider } from "@basis/ui";

<SidebarProvider>
  <AppSidebar appName="Positions" />
  <SidebarInset>Page</SidebarInset>
</SidebarProvider>;
```

## Props

```ts
interface AppSidebarProps {
  /** The app's name, at the top of the sidebar. */
  readonly appName: string;
  /** The app's mark before its name, such as an icon, on a small tile in the brand's colour; the name's first letter
   * unless set. */
  readonly logo?: ReactNode;
  /** The environment the app runs in, named to the eye by a badge beside the app's name, for a layout whose stripe
   * names it to assistive technology; none unless set. AppShell sets it for development and QA, which it marks with
   * a stripe rather than a labelled bar. */
  readonly environment?: "dev" | "qa" | "prod";
  /** What the sidebar's header holds under the app's name, such as a choice of desk. */
  readonly header?: ReactNode;
  /** The sidebar's footer, the user menu unless set: an app that sets it and keeps the user menu puts `<UserMenu />`
   * in it. */
  readonly footer?: ReactNode;
  /** How the sidebar folds, by its trigger, its rail or Ctrl+B: `offcanvas` slides it away, `icon` folds it to a rail
   * of its pages' icons, each named by a tooltip. The user menu needs the sidebar's width, so a sidebar that folds to
   * icons takes a `footer` of SidebarMenuButtons.
   * @default "offcanvas" */
  readonly collapsible?: "offcanvas" | "icon";
  /** What each page's item shows at its end, by the page's path, such as a count of what needs doing there. */
  readonly badges?: Readonly<Record<string, ReactNode>>;
  /** What the sidebar holds below the pages, such as a list of saved views. */
  readonly sections?: ReactNode;
}
function AppSidebar({ appName, logo, environment, header, footer, collapsible, badges, sections }: AppSidebarProps): ReactElement;
```
