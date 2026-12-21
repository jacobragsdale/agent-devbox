"""The app's API and, in a release, its built frontend, from one process.

Routes, in the order FastAPI matches them:

1. `/healthz` for the platform's probes.
2. `/api/...`, the JSON API the frontend calls. Every API route is on `api` below, so it
   carries the `/api` prefix in development (through Vite's proxy) and in a release alike.
3. Any other `/api/...` path answers a JSON 404, never the app's HTML.
4. Files of the built frontend (`frontend/dist`), and `index.html` for every other path,
   so a deep link such as `/milestones/MS-1001` opens the app on that page.

The pilot is read-only: add GET routes only, and never write to disk or a database.
"""

from __future__ import annotations

import json
import os
from datetime import date
from pathlib import Path
from typing import Literal

from fastapi import APIRouter, FastAPI, HTTPException, Request
from fastapi.exceptions import RequestValidationError
from fastapi.responses import FileResponse, JSONResponse
from pydantic import BaseModel
from starlette.exceptions import HTTPException as StarletteHTTPException

from . import data

# The app's name and slug. The platform writes them into app.json when it makes the project, as JSON, so any
# characters in them are safe.
APP = json.loads((Path(__file__).with_name("app.json")).read_text(encoding="utf-8"))
APP_NAME: str = APP["name"]
APP_SLUG: str = APP["slug"]

# The built frontend. A release puts it at /app/frontend/dist, beside /app/backend, which is
# the same place relative to this file as in the project.
STATIC_DIR = Path(
    os.environ.get(
        "APP_STATIC_DIR", Path(__file__).resolve().parents[2] / "frontend" / "dist"
    )
).resolve()

Status = Literal["done", "on_track", "at_risk", "overdue"]


class MilestoneOut(BaseModel):
    id: str
    title: str
    project: str
    team: str
    owner: str
    due: date
    status: Status
    days_overdue: int


class MilestoneDetail(MilestoneOut):
    completed: date | None
    note: str


class OwnerCount(BaseModel):
    owner: str
    team: str
    overdue: int


class Summary(BaseModel):
    as_of: date
    synthetic: bool
    team: str | None
    total: int
    overdue: int
    at_risk: int
    done: int
    overdue_by_owner: list[OwnerCount]


def _out(m: data.Milestone) -> MilestoneOut:
    return MilestoneOut(
        id=m.id,
        title=m.title,
        project=m.project,
        team=m.team,
        owner=m.owner,
        due=m.due,
        status=m.status,
        days_overdue=m.days_overdue,
    )


def _check_team(team: str | None) -> str | None:
    if team is not None and team not in data.TEAMS:
        raise HTTPException(
            status_code=404, detail=f"There is no team called {team!r}."
        )
    return team


api = APIRouter(prefix="/api")


@api.get("/teams")
def list_teams() -> list[str]:
    return list(data.TEAMS)


@api.get("/summary")
def summary(team: str | None = None) -> Summary:
    rows = data.milestones(_check_team(team))
    counts: dict[tuple[str, str], int] = {}
    for m in rows:
        if m.status == "overdue":
            counts[(m.owner, m.team)] = counts.get((m.owner, m.team), 0) + 1
    by_owner = [
        OwnerCount(owner=owner, team=t, overdue=n)
        for (owner, t), n in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
    ]
    return Summary(
        as_of=data.AS_OF,
        synthetic=True,
        team=team,
        total=len(rows),
        overdue=sum(m.status == "overdue" for m in rows),
        at_risk=sum(m.status == "at_risk" for m in rows),
        done=sum(m.status == "done" for m in rows),
        overdue_by_owner=by_owner,
    )


@api.get("/milestones")
def list_milestones(
    team: str | None = None,
    status: Status | None = None,
) -> list[MilestoneOut]:
    return [_out(m) for m in data.milestones(_check_team(team), status)]


@api.get("/milestones/{milestone_id}")
def get_milestone(milestone_id: str) -> MilestoneDetail:
    m = data.find(milestone_id)
    if m is None:
        raise HTTPException(
            status_code=404, detail=f"There is no milestone {milestone_id}."
        )
    return MilestoneDetail(**_out(m).model_dump(), completed=m.completed, note=m.note)


app = FastAPI(
    title=APP_NAME,
    docs_url="/api/docs",
    openapi_url="/api/openapi.json",
    redoc_url=None,
)


def _problem(status: int, title: str, detail: str) -> JSONResponse:
    """An RFC 9457 problem, which the frontend's API client shows as it is."""
    return JSONResponse(
        {"type": "about:blank", "title": title, "status": status, "detail": detail},
        status_code=status,
        media_type="application/problem+json",
    )


@app.exception_handler(StarletteHTTPException)
async def http_problem(_request: Request, exc: StarletteHTTPException) -> JSONResponse:
    titles = {404: "Not found", 405: "Method not allowed"}
    return _problem(
        exc.status_code, titles.get(exc.status_code, "Request failed"), str(exc.detail)
    )


@app.exception_handler(RequestValidationError)
async def validation_problem(
    _request: Request, exc: RequestValidationError
) -> JSONResponse:
    return _problem(422, "Invalid request", "; ".join(e["msg"] for e in exc.errors()))


@app.get("/healthz", include_in_schema=False)
def healthz() -> dict[str, str]:
    return {"status": "ok", "app": APP_SLUG}


app.include_router(api)


@app.api_route(
    "/api/{rest:path}", methods=["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"]
)
def api_not_found(rest: str) -> JSONResponse:
    return _problem(404, "Not found", f"There is no API route /api/{rest}.")


@app.get("/{rest:path}", include_in_schema=False)
def frontend(rest: str) -> FileResponse:
    index = STATIC_DIR / "index.html"
    if not index.is_file():
        raise HTTPException(
            status_code=404,
            detail="The frontend is not built here. In the workspace, open the preview instead.",
        )
    if rest:
        candidate = (STATIC_DIR / rest).resolve()
        if candidate.is_relative_to(STATIC_DIR) and candidate.is_file():
            cache = (
                "public, max-age=31536000, immutable"
                if rest.startswith("assets/")
                else "no-cache"
            )
            return FileResponse(candidate, headers={"Cache-Control": cache})
        if rest.startswith("assets/"):
            raise HTTPException(status_code=404, detail=f"There is no file /{rest}.")
    return FileResponse(index, headers={"Cache-Control": "no-cache"})
