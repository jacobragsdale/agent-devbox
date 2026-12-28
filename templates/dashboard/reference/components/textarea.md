# Textarea

`import { Textarea } from "@basis/ui";`

A multi-line text input, at least 16 steps of the spacing scale tall, growing with its content.

For text of several lines, such as a trade's comment. For one line, use Input.

## Example

```tsx
import { Field, FieldLabel, Textarea } from "@basis/ui";

<Field>
  <FieldLabel htmlFor="note">Note</FieldLabel>
  <Textarea id="note" placeholder="Why the trade was amended" />
</Field>;
```

## Props

```ts
function Textarea({ className, ...props }: ComponentProps<"textarea">): ReactElement;
```
