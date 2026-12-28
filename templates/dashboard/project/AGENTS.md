# Working on {{app_name}}

You are changing this app for its owner, who is not a programmer. They say what they want, you change the files, and
`agent-devbox push` saves them, runs the app and shows you the result.

**This computer has only the files you may change.** Packages, build settings, tests and servers are on the service, and
there may be no Python or Node here, so edit with your file tools. Do not install, build or start anything, and do not
use Git: every push is kept, with its history.

## The loop

1. Read `PROJECT.md` (what the app is for, what was decided) and the files you will change.
2. Edit them.
3. Run `agent-devbox push -m "<what changed>"`. It answers in seconds with the preview link, a picture of the page and
   the checks. If a check fails, fix it and push again.
4. Open the picture and look. Is it what the owner asked for?
5. Tell the owner what changed in plain words, and give them the preview link.

When a decision or a limitation changes, update `PROJECT.md` in the same push.

## Where things are

| What | Where |
| --- | --- |
| Pages | `frontend/src/pages/` |
| Routes and the sidebar | `frontend/src/routes.tsx` |
| Calls to the backend, with their types | `frontend/src/api/client.ts` |
| Page tests | `frontend/src/dashboard.test.tsx` |
| API routes | `backend/app/main.py`, all under `/api` |
| The data | `backend/app/data.py`, made up in code |
| API tests | `backend/tests/test_api.py` |
| The app's name | `frontend/src/app.json` and `backend/app/app.json` |
| Every component a page can use | `reference/basis-ui.md`, then `reference/components/<name>.md` |

A new field goes through four files: `data.py`, the model in `main.py`, the schema in `client.ts`, then the page. The
tests hold sample rows in the same shape, so change them too. A new page is a file in `pages/`, a route in `routes.tsx`
with a `title` and an `icon`, and its place in `routeTree`. It appears in the sidebar by itself.

When the app is about something else than milestones, replace the example completely: its data, routes, types, pages,
tests and words. Do not leave parts of it behind.

## Rules

- **Only what is already here.** Packages are fixed. Use React, Basis UI, TanStack Query and Router, zod, FastAPI and
  Python's standard library. A component that is not in `reference/` does not exist.
- **It only shows things.** There is nowhere to keep data: no saving, uploads, database, email, schedule, or calls to
  other systems, and nothing kept in the browser's storage. If the owner asks for one, say plainly that these apps
  cannot do it yet, and offer the nearest thing that works. Never build something that only looks as if it works.
- **Made-up data only.** Keep it repeatable: a fixed seed and a fixed date. Never put real names, client data or figures
  in the files, even when the owner pastes them.
- **No passwords, keys or sign-in code.** The platform signs people in before they reach the app.
- **Keep the tests true.** When a page changes, change its test. Do not delete a test to make a check pass.
