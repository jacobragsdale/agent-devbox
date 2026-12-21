/* One milestone's details, at /milestones/<id>. A deep link opens here directly: the backend answers every path that
 * is not an API route or a file with the app's index.html. */

import { ButtonLink, DescriptionList, Page, QueryState } from "@basis/ui";
import { useQuery } from "@tanstack/react-query";
import { Link, useParams } from "@tanstack/react-router";
import type { ReactElement } from "react";

import { milestoneQuery } from "../api/client.ts";
import { StatusBadge } from "./status.tsx";

function MilestonePage(): ReactElement {
  const { milestoneId } = useParams({ from: "/milestones/$milestoneId" });
  const milestone = useQuery(milestoneQuery(milestoneId));
  return (
    <Page
      title={milestone.data?.title ?? milestoneId}
      breadcrumb={milestoneId}
      description={milestone.data?.project}
      actions={
        <ButtonLink variant="outline" render={<Link to="/" />}>
          Back to the dashboard
        </ButtonLink>
      }
    >
      <QueryState query={milestone} isEmpty={() => false}>
        {(m) => (
          <DescriptionList
            columns={2}
            items={[
              { description: m.id, term: "ID" },
              { description: <StatusBadge status={m.status} />, term: "Status" },
              { description: m.team, term: "Team" },
              { description: m.owner, term: "Owner" },
              { description: m.due, term: "Due" },
              { description: m.completed ?? "Not yet", term: "Completed" },
              { description: m.days_overdue, term: "Days overdue" },
              { description: m.note, term: "Note" },
            ]}
          />
        )}
      </QueryState>
    </Page>
  );
}

export { MilestonePage };
