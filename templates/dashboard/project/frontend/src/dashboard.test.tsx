/* Page tests, run by `agent-devbox push` in a Node DOM (happy-dom). mockApi answers /api with the handlers below, so
 * these tests need no backend. Keep the sample rows in the shape backend/app/main.py returns, and in the order the page
 * should show them: the handlers do not sort or filter.
 *
 * getByText fails when a word is on the page twice, as a status is in a filter and in a row. Then look for something
 * only the row has, such as its ID, or use getAllByText. */

import { mockApi, renderApp, screen, userEvent } from "@basis/ui/testing";
import { http, HttpResponse } from "msw";
import { afterAll, afterEach, expect, test } from "vite-plus/test";

import type { Milestone, Summary } from "./api/client.ts";
import { routeTree } from "./routes.tsx";

const rows: Milestone[] = [
  {
    days_overdue: 12,
    due: "2026-11-18",
    id: "MS-1001",
    owner: "Casey L.",
    project: "Settlement reports",
    status: "overdue",
    team: "Operations",
    title: "Write runbook",
  },
  {
    days_overdue: 0,
    due: "2026-12-10",
    id: "MS-1002",
    owner: "Morgan D.",
    project: "Desk tooling",
    status: "on_track",
    team: "Operations",
    title: "Dry run",
  },
];

const summary: Summary = {
  as_of: "2026-11-30",
  at_risk: 0,
  done: 0,
  overdue: 1,
  overdue_by_owner: [{ overdue: 1, owner: "Casey L.", team: "Operations" }],
  synthetic: true,
  team: null,
  total: 2,
};

const api = await mockApi(
  http.get("/api/teams", () => HttpResponse.json(["Operations"])),
  http.get("/api/summary", () => HttpResponse.json(summary)),
  http.get("/api/milestones", () => HttpResponse.json(rows)),
  http.get("/api/milestones/:id", ({ params }) => {
    const row = rows.find((r) => r.id === params["id"]);
    return row === undefined
      ? HttpResponse.json({ status: 404, title: "Not found", type: "about:blank" }, { status: 404 })
      : HttpResponse.json({ ...row, completed: null, note: "Synthetic milestone for a test." });
  }),
);

afterEach(() => {
  api.reset();
});
afterAll(async () => {
  await api.close();
});

test("the dashboard lists milestones, most overdue first, and searches them", async () => {
  renderApp(routeTree, "/");
  expect(await screen.findByRole("link", { name: "MS-1001" })).toBeTruthy();
  expect(screen.getByRole("link", { name: "MS-1002" })).toBeTruthy();
  expect(screen.getByText("2 milestones")).toBeTruthy();

  await userEvent.type(screen.getByRole("searchbox", { name: "Search milestones" }), "runbook");
  expect(await screen.findByText("1 of 2 milestones")).toBeTruthy();
  expect(screen.queryByRole("link", { name: "MS-1002" })).toBeNull();
});

test("a milestone opens on its own page", async () => {
  renderApp(routeTree, "/milestones/MS-1001");
  expect(await screen.findByText("Synthetic milestone for a test.")).toBeTruthy();
  expect(screen.getByRole("heading", { name: "Write runbook" })).toBeTruthy();
});
