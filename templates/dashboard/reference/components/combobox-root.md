# Combobox

`import { Combobox } from "@basis/ui";`

A combobox: an input and the list it filters. Give it `items`, and render each in ComboboxList's child function; `multiple` chooses several, shown as ComboboxChips.

For a list the page holds that is too long to scan. For a short list, use Select; for a search, EntityPicker.

## Example

```tsx
import { Combobox, ComboboxContent, ComboboxEmpty, ComboboxInput, ComboboxItem, ComboboxList } from "@basis/ui";

const issuers = ["Treasury", "Fannie Mae", "Freddie Mac", "World Bank"];

<Combobox items={issuers}>
  <ComboboxInput placeholder="Issuer" aria-label="Issuer" />
  <ComboboxContent>
    <ComboboxEmpty>No issuer matches.</ComboboxEmpty>
    <ComboboxList>
      {(issuer: string) => (
        <ComboboxItem key={issuer} value={issuer}>
          {issuer}
        </ComboboxItem>
      )}
    </ComboboxList>
  </ComboboxContent>
</Combobox>;
```

## Props

```ts
function Combobox$1<Value, Multiple extends boolean | undefined = false, Item = Value>({ limit, ...props }: Combobox.Root.Props<Value, Multiple, Item>): ReactElement;
```
