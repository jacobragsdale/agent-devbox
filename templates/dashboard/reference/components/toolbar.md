# Toolbar, ToolbarButton, ToolbarGroup and parts

`import { Toolbar, ToolbarButton, ToolbarGroup, ToolbarSeparator } from "@basis/ui";`

A toolbar: name it with `aria-label`, such as "Positions". The arrow keys move between its controls, and Tab reaches it once.

For a few buttons that belong together anywhere, use ButtonGroup; for menus, Menubar.

## Example

```tsx
import { DownloadIcon, RefreshCwIcon, Toolbar, ToolbarButton, ToolbarGroup, ToolbarSeparator } from "@basis/ui";

<Toolbar aria-label="Positions">
  <ToolbarGroup aria-label="Data">
    <ToolbarButton>
      <RefreshCwIcon data-icon="inline-start" />
      Refresh
    </ToolbarButton>
  </ToolbarGroup>
  <ToolbarSeparator />
  <ToolbarButton>
    <DownloadIcon data-icon="inline-start" />
    Export
  </ToolbarButton>
</Toolbar>;
```

## Props

```ts
function Toolbar$1({ className, ...props }: Toolbar.Root.Props): ReactElement;
/** A group of related controls in the toolbar, named with `aria-label`. */
function ToolbarGroup({ className, ...props }: Toolbar.Group.Props): ReactElement;
/** A button in the toolbar, in Button's variants and sizes: ghost and small unless set. */
function ToolbarButton({ className, variant, size, ...props }: Toolbar.Button.Props & VariantProps<typeof buttonVariants>): ReactElement;
/** A line between groups in the toolbar, across its direction: Base UI marks it vertical in a horizontal toolbar. */
function ToolbarSeparator({ className, ...props }: Toolbar.Separator.Props): ReactElement;
```
