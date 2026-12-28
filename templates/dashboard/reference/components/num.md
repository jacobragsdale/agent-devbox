# Bps, Money, Num and parts

`import { Bps, Money, Num, Pct, Price32 } from "@basis/ui";`

A number, by the formatter's defaults: a whole number with no decimals, such as a count, `58`, and any other with two, `1,234.50`, unless `decimals` says otherwise.

For a number on a page, rounded once by the formatter. For money, use Money; for a rate, Pct or Bps; for a Treasury price, Price32.

## Example

```tsx
import { Bps, Money, Num, Pct, Price32 } from "@basis/ui";

<Num value={1234.5} decimals={2} />; // 1,234.50
<Num value={58} />; // 58: a whole number shows no decimals unless told
<Num value={-1250.5} signed />; // -1,250.50, in the loss colour
<Money value={2_500_000_000} abbreviate="B" />; // $2.5B
<Pct value={0.0525} />; // 5.25%: rates are fractions
<Bps value={0.0025} />; // 25.00 bp; decimals={0} shows 25 bp
<Price32 value={99.515625} />; // 99-16+
```

## Props

```ts
/** What every number component takes. */
interface NumberProps extends Omit<ComponentProps<"span">, "children">, VariantProps<typeof numVariants> {
  /** The number as the API sends it, a double; `null` shows `emptyText` (empty by default), and NaN `—`. */
  readonly value: NumericValue;
  /** Colour a gain `gain` and a loss `loss`, and write a plus sign before a gain. */
  readonly signed?: boolean;
  /** Text shown when `value` is `null` or `undefined`, such as `"—"` in a StatCard or DescriptionList. */
  readonly emptyText?: string;
}
type NumProps = NumberProps & NumberFormat;
function Num({ value, decimals, thousands, abbreviate, suffixes, negative, align, className, ...props }: NumProps): ReactElement;
interface MoneyProps extends NumberProps, NumberFormat {
  /** The ISO 4217 code, which sets the symbol and the default decimals; USD unless set. */
  readonly currency?: string;
}
/** An amount of money, with its currency's symbol after the sign, at the currency's minor units unless abbreviated or
 * told otherwise: `$1,234.50`, `-€12.00`, `$1.5M`, or with par suffixes `$1.5MM`. */
function Money({ value, currency, decimals, thousands, abbreviate, suffixes, negative, align, className, ...props }: MoneyProps): ReactElement;
type PctProps = NumberProps & Omit<NumberFormat, "abbreviate" | "suffixes">;
/** A rate as a percentage, at two decimals unless told otherwise: 0.0525 is `5.25%`. */
function Pct({ value, decimals, thousands, negative, align, className, ...props }: PctProps): ReactElement;
type BpsProps = NumberProps & Omit<NumberFormat, "abbreviate" | "suffixes">;
/** A rate in basis points, from the fraction it arrives as: 0.0025 is `25.00 bp` at the formatter's two decimals for
 * a double, and `25 bp` with `decimals={0}`. */
function Bps({ value, decimals, thousands, negative, align, className, ...props }: BpsProps): ReactElement;
type Price32Props = NumberProps & PriceFormat;
/** A Treasury price in 32nds, as US cash markets quote it: 99.515625 is `99-16+`, and 99.5078125 is `99-162`. */
function Price32({ value, precision, rounding, align, className, ...props }: Price32Props): ReactElement;
```
