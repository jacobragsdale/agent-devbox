# SidebarMenu, SidebarMenuAction, SidebarMenuBadge and parts

`import { SidebarMenu, SidebarMenuAction, SidebarMenuBadge, SidebarMenuItem, SidebarMenuSkeleton, SidebarMenuSub, SidebarMenuSubButton, SidebarMenuSubItem } from "@basis/ui";`

A list of the sidebar's menu items.

For a sidebar of links built by hand. In an app on AppShell, AppSidebar builds it from the routes.

## Example

```tsx
import {
  Sidebar,
  SidebarContent,
  SidebarGroup,
  SidebarGroupContent,
  SidebarGroupLabel,
  SidebarInset,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarProvider,
  SidebarTrigger,
} from "@basis/ui";

<SidebarProvider>
  <Sidebar>
    <SidebarContent>
      <SidebarGroup>
        <SidebarGroupLabel>Books</SidebarGroupLabel>
        <SidebarGroupContent>
          <SidebarMenu>
            <SidebarMenuItem>
              <SidebarMenuButton isActive render={<a href="/positions" />}>
                Positions
              </SidebarMenuButton>
            </SidebarMenuItem>
          </SidebarMenu>
        </SidebarGroupContent>
      </SidebarGroup>
    </SidebarContent>
  </Sidebar>
  <SidebarInset>
    <SidebarTrigger />
  </SidebarInset>
</SidebarProvider>;
```

## Props

```ts
function SidebarMenu({ className, ...props }: ComponentProps<"ul">): ReactElement;
/** One item of a sidebar menu, holding a `SidebarMenuButton` and, optionally, a submenu. */
function SidebarMenuItem({ className, ...props }: ComponentProps<"li">): ReactElement;
type SidebarMenuActionProps = useRender.ComponentProps<"button"> & {
  /** Shows the action only while its item is hovered or focused, from the `md` breakpoint up. */
  readonly showOnHover?: boolean;
};
/** A button at the end of a menu item, such as one that opens the item's menu; name it with `aria-label`. */
function SidebarMenuAction({ className, render, showOnHover, ...props }: SidebarMenuActionProps): ReactElement;
/** A count or short label at the end of a menu item. */
function SidebarMenuBadge({ className, ...props }: ComponentProps<"div">): ReactElement;
type SidebarMenuSkeletonProps = ComponentProps<"div"> & {
  /** Draws an icon's place before the text. */
  readonly showIcon?: boolean;
};
/** A menu item's place while the menu loads. */
function SidebarMenuSkeleton({ className, showIcon, ...props }: SidebarMenuSkeletonProps): ReactElement;
/** A menu item's sub-menu, indented under it and hidden on the icon rail. */
function SidebarMenuSub({ className, ...props }: ComponentProps<"ul">): ReactElement;
/** One item of a sidebar submenu, holding a `SidebarMenuSubButton`. */
function SidebarMenuSubItem({ className, ...props }: ComponentProps<"li">): ReactElement;
type SidebarMenuSubButtonProps = useRender.ComponentProps<"a"> & {
  /** How large the link's text is drawn. */
  readonly size?: "sm" | "md";
  /** Marks the link as the current page's, with `data-active`. */
  readonly isActive?: boolean;
};
/** A sub-menu's link: an `<a>`, or the router's link through `render`. */
function SidebarMenuSubButton({ render, size, isActive, className, ...props }: SidebarMenuSubButtonProps): ReactElement;
```
