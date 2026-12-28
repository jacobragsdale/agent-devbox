# ClassValue, cn

`import { ClassValue, cn } from "@basis/ui";`

The classes given, as one `className`: strings, and arrays and objects of them as clsx reads them, with `false`, `null` and `undefined` dropped and a later Tailwind class winning over an earlier one it conflicts with.

To choose between whole classes with a condition on an app's own element, such as a loss's colour, so that every class stays written where the lint and Tailwind can read it. A component's look is its variant, not a class.

## Props

```ts
function cn$1(...classes: Parameters<typeof cn>): string;
```
