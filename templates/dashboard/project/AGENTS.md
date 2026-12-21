# Working on {{app_name}}

You are changing this app for its owner, who is not a programmer. They describe what they want; you make it, show it,
and save it. Say what you changed in plain words, and show a screenshot when the page changed.

The app is an internal, read-only dashboard: React with Basis UI in `frontend/`, FastAPI in `backend/`, one container
per release. Its purpose is in `PROJECT.md`.

## Where things are

| What | Where |
| --- | --- |
| Pages | `frontend/src/pages/` (`dashboard.tsx`, `milestone.tsx`) |
| Routes and the sidebar | `frontend/src/routes.tsx` |
| Calls to the backend, with their types | `frontend/src/api/client.ts` |
| Page tests | `frontend/src/dashboard.test.tsx` |
| API routes | `backend/app/main.py` (every route is on `api`, so it starts with `/api`) |
| The data | `backend/app/data.py` (synthetic, generated in code) |
| API tests | `backend/tests/test_api.py` |
| Preview and check commands | `devbox.toml` |
| The app's name | `frontend/src/app.json`, `backend/app/app.json` |
| The project brief | `PROJECT.md` |

Basis UI's own guide is `frontend/node_modules/@basis/ui/README.md`. Use only components it exports: check with a
search of `frontend/node_modules/@basis/ui/dist/index.d.mts` before you use a name. Its README describes a few
components this version does not have (`DataTable`, `FilterBar`, `Sparkline`).

## How to work

1. Read `PROJECT.md` first, then the files you will change.
2. Make the change with the devbox tools (read, edit, write). Never run a shell command that edits files.
3. Start the preview once (`preview start`), and take a screenshot of the page you changed (`screenshot`, such as
   `/` or `/?team=Operations`). The preview reloads by itself after each edit.
4. Run `check`. It first confirms the dependency files are unchanged, then runs the same steps as the release build:
   install, type check, frontend tests, frontend build, backend tests. Fix what fails before you go on.
5. `save` with a short message saying what changed, in the owner's words. Nothing is kept until it is saved.
6. Update `PROJECT.md` when a decision, a limitation or the unfinished work changes, and save it with the change.

### Common changes

- **A column in the table:** in `frontend/src/pages/dashboard.tsx`, add a `<TableHead>` to the header row and a
  `<TableCell>` in the same position in the row below. If the value is new, add it to the backend model
  (`MilestoneOut` in `backend/app/main.py`) and to `milestoneSchema` in `frontend/src/api/client.ts`.
- **An API route:** add a `@api.get("/...")` function in `backend/app/main.py` that returns a Pydantic model, a test
  in `backend/tests/test_api.py`, then a schema and a query function in `frontend/src/api/client.ts`.
- **A page:** write it in `frontend/src/pages/` as a `Page` (see `milestone.tsx`), add a route in
  `frontend/src/routes.tsx` with a `title` and an `icon` in `staticData`, and add it to `routeTree`. It appears in the
  sidebar by itself.
- **A filter:** keep it in the address, as the team filter is (`validateSearch` in `routes.tsx`), so a link or a
  screenshot shows the same view.
- **Loading, empty and error states:** wrap what a query shows in `QueryState`, as the dashboard does. Use `Empty` for
  "nothing matches".

## Rules

- **Dependencies are fixed.** Never run `pnpm add`, `pnpm install <package>`, `npm install`, `uv add`, `uv pip` or
  `pip install`, and never edit `frontend/package.json`, `frontend/pnpm-lock.yaml`, `frontend/pnpm-workspace.yaml`,
  `backend/pyproject.toml` or `backend/uv.lock`: `check` and `save` refuse a change to them, and the workspace has no
  internet. If something seems to need a new package, first explain to the owner what the app can already do with
  what it has (Basis UI's components and charts, React, TanStack Query and Router, zod, FastAPI and Python's standard
  library). If that is not enough, tell them a template upgrade has to be requested from the platform team.
- **Read-only pilot.** No forms that save, no uploads, no file writes, no database, no background jobs, and no POST,
  PUT, PATCH or DELETE routes. Never pretend to save by writing to a local file or to the browser's storage: tell the
  owner the pilot cannot keep data.
- **Synthetic data only.** All data comes from `backend/app/data.py`, generated in code and labelled synthetic. Never
  paste real names, client data, figures or exports into the project, even if the owner offers them.
- **No credentials.** Never add passwords, tokens, keys or connection strings, and no sign-in code: the platform signs
  viewers in before they reach the app. The app calls no other service and the release has no network.
- **Keep the tests passing.** When you change what a page shows, change its test in the same step.
- **Never edit** `.github/`, the platform's files, or anything under `node_modules/` or `.venv/`.
