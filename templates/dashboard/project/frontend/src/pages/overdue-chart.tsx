/* The dashboard's chart: overdue milestones by owner, drawn by Basis UI's analytics engine. The engine is WebAssembly
 * in a worker, about 1 MB compressed, so the dashboard loads this file lazily and the rest of the page shows first. */

import { Chart, ParallaxProvider } from "@basis/ui/analytics";
import type { ReactElement } from "react";

import type { OwnerCount } from "../api/client.ts";

function OverdueChart({ rows }: { readonly rows: readonly OwnerCount[] }): ReactElement {
  return (
    <ParallaxProvider>
      <Chart
        rows={rows}
        kind="bar"
        x="owner"
        y="overdue"
        formats={{ overdue: { decimals: 0 } }}
        name="overdue milestones"
        label="Overdue milestones by owner"
      />
    </ParallaxProvider>
  );
}

export { OverdueChart };
