# ErrorAlert, ErrorAlertAction

`import { ErrorAlert, ErrorAlertAction } from "@basis/ui";`

A destructive Alert describing `error`, announced at once to a screen reader and named by its title.

For a query's or an API's error on the page, with a retry, or for a form's refusal above its button, with the page's own action where it has one. A failed mutation raises a toast through toastError instead, and QueryState shows every state of a query.

## Example

```tsx
import { ApiError, ErrorAlert } from "@basis/ui";

const changed = new ApiError(
  409,
  {
    detail: "Version 3 is not the trade's latest: it is at version 4.",
    title: "The trade has changed",
    type: "stale-trade",
  },
  "The trade has changed",
);

<>
  <ErrorAlert error={new Error("The positions could not be loaded.")} onRetry={() => undefined} />
  <ErrorAlert
    error={changed}
    action={{ label: "Load the latest version", onClick: () => undefined }}
  />
</>;
```

## Props

```ts
/** A way forward from a refusal, drawn as the alert's button. */
interface ErrorAlertAction {
  /** The button's text, saying what it does, such as "Load the latest version". */
  readonly label: string;
  /** Called when the button is pressed. */
  readonly onClick: () => void;
}
interface ErrorAlertBase {
  /** The error to show, such as a query's or a mutation's `error`; with `null` or `undefined` nothing renders. */
  readonly error: unknown;
  /** Places the alert, as with `mb-4`; its look is fixed. */
  readonly className?: string;
}
/** An alert that may offer to try again. */
interface RetryErrorAlertProps extends ErrorAlertBase {
  /** Adds a "Try again" button that calls it, such as a query's `refetch`. Not with `action`. */
  readonly onRetry?: (() => void);
  readonly action?: undefined;
}
/** An alert that may offer the page's own way forward. */
interface ActionErrorAlertProps extends ErrorAlertBase {
  readonly onRetry?: undefined;
  /** Adds a button of the page's own, `{ label, onClick }`, for a refusal that trying again would repeat, such as
   * `{ label: "Load the latest version", onClick: reload }` after a 409. Not with `onRetry`. */
  readonly action?: ErrorAlertAction;
}
type ErrorAlertProps = RetryErrorAlertProps | ActionErrorAlertProps;
function ErrorAlert({ error, onRetry, action, className }: ErrorAlertProps): ReactElement | null;
```
