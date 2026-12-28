# Kbd, KbdGroup

`import { Kbd, KbdGroup } from "@basis/ui";`

A key, such as `Ctrl` or `K`, in a `<kbd>` element. An icon inside it is sized to the key.

For a key or keys in text or a tooltip, such as Ctrl+K. A menu item's shortcut is its menu's own part, such as DropdownMenuShortcut.

## Example

```tsx
import { Kbd, KbdGroup } from "@basis/ui";

<KbdGroup>
  <Kbd>Ctrl</Kbd>
  <Kbd>K</Kbd>
</KbdGroup>;
```

## Props

```ts
function Kbd({ className, ...props }: ComponentProps<"kbd">): ReactElement;
/** Keys pressed together, such as `Ctrl` `K`: a `<kbd>` holding a Kbd for each key, as HTML nests them. */
function KbdGroup({ className, ...props }: ComponentProps<"kbd">): ReactElement;
```
