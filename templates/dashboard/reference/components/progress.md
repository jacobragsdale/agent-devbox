# Progress, ProgressIndicator, ProgressLabel and parts

`import { Progress, ProgressIndicator, ProgressLabel, ProgressTrack, ProgressValue } from "@basis/ui";`

A progress bar: its children, such as a label and the value, above a full-width track. `value` is out of `max`, 100 by default, and `null` makes it indeterminate.

For a task whose share done is known, such as an upload. For a wait of unknown length, use Spinner; for content still loading, Skeleton.

## Example

```tsx
import { Progress, ProgressLabel, ProgressValue } from "@basis/ui";

<Progress value={40}>
  <ProgressLabel>Allocating</ProgressLabel>
  <ProgressValue />
</Progress>;
```

## Props

```ts
/** The progress bar's track. `Progress` includes it. */
function ProgressTrack({ className, ...props }: Progress.Track.Props): ReactElement;
/** The filled part of the progress bar's track. `Progress` includes it. */
function ProgressIndicator({ className, ...props }: Progress.Indicator.Props): ReactElement;
function Progress$1({ className, children, value, ...props }: Progress.Root.Props): ReactElement;
/** The bar's name, which labels the `progressbar`. */
function ProgressLabel({ className, ...props }: Progress.Label.Props): ReactElement;
/** The value as text, such as "40%", at the end of the label's line, in tabular figures. */
function ProgressValue({ className, ...props }: Progress.Value.Props): ReactElement;
```
