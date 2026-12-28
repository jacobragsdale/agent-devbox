# TypographyEyebrow, TypographyH1, TypographyH2 and parts

`import { TypographyEyebrow, TypographyH1, TypographyH2, TypographyH3, TypographyH4, TypographyInlineCode, TypographyLead, TypographyList, TypographyMuted, TypographyP } from "@basis/ui";`

A page's title, in an `<h1>`.

For a page's title. The text below it takes its look from TypographyH2 to TypographyH4, TypographyP and the rest, never from classes on a plain element; a number in it, from Num.

## Example

```tsx
import { TypographyH1, TypographyMuted, TypographyP } from "@basis/ui";

<>
  <TypographyH1>Rates book</TypographyH1>
  <TypographyP>Positions as of yesterday's close.</TypographyP>
  <TypographyMuted>Prices from the 16:00 snapshot.</TypographyMuted>
</>;
```

## Props

```ts
function TypographyH1({ className, render, ...props }: useRender.ComponentProps<"h1">): ReactElement;
/** A section's title, in an `<h2>`, ruled off beneath. */
function TypographyH2({ className, render, ...props }: useRender.ComponentProps<"h2">): ReactElement;
/** A third-level heading, in the theme's type scale. */
function TypographyH3({ className, render, ...props }: useRender.ComponentProps<"h3">): ReactElement;
/** A fourth-level heading, in the theme's type scale. */
function TypographyH4({ className, render, ...props }: useRender.ComponentProps<"h4">): ReactElement;
/** A short label over a title, such as its section, its dates or its kind, in small capitals' manner: small, spaced
 * and muted, in a `<p>`. */
function TypographyEyebrow({ className, render, ...props }: useRender.ComponentProps<"p">): ReactElement;
/** Body text, in a `<p>`. */
function TypographyP({ className, render, ...props }: useRender.ComponentProps<"p">): ReactElement;
/** A larger, muted paragraph that introduces a page, under its title. */
function TypographyLead({ className, render, ...props }: useRender.ComponentProps<"p">): ReactElement;
/** Secondary text, such as a note under a figure or when its data was last current. */
function TypographyMuted({ className, render, ...props }: useRender.ComponentProps<"p">): ReactElement;
/** Code within a sentence, such as an identifier or a command, in a `<code>`. */
function TypographyInlineCode({ className, render, ...props }: useRender.ComponentProps<"code">): ReactElement;
/** A bulleted list, in a `<ul>` of `<li>` items. */
function TypographyList({ className, render, ...props }: useRender.ComponentProps<"ul">): ReactElement;
```
