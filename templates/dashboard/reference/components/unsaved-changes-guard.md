# UnsavedChangesGuard

`import { UnsavedChangesGuard } from "@basis/ui";`

Asks before the page is left while `when` holds: a dialog for a navigation inside the app, and the browser's own prompt for closing the tab or reloading.

For a form whose changes would be lost by leaving, such as a trade ticket half filled in.

## Example

```tsx
import { UnsavedChangesGuard } from "@basis/ui";

// In a page on TanStack Form: useSelector(form.store, (state) => state.isDirty && !state.isSubmitting
// && !state.isSubmitSuccessful), so the page a successful submit opens is not stopped.
const dirty = true;

<UnsavedChangesGuard when={dirty} />;
```

## Props

```ts
interface UnsavedChangesGuardProps {
  /** Whether the page holds changes not yet saved, such as TanStack Form's `form.state.isDirty` until it submits. */
  readonly when: boolean;
  /** The dialog's title; "Leave without saving?" unless set. */
  readonly title?: string;
  /** What leaving loses; "Your changes on this page are not saved, and leaving discards them." unless set. */
  readonly description?: string;
}
function UnsavedChangesGuard({ when, title, description }: UnsavedChangesGuardProps): ReactElement;
```
