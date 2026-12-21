/* The app's pages. Each route's `staticData` gives AppShell its sidebar entry and breadcrumb: `title` and `icon`. A
 * route with a path parameter, such as the milestone page, keeps its breadcrumb but stays out of the sidebar.
 *
 * To add a page: write it in src/pages/, add a route here with `getParentRoute: () => rootRoute`, and add it to
 * `routeTree` at the bottom. */

import { AppShell, Badge, LayoutDashboardIcon } from "@basis/ui";
import { createRootRoute, createRoute } from "@tanstack/react-router";
import { z } from "zod";

import { appName } from "./app-info.ts";
import { DashboardPage } from "./pages/dashboard.tsx";
import { MilestonePage } from "./pages/milestone.tsx";

const rootRoute = createRootRoute({
  component: () => (
    <AppShell appName={appName} header={<Badge variant="warning">Synthetic data</Badge>} />
  ),
});

/** The dashboard's filters live in the address, so a link or a screenshot of `/?team=Operations` shows that team. */
const dashboardSearch = z.object({ team: z.string().optional() });

const dashboardRoute = createRoute({
  component: DashboardPage,
  getParentRoute: () => rootRoute,
  path: "/",
  staticData: { icon: LayoutDashboardIcon, title: "Overdue milestones" },
  validateSearch: dashboardSearch,
});

const milestoneRoute = createRoute({
  component: MilestonePage,
  getParentRoute: () => rootRoute,
  path: "/milestones/$milestoneId",
  staticData: { title: "Milestone" },
});

const routeTree = rootRoute.addChildren([dashboardRoute, milestoneRoute]);

export { routeTree };
