# AppShell

`import { AppShell } from "@basis/ui";`

The layout of an app's pages: the sidebar built from the routes, in their groups, a header with the breadcrumbs, the environment banner, Ctrl+K's command palette and `?`'s list of shortcuts. Make it the root route's component, and put each route's content in a Page. Its first stop for Tab is "Skip to content", and a change of page moves the focus to the new page's heading, its Page's title, and speaks the title.

For the layout of an app's pages: make it the root route's component, and give each page a Page. Put the app's own parts in its slots, `header`, `sidebarHeader` and `sidebarFooter`. An app that needs another layout builds one from the parts it holds, such as AppSidebar and RouteBreadcrumbs.

## Example

```tsx
import { AppShell, Badge, RefreshCwIcon } from "@basis/ui";
import { createRootRoute } from "@tanstack/react-router";

const commands = [
  { icon: RefreshCwIcon, id: "refresh", label: "Refresh prices", run: () => undefined, shortcut: "mod+shift+r" },
];

export const rootRoute = createRootRoute({
  component: () => (
    <AppShell
      appName="Positions"
      environment="qa"
      commands={commands}
      header={<Badge variant="outline">Close of 6 Nov</Badge>}
    />
  ),
});
```

## Props

```ts
interface AppShellProps {
  /** The app's name, at the top of the sidebar and in the browser's tab, after the page's title. */
  readonly appName: string;
  /** The app's mark before its name at the top of the sidebar, such as an icon; the name's first letter unless set. */
  readonly logo?: ReactNode;
  /** The environment the app runs in; none unless set. Production takes the labelled bar across the top, which
   * protects the user by its loudness; development and QA take a thin stripe in their colour, with a badge naming them
   * beside the app's name. */
  readonly environment?: "dev" | "qa" | "prod";
  /** Commands the palette offers beside the app's pages, each with its label, keywords, group, icon and shortcut. */
  readonly commands?: readonly PaletteCommand[];
  /** Optional async entity search (e.g. CUSIPs, accounts, counterparties) surfaced in the command palette. */
  readonly searchEntities?: ((query: string, signal: AbortSignal) => Promise<readonly PaletteCommand[]>);
  /** What the header holds at its end, after the breadcrumbs, such as the data's as-of date or a search. */
  readonly header?: ReactNode;
  /** What the sidebar's header holds under the app's name, such as a choice of desk. */
  readonly sidebarHeader?: ReactNode;
  /** The sidebar's footer, the user menu unless set: an app that sets it and keeps the user menu puts `<UserMenu />`
   * in it. */
  readonly sidebarFooter?: ReactNode;
  /** How the sidebar folds: `offcanvas` slides it away, `icon` folds it to a rail of its pages' icons. The user menu
   * needs the sidebar's width, so an app that folds to icons gives `sidebarFooter` SidebarMenuButtons of its own.
   * @default "offcanvas" */
  readonly collapsible?: "offcanvas" | "icon";
  /** What each page's sidebar item shows at its end, by the page's path, such as `{ "/inbox": 12 }`: a count of what
   * needs doing there, kept current by the app. */
  readonly badges?: Readonly<Record<string, ReactNode>>;
  /** What the sidebar holds below the pages, such as a list of saved views, each a SidebarMenuItem in a
   * SidebarGroup. */
  readonly sidebarSections?: ReactNode;
  /** The page; the matched route's, through `<Outlet />`, unless set. */
  readonly children?: ReactNode;
}
function AppShell(props: AppShellProps): ReactElement;
```
