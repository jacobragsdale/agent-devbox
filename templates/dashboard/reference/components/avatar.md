# Avatar, AvatarBadge, AvatarFallback and parts

`import { Avatar, AvatarBadge, AvatarFallback, AvatarGroup, AvatarGroupCount, AvatarImage } from "@basis/ui";`

A person's picture or initials in a circle: 32 px, or 24 px at `size="sm"` and 40 px at `size="lg"`.

For a person's picture, or their initials while it loads or when there is none, such as a trade's trader.

## Example

```tsx
import { Avatar, AvatarFallback, AvatarImage } from "@basis/ui";

<Avatar>
  <AvatarImage src="/people/dev-user.png" alt="Dev User" />
  <AvatarFallback>DU</AvatarFallback>
</Avatar>;
```

## Props

```ts
function Avatar$1({ className, size, ...props }: Avatar.Root.Props & {
  /** How large the circle is drawn. */
  readonly size?: "default" | "sm" | "lg";
}): ReactElement;
/** The picture, shown once it has loaded. Its `alt` names the person. */
function AvatarImage({ className, ...props }: Avatar.Image.Props): ReactElement;
/** What shows until the picture loads, or in its place: usually the person's initials. */
function AvatarFallback({ className, ...props }: Avatar.Fallback.Props): ReactElement;
/** A dot at the avatar's bottom right, such as a presence indicator; an icon inside it shows from the default size. */
function AvatarBadge({ className, ...props }: ComponentProps<"span">): ReactElement;
/** Avatars overlapping in a row, each ringed in the background colour. */
function AvatarGroup({ className, ...props }: ComponentProps<"div">): ReactElement;
/** The count of avatars a group leaves out, such as "+3", at the size of the group's avatars. */
function AvatarGroupCount({ className, ...props }: ComponentProps<"div">): ReactElement;
```
