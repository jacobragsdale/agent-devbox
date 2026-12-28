# PageSearch, PageSearchOptions, PageSearchSchema and parts

`import { PageSearch, PageSearchOptions, PageSearchSchema, pageSearchSchema, usePageSearch } from "@basis/ui";`

The Zod schema of the page number as a search parameter, `page`, for the route's `validateSearch`, so the router types it for `useSearch`, `Link` and `navigate`: a whole number from 1, absent for the first page, and where the address holds one it cannot read, so `?page=0` or `?page=x` opens the first.

For the route of a page whose rows the API sends a page at a time, as its `validateSearch`; the page reads it with `usePageSearch`.

## Props

```ts
/** The search parameter `page`: a whole number from 1, absent for the first page and where the address names one it
 * cannot hold. */
type PageParameter = z.ZodCatch<z.ZodOptional<z.ZodInt>>;
/** The schema of a paged page's search parameters: `page`, from 1. */
type PageSearchSchema = z.ZodObject<{
  readonly page: PageParameter;
}>;
function pageSearchSchema(): PageSearchSchema;
/** Options of `usePageSearch`. */
interface PageSearchOptions {
  /** How many rows a page asks the API for; 50 unless set. */
  readonly pageSize?: number;
}
/** The page of the API's pages the address names, and how to move to another, as DataTable's `serverPages` takes
 * them. */
interface PageSearch {
  /** The page showing, from 1, as the address holds it: ask the API for this page. */
  readonly page: number;
  /** How many rows a page holds: ask the API for this many. */
  readonly pageSize: number;
  /** Moves to `page`, from 1, in a history entry of its own, keeping the route's other search parameters. */
  readonly onPageChange: (page: number) => void;
}
function usePageSearch({ pageSize }?: PageSearchOptions): PageSearch;
```
