/* The typed client for the app's own API (backend/app/main.py). Each response is checked against a zod schema that
 * mirrors the backend's Pydantic model, so a mismatch shows as an error on the page instead of a wrong number.
 *
 * To add an API call: add the route in backend/app/main.py under `api`, add its schema and a query function here,
 * then use it in a page with `useQuery(...)`. `apiFetch` adds the `/api` prefix and the platform's sign-in. */

import { apiFetch } from "@basis/ui";
import { queryOptions } from "@tanstack/react-query";
import { z } from "zod";

const statusSchema = z.enum(["done", "on_track", "at_risk", "overdue"]);
type MilestoneStatus = z.infer<typeof statusSchema>;

const milestoneSchema = z.object({
  id: z.string(),
  title: z.string(),
  project: z.string(),
  team: z.string(),
  owner: z.string(),
  due: z.string(),
  status: statusSchema,
  days_overdue: z.number().int(),
});
type Milestone = z.infer<typeof milestoneSchema>;

const milestoneDetailSchema = milestoneSchema.extend({
  completed: z.string().nullable(),
  note: z.string(),
});
type MilestoneDetail = z.infer<typeof milestoneDetailSchema>;

const ownerCountSchema = z.object({ owner: z.string(), team: z.string(), overdue: z.number().int() });
type OwnerCount = z.infer<typeof ownerCountSchema>;

const summarySchema = z.object({
  as_of: z.string(),
  synthetic: z.boolean(),
  team: z.string().nullable(),
  total: z.number().int(),
  overdue: z.number().int(),
  at_risk: z.number().int(),
  done: z.number().int(),
  overdue_by_owner: z.array(ownerCountSchema),
});
type Summary = z.infer<typeof summarySchema>;

/** `?team=...` when a team is chosen, nothing otherwise. */
function teamQuery(team: string | undefined): string {
  return team === undefined ? "" : `?${new URLSearchParams({ team }).toString()}`;
}

async function get<T>(url: string, schema: z.ZodType<T>): Promise<T> {
  const response = await apiFetch<{ data: T }>(url, { schema });
  return response.data;
}

const teamsQuery = queryOptions({
  queryFn: async () => get("/teams", z.array(z.string())),
  queryKey: ["teams"],
  staleTime: Infinity,
});

function summaryQuery(team: string | undefined) {
  return queryOptions({
    queryFn: async () => get(`/summary${teamQuery(team)}`, summarySchema),
    queryKey: ["summary", team ?? "all"],
  });
}

function milestonesQuery(team: string | undefined) {
  return queryOptions({
    queryFn: async () => get(`/milestones${teamQuery(team)}`, z.array(milestoneSchema)),
    queryKey: ["milestones", team ?? "all"],
  });
}

function milestoneQuery(id: string) {
  return queryOptions({
    queryFn: async () => get(`/milestones/${encodeURIComponent(id)}`, milestoneDetailSchema),
    queryKey: ["milestone", id],
  });
}

export { milestoneQuery, milestonesQuery, summaryQuery, teamsQuery };
export type { Milestone, MilestoneDetail, MilestoneStatus, OwnerCount, Summary };
