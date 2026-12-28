# Alert, AlertAction, AlertDescription and parts

`import { Alert, AlertAction, AlertDescription, AlertTitle } from "@basis/ui";`

A callout: an optional icon first, then an AlertTitle, an AlertDescription and an AlertAction. A status variant pairs its colour with an icon, such as `CircleCheckIcon` for `success`. `appearance="quiet"` leaves the background clear and uses the status colour for the icon, title and a rule along the start.

For a message that stays on the page, such as a warning about late data. Give a notice beside others, or one that does not block the work, `appearance="quiet"`; keep the tinted default for an error that stops it. For an API's error, use ErrorAlert; for a passing message, a toast; for a confirmation, AlertDialog.

## Example

```tsx
import { Alert, AlertDescription, AlertTitle } from "@basis/ui";

<Alert variant="warning">
  <AlertTitle>Prices are stale</AlertTitle>
  <AlertDescription>The last price arrived at 09:30.</AlertDescription>
</Alert>;
```

## Props

```ts
/** Alert's look. In the `tinted` appearance, the default, the status variants sit on their status's `-subtle` tint
 * with the status colour as text, a pair the theme holds to 5.5:1, and their description takes the status colour too,
 * since muted text on a tint does not. In the `quiet` one an alert leaves the background clear,
 * and only its icon, its title and a 2 px rule along its start take the status's colours, so several on a page read
 * as notices rather than slabs. Show the status with an icon as well as the colour. */
const alertVariants: {
  readonly variant?: "default" | "destructive" | "info" | "success" | "warning";
  readonly appearance?: "quiet" | "tinted";
};
function Alert({ className, variant, appearance, ...props }: ComponentProps<"div"> & VariantProps<typeof alertVariants>): ReactElement;
/** The alert's title, which also names it. */
function AlertTitle({ className, id, ...props }: ComponentProps<"div">): ReactElement;
/** The alert's text, under its title. */
function AlertDescription({ className, ...props }: ComponentProps<"div">): ReactElement;
/** A control in the alert's top right corner, such as a Button that dismisses it. */
function AlertAction({ className, ...props }: ComponentProps<"div">): ReactElement;
```
