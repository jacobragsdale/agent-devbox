# Tabs, TabsContent, TabsList and parts

`import { Tabs, TabsContent, TabsList, TabsTrigger } from "@basis/ui";`

A set of panels shown one at a time, horizontal by default. `defaultValue` or `value` names the open tab, and `onValueChange` hands back the same type, so tabs typed `"summary" | "history"` give one of them.

For panels of one subject shown one at a time, such as a security's summary, cash flows and history. For the app's pages, use routes; for a choice that changes one view, ToggleGroup.

## Example

```tsx
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@basis/ui";

<Tabs defaultValue="positions">
  <TabsList>
    <TabsTrigger value="positions">Positions</TabsTrigger>
    <TabsTrigger value="trades">Trades</TabsTrigger>
  </TabsList>
  <TabsContent value="positions">42 positions</TabsContent>
  <TabsContent value="trades">7 trades today</TabsContent>
</Tabs>;
```

## Props

```ts
/** TabsList's look: `default` sets the triggers on a muted track, `line` underlines the active one. */
const tabsListVariants: {
  readonly variant?: "default" | "line";
};
/** Tabs' props: Base UI's, whose `value`, `defaultValue` and `onValueChange` take any value, declared here to take
 * `TValue`, each tab's value, or `null` for no tab open. */
type TabsProps<TValue extends string = string> = Omit<Tabs.Root.Props, "value" | "defaultValue" | "onValueChange"> & {
  /** The open tab's value, while the app holds it; `null` opens none. */
  readonly value?: TValue;
  /** The tab open as it mounts, while Tabs holds which is open; the first unless set. */
  readonly defaultValue?: TValue;
  /** Called with the tab opened, or `null` when Tabs opens none since no tab it could open is left. */
  readonly onValueChange?: ((value: TValue | null, eventDetails: Tabs.Root.ChangeEventDetails) => void);
};
/** TabsTrigger's props: Base UI's tab, whose `value` is the `TValue` of the panel it opens. */
type TabsTriggerProps<TValue extends string = string> = Omit<Tabs.Tab.Props, "value"> & {
  /** The value of the panel it opens, which Tabs' `value` names while it is open. */
  readonly value: TValue;
};
/** TabsContent's props: Base UI's panel, whose `value` is the `TValue` of the tab that opens it. */
type TabsContentProps<TValue extends string = string> = Omit<Tabs.Panel.Props, "value"> & {
  /** The value of the tab that opens it. */
  readonly value: TValue;
};
function Tabs$1<TValue extends string>({ className, orientation, ...props }: TabsProps<TValue>): ReactElement;
/** The row of triggers, a tablist. `variant="line"` underlines the active trigger instead of raising it. */
function TabsList({ className, variant, ...props }: Tabs.List.Props & VariantProps<typeof tabsListVariants>): ReactElement;
/** A tab, named by its text, that opens the panel with the same `value`. */
function TabsTrigger<TValue extends string>({ className, ...props }: TabsTriggerProps<TValue>): ReactElement;
/** The panel a trigger opens, a tabpanel named by its trigger. */
function TabsContent<TValue extends string>({ className, ...props }: TabsContentProps<TValue>): ReactElement;
```
