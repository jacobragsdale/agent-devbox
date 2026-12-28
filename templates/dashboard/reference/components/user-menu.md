# UserMenu

`import { UserMenu } from "@basis/ui";`

The signed-in user's menu: the mode (system, light or dark), density (comfortable or compact), motion (full, or reduced, which stops every transition as the operating system's setting does) and, once more than one ships, the theme every app shows, and signing in or out. A choice is stored on `BasisApp`'s `preferencesDomain`, when it names one. Inside `BasisApp`, which keeps the session; `AppShell` puts it in the sidebar's footer.

AppShell puts one in its sidebar's footer; use it alone only in a layout of the app's own, under BasisApp.

## Example

```tsx
import { UserMenu } from "@basis/ui";

<UserMenu />;
```

## Props

```ts
function UserMenu(): ReactElement;
```
