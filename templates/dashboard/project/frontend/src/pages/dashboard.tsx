/* The dashboard: headline figures, a chart of overdue milestones by owner, and a searchable table of every milestone.
 * The team filter is in the address (`/?team=Operations`); the text search filters the rows already loaded.
 *
 * To add a column: add a <TableHead> in the header row and a <TableCell> in the row below, in the same position. */

import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  CellBar,
  Empty,
  EmptyDescription,
  EmptyHeader,
  EmptyTitle,
  Input,
  NativeSelect,
  NativeSelectOption,
  Page,
  QueryState,
  Skeleton,
  StatCard,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TextLink,
} from "@basis/ui";
import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { lazy, Suspense, useState } from "react";
import type { ReactElement } from "react";

import { milestonesQuery, summaryQuery, teamsQuery } from "../api/client.ts";
import type { Milestone, OwnerCount } from "../api/client.ts";
import { StatusBadge, statusLabels } from "./status.tsx";

const OverdueChart = lazy(async () => ({
  default: (await import("./overdue-chart.tsx")).OverdueChart,
}));

/** Whether a row matches the search text, in any of the columns the table shows. */
function matches(row: Milestone, text: string): boolean {
  const needle = text.trim().toLowerCase();
  if (needle === "") {
    return true;
  }
  return [row.id, row.title, row.project, row.team, row.owner, statusLabels[row.status]].some((value) =>
    value.toLowerCase().includes(needle),
  );
}

/** Most overdue first, then by due date. */
function byUrgency(a: Milestone, b: Milestone): number {
  return b.days_overdue - a.days_overdue || a.due.localeCompare(b.due);
}

function TeamFilter(): ReactElement {
  const { team } = useSearch({ from: "/" });
  const navigate = useNavigate({ from: "/" });
  const teams = useQuery(teamsQuery);
  return (
    <NativeSelect
      aria-label="Team"
      value={team ?? ""}
      onChange={(event) => {
        const value = event.target.value;
        navigate({ search: value === "" ? {} : { team: value } }).catch(reportError);
      }}
    >
      <NativeSelectOption value="">All teams</NativeSelectOption>
      {(teams.data ?? []).map((name) => (
        <NativeSelectOption key={name} value={name}>
          {name}
        </NativeSelectOption>
      ))}
    </NativeSelect>
  );
}

function OwnerChart({ rows }: { readonly rows: readonly OwnerCount[] }): ReactElement {
  if (rows.length === 0) {
    return (
      <Empty>
        <EmptyHeader>
          <EmptyTitle>Nothing is overdue</EmptyTitle>
          <EmptyDescription>Every milestone for this team is done or still on time.</EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  return (
    <div className="h-64">
      <Suspense fallback={<Skeleton className="h-full w-full" />}>
        <OverdueChart rows={rows} />
      </Suspense>
    </div>
  );
}

function MilestoneTable({ rows }: { readonly rows: readonly Milestone[] }): ReactElement {
  const [text, setText] = useState("");
  const shown = rows.filter((row) => matches(row, text)).toSorted(byUrgency);
  const longest = Math.max(1, ...rows.map((row) => row.days_overdue));
  return (
    <div className="flex flex-col gap-3">
      <Input
        aria-label="Search milestones"
        placeholder="Search by milestone, project, owner or status"
        type="search"
        value={text}
        onChange={(event) => {
          setText(event.target.value);
        }}
      />
      {shown.length === 0 ? (
        <Empty>
          <EmptyHeader>
            <EmptyTitle>No milestones match</EmptyTitle>
            <EmptyDescription>Clear the search or choose another team.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>ID</TableHead>
              <TableHead>Milestone</TableHead>
              <TableHead>Project</TableHead>
              <TableHead>Team</TableHead>
              <TableHead>Owner</TableHead>
              <TableHead>Due</TableHead>
              <TableHead>Status</TableHead>
              <TableHead variant="numeric">Days overdue</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {shown.map((row) => (
              <TableRow key={row.id}>
                <TableCell>
                  <TextLink render={<Link to="/milestones/$milestoneId" params={{ milestoneId: row.id }} />}>
                    {row.id}
                  </TextLink>
                </TableCell>
                <TableCell>{row.title}</TableCell>
                <TableCell>{row.project}</TableCell>
                <TableCell>{row.team}</TableCell>
                <TableCell>{row.owner}</TableCell>
                <TableCell>{row.due}</TableCell>
                <TableCell>
                  <StatusBadge status={row.status} />
                </TableCell>
                <TableCell variant="numeric">
                  <CellBar value={row.days_overdue} max={longest} rising="loss">
                    {row.days_overdue}
                  </CellBar>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
      <p className="text-muted-foreground text-sm">
        {shown.length === rows.length
          ? `${String(rows.length)} milestones`
          : `${String(shown.length)} of ${String(rows.length)} milestones`}
      </p>
    </div>
  );
}

function DashboardPage(): ReactElement {
  const { team } = useSearch({ from: "/" });
  const summary = useQuery(summaryQuery(team));
  const milestones = useQuery(milestonesQuery(team));
  const figures = summary.data;
  return (
    <Page
      title="Overdue milestones"
      description={`Project milestones by owner${team === undefined ? "" : ` in ${team}`}. Synthetic data, as of ${figures?.as_of ?? "…"}.`}
      actions={<TeamFilter />}
    >
      <div className="flex flex-col gap-4">
        <div className="grid grid-cols-2 gap-4 lg:grid-cols-4">
          <StatCard label="Milestones" value={figures?.total} loading={summary.isPending} />
          <StatCard label="Overdue" value={figures?.overdue} loading={summary.isPending} />
          <StatCard label="At risk" value={figures?.at_risk} loading={summary.isPending} />
          <StatCard label="Done" value={figures?.done} loading={summary.isPending} />
        </div>
        <Card>
          <CardHeader>
            <CardTitle>Overdue by owner</CardTitle>
            <CardDescription>How many milestones each owner has past their due date.</CardDescription>
          </CardHeader>
          <CardContent>
            <QueryState query={summary} isEmpty={() => false}>
              {(data) => <OwnerChart rows={data.overdue_by_owner} />}
            </QueryState>
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>All milestones</CardTitle>
            <CardDescription>Open a milestone for its details.</CardDescription>
          </CardHeader>
          <CardContent>
            <QueryState query={milestones} emptyTitle="No milestones for this team">
              {(rows) => <MilestoneTable rows={rows} />}
            </QueryState>
          </CardContent>
        </Card>
      </div>
    </Page>
  );
}

export { DashboardPage };
