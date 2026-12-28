# CommandPalette

`import { CommandPalette } from "@basis/ui";`

Opens with Ctrl+K and goes to any page of the app, runs commands, or searches entities. `AppShell` holds one.

AppShell holds one, and takes its `commands` and `searchEntities`; use it alone only in a layout of the app's own. For a searchable list inside a page, use Command.

## Example

```tsx
import { CommandPalette, RefreshCwIcon, ShortcutProvider } from "@basis/ui";

<ShortcutProvider>
  <CommandPalette
    commands={[
      {
        group: "Prices",
        icon: RefreshCwIcon,
        id: "refresh",
        keywords: ["reload"],
        label: "Refresh prices",
        run: () => undefined,
        shortcut: "mod+shift+r",
      },
    ]}
  />
</ShortcutProvider>;
```

## Props

```ts
interface CommandPaletteProps {
  /** The app's own commands, each with its label and what it runs, and its keywords, group, icon and shortcut if it
   * has them, listed after the app's pages. */
  readonly commands?: readonly PaletteCommand[];
  /** Optional async entity search (e.g. CUSIPs, accounts, counterparties) run as the user types. */
  readonly searchEntities?: ((query: string, signal: AbortSignal) => Promise<readonly PaletteCommand[]>);
}
function CommandPalette({ commands, searchEntities }: CommandPaletteProps): ReactElement;
```
