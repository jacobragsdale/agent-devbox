# Command, CommandEmpty, CommandGroup and parts

`import { Command, CommandEmpty, CommandGroup, CommandInput, CommandList, CommandSeparator } from "@basis/ui";`

A command menu: a CommandInput over a CommandList of CommandItems. The list narrows as the user types, the arrow keys move the highlight, and Enter or a click runs the highlighted item's `onSelect`. `label` names the menu for assistive technology, and `shouldFilter={false}` shows every item, for a list the app filters itself.

For a searchable list of actions or pages inside a page or a popover. For the app's Ctrl+K palette, AppShell already holds a CommandPalette; for choosing a form's value, use Combobox.

## Example

```tsx
import { Command, CommandEmpty, CommandGroup, CommandInput, CommandItem, CommandList } from "@basis/ui";

<Command label="Go to">
  <CommandInput placeholder="Search pages" />
  <CommandList>
    <CommandEmpty>No page matches.</CommandEmpty>
    <CommandGroup heading="Pages">
      <CommandItem onSelect={() => undefined}>Positions</CommandItem>
      <CommandItem onSelect={() => undefined}>Trades</CommandItem>
    </CommandGroup>
  </CommandList>
</Command>;
```

## Props

```ts
function Command({ className, label, shouldFilter, loop, ...props }: ComponentProps<"div"> & {
  /** The menu's name for assistive technology: "Commands" by default. */
  readonly label?: string;
  /** Whether the list narrows to the items that match the search; `false` shows every item, for a list the app filters
   * itself. */
  readonly shouldFilter?: boolean;
  /** Whether the arrow keys wrap from the last item through the input to the first: true by default, as in Base UI,
   * where cmdk's is false. */
  readonly loop?: boolean;
}): ReactElement;
/** The search box: a combobox that owns the list, in an InputGroup with a search icon. It takes the Command's `label`
 * as its name unless given an `aria-label`; a placeholder says what to type. */
function CommandInput(props: Omit<Autocomplete.Input.Props, "defaultValue" | "value">): ReactElement;
/** The list of items and groups, which scrolls past `max-h-72`. CommandEmpty may sit inside it. */
function CommandList({ className, children, ...props }: Autocomplete.List.Props): ReactElement;
/** What the list shows when nothing matches the search, which assistive technology announces. */
function CommandEmpty({ className, children, ...props }: ComponentProps<"output">): ReactElement;
/** Items under a `heading`, hidden while none of them matches the search. */
function CommandGroup({ className, heading, children, ...props }: Autocomplete.Group.Props & {
  /** The group's heading, shown above its items; the group has none unless set. */
  readonly heading?: ReactNode;
}): ReactElement;
/** A line between groups, hidden while the user searches unless `alwaysRender` is set. */
function CommandSeparator({ className, alwaysRender, ...props }: Autocomplete.Separator.Props & {
  /** Whether the line stays while the user searches; it hides then unless set. */
  readonly alwaysRender?: boolean;
}): ReactElement | null;
```
