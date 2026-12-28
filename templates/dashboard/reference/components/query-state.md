# QueryLike, QueryState

`import { QueryLike, QueryState } from "@basis/ui";`

A query's data, or what stands in for it: loading, failed, empty, and how old it is.

For every state of a query's data in one place: loading, waiting, failed, empty and stale. For an error alone, use ErrorAlert.

## Example

```tsx
import { QueryState } from "@basis/ui";

// A query result as useQuery gives it; here, two positions fetched a minute ago.
const positions = {
  data: [{ cusip: "912828C57", par: 5_000_000 }, { cusip: "037833100", par: 2_000_000 }],
  dataUpdatedAt: Date.now() - 60_000,
  error: null,
  isPending: false,
  refetch: () => undefined,
};

<QueryState query={positions} emptyTitle="No positions" staleAfter={{ minutes: 15 }}>
  {(rows) => (
    <ul>
      {rows.map((row) => (
        <li key={row.cusip}>{row.cusip}</li>
      ))}
    </ul>
  )}
</QueryState>;
```

## Props

```ts
/** The parts of a query QueryState reads, as TanStack Query's `useQuery` returns them. */
interface QueryLike<TData> {
  readonly data: TData;
  readonly error: unknown;
  readonly isPending: boolean;
  /** Whether the query is fetching: TanStack Query's `fetchStatus`. A pending query that is `idle` is disabled, waiting
   * for what it needs, rather than loading. */
  readonly fetchStatus?: "fetching" | "paused" | "idle";
  /** Whether the query is fetching in the background while keeping previous data on screen. */
  readonly isFetching?: boolean;
  /** When the data was fetched, in milliseconds since the epoch; 0 before it ever was. */
  readonly dataUpdatedAt: number;
  readonly refetch: () => unknown;
}
interface QueryStateProps<TData> {
  /** The query, such as a generated client's `usePositions()`. */
  readonly query: QueryLike<TData>;
  /** Draws the data once it is there and not empty. */
  readonly children: (data: TData) => ReactNode;
  /** Whether the data has nothing to show: by default, an empty array. */
  readonly isEmpty?: ((data: TData) => boolean);
  /** What the empty state says, such as "No trades today", and what may change that. */
  readonly emptyTitle?: string;
  /** The empty state's line under its title, such as what may change that. */
  readonly emptyDescription?: string;
  /** An action shown inside the empty state, such as a button to create the first record. */
  readonly emptyAction?: ReactNode;
  /** Who grants access when the query fails with HTTP 403 Forbidden, shown in place of a futile retry button. */
  readonly accessContact?: string;
  /** What the idle state says, while a disabled query waits for what it needs, such as "Choose a book", and what will
   * show once it has it. */
  readonly idleTitle?: string;
  /** The idle state's line under its title, such as what will show once the query has what it needs. */
  readonly idleDescription?: string;
  /** What stands in while the data first loads; three lines of skeleton by default. */
  readonly loading?: ReactNode;
  /** How old the data may be before its time turns to the warning colour, such as `{ minutes: 15 }`; without it, the
   * time is not shown. */
  readonly staleAfter?: Temporal.DurationLike;
  /** Places the states, as with `min-h-40`. */
  readonly className?: string;
}
function QueryState<TData>(props: QueryStateProps<TData>): ReactElement;
```
