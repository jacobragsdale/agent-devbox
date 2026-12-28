# TextLink

`import { TextLink } from "@basis/ui";`

A link in text, in the theme's look for one: an `<a>`, or the element `render` names, such as the router's Link.

For a link within text or in a table's cell: to a page of the app as `<TextLink render={<Link to="/bonds/$security" params={{ security }} />}>`, or elsewhere by `href`. For a link that looks like a button, use ButtonLink; for the app's navigation, the shell's sidebar.

## Props

```ts
type TextLinkProps = useRender.ComponentProps<"a"> & {
  /** `default` is primary and underlined; `quiet` is foreground ink that underlines in `primary-rule` on hover. */
  readonly variant?: "default" | "quiet";
  /** Stretches the link's hit area across its nearest positioned ancestor, such as a Card. */
  readonly cover?: boolean;
};
function TextLink({ className, cover, render, variant, ...props }: TextLinkProps): ReactElement;
```
