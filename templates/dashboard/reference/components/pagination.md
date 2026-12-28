# Pagination, PaginationContent, PaginationEllipsis and parts

`import { Pagination, PaginationContent, PaginationEllipsis, PaginationItem, PaginationLink, PaginationNext, PaginationPrevious } from "@basis/ui";`

The pages' links: a navigation landmark named "pagination".

Keep the page in the address with `pageSearchSchema` and give each link the router's `Link`.

## Example

```tsx
import {
  Pagination,
  PaginationContent,
  PaginationItem,
  PaginationLink,
  PaginationNext,
  PaginationPrevious,
} from "@basis/ui";

<Pagination>
  <PaginationContent>
    <PaginationItem>
      <PaginationPrevious href="?page=1" />
    </PaginationItem>
    <PaginationItem>
      <PaginationLink href="?page=1">1</PaginationLink>
    </PaginationItem>
    <PaginationItem>
      <PaginationLink href="?page=2" isActive>
        2
      </PaginationLink>
    </PaginationItem>
    <PaginationItem>
      <PaginationNext disabled />
    </PaginationItem>
  </PaginationContent>
</Pagination>;
```

## Props

```ts
function Pagination({ className, ...props }: ComponentProps<"nav">): ReactElement;
/** The row of the pagination's items. */
function PaginationContent({ className, ...props }: ComponentProps<"ul">): ReactElement;
/** One item of the pagination: a link, the previous or next link, or an ellipsis. */
function PaginationItem(props: ComponentProps<"li">): ReactElement;
type PaginationLinkProps = useRender.ComponentProps<"a"> & {
  /** Whether the link is to the page shown, which it marks with `aria-current="page"` and the outline look. */
  readonly isActive?: boolean;
  /** Button's size; `icon` by default, a square for a page number. */
  readonly size?: VariantProps<typeof buttonVariants>["size"];
};
/** A link to one page, drawn as a ghost ButtonLink, or an outline one for the page shown. */
function PaginationLink({ isActive, size, ...props }: PaginationLinkProps): ReactElement;
/** The previous or next link's props. */
type PaginationStepProps = PaginationLinkProps & {
  /** The link's text beside its arrow: "Previous" or "Next" unless set. */
  readonly text?: string;
  /** Whether there is no page that way, as at the first page or the last: a link drops its address and its stop for
   * Tab and is `aria-disabled`; a button keeps its stop, is `aria-disabled` and drops its click. No unless set. */
  readonly disabled?: boolean;
};
/** The link to the previous page, named "Go to previous page", or `disabled` at the first page. Its text shows from the
 * `sm` breakpoint up. */
function PaginationPrevious({ text, disabled, ...props }: PaginationStepProps): ReactElement;
/** The link to the next page, named "Go to next page", or `disabled` at the last page. Its text shows from the `sm`
 * breakpoint up. */
function PaginationNext({ text, disabled, ...props }: PaginationStepProps): ReactElement;
/** Stands for the pages left out between two links. Assistive technology skips it. */
function PaginationEllipsis({ className, ...props }: ComponentProps<"span">): ReactElement;
```
