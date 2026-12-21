import { Badge } from "@basis/ui";
import type { ReactElement } from "react";

import type { MilestoneStatus } from "../api/client.ts";

const labels: Record<MilestoneStatus, string> = {
  at_risk: "At risk",
  done: "Done",
  on_track: "On track",
  overdue: "Overdue",
};

const variants = {
  at_risk: "warning",
  done: "success",
  on_track: "secondary",
  overdue: "destructive",
} as const satisfies Record<MilestoneStatus, string>;

/** A milestone's status as a coloured badge. */
function StatusBadge({ status }: { readonly status: MilestoneStatus }): ReactElement {
  return <Badge variant={variants[status]}>{labels[status]}</Badge>;
}

export { StatusBadge, labels as statusLabels };
