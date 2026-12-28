# Select

`import { Select } from "@basis/ui";`

A select: its trigger and its content, which holds the items. Give it `items` to show an item's label as the value, and `value` with `onValueChange`, or `defaultValue`. Past 100 `items`, it reports an error naming Combobox.

For one choice from a list the page holds, short enough to scan. For a long list, use Combobox; for a search an API answers, EntityPicker; for the browser's own control, NativeSelect.

## Example

```tsx
import { Label, Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@basis/ui";

const tenors = [
  { label: "2Y", value: "2y" },
  { label: "5Y", value: "5y" },
  { label: "10Y", value: "10y" },
];

<>
  <Label htmlFor="tenor">Tenor</Label>
  <Select items={tenors} defaultValue="5y">
    <SelectTrigger id="tenor">
      <SelectValue />
    </SelectTrigger>
    <SelectContent>
      {tenors.map((tenor) => (
        <SelectItem key={tenor.value} value={tenor.value}>
          {tenor.label}
        </SelectItem>
      ))}
    </SelectContent>
  </Select>
</>;
```

## Props

```ts
function Select$1<Value, Multiple extends boolean | undefined = false>(props: Select.Root.Props<Value, Multiple>): ReactElement;
```
