# ShortcutProvider, ShortcutScope

`import { ShortcutProvider, ShortcutScope } from "@basis/ui";`

Keeps the page's keyboard shortcuts: one listener answers them, and `?` opens a list of every one. `AppShell` holds one; an app without the shell wraps its routes in one to use `useShortcut`.

AppShell holds one; wrap the routes in one only in an app without the shell. A component declares its shortcuts with useShortcut.

## Example

```tsx
import { Button, ShortcutProvider, useShortcut } from "@basis/ui";

function Refresh({ onRefresh }: { readonly onRefresh: () => void }) {
  useShortcut("r", "Refresh the positions", onRefresh);
  return <Button onClick={onRefresh}>Refresh</Button>;
}

<ShortcutProvider>
  <Refresh onRefresh={() => undefined} />
</ShortcutProvider>;
```

## Props

```ts
function ShortcutProvider({ children, singleKeyShortcuts }: {
  /** The part of the app whose components declare shortcuts with `useShortcut`. */
  readonly children?: ReactNode;
  /** Whether bare single-key shortcuts (other than `?`) are enabled by default; `true` unless set. Users can also
   * toggle them in the `?` dialog for WCAG 2.1.4 compliance. */
  readonly singleKeyShortcuts?: boolean;
}): ReactElement;
function ShortcutScope({ name, children }: {
  /** What the `?` overlay heads its shortcuts with, such as the page's title. */
  readonly name: string;
  /** The part of the app whose components declare the scope's shortcuts with `useShortcut`. */
  readonly children?: ReactNode;
}): ReactElement;
```
