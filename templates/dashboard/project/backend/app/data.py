"""Synthetic milestone data, generated in code.

Every value here is made up. The generator is seeded, so the same rows come back on every
start, in every workspace and in every release. There are no dataset files and nothing is
ever written: the app is a read-only pilot.

To change the example, change the lists below or `build_milestones`. Keep it deterministic
(no `datetime.now()`, no unseeded `random`) so that tests and screenshots stay stable.
"""

from __future__ import annotations

import random
from dataclasses import dataclass
from datetime import date, timedelta
from functools import cache

#: The day the synthetic data describes. Fixed, so "overdue" never drifts with the clock.
AS_OF = date(2026, 11, 30)

#: Seed for the generator. Change it to get a different, still repeatable, data set.
SEED = 20261130

TEAMS = ("Client Apps", "Data Platform", "Operations", "Risk Tech", "Infrastructure")

# Synthetic owners: first name and initial only, two per team.
OWNERS = {
    "Client Apps": ("Avery K.", "Jordan P."),
    "Data Platform": ("Riley M.", "Sam T."),
    "Operations": ("Casey L.", "Morgan D."),
    "Risk Tech": ("Taylor B.", "Quinn R."),
    "Infrastructure": ("Drew H.", "Jamie S."),
}

PROJECTS = (
    "Ledger read path",
    "Reference data refresh",
    "Settlement reports",
    "Desk tooling",
    "Batch scheduler move",
    "Access review",
)

TASKS = (
    "Draft design",
    "Sign-off from owners",
    "Build first slice",
    "Test with sample data",
    "Dry run",
    "Cut over",
    "Retire old job",
    "Write runbook",
)

STATUSES = ("done", "on_track", "at_risk", "overdue")


@dataclass(frozen=True)
class Milestone:
    id: str
    title: str
    project: str
    team: str
    owner: str
    due: date
    status: str
    completed: date | None
    note: str

    @property
    def days_overdue(self) -> int:
        """Days past due on `AS_OF`, 0 when not overdue."""
        if self.status != "overdue":
            return 0
        return (AS_OF - self.due).days


def _status(rng: random.Random, due: date) -> tuple[str, date | None]:
    if due < AS_OF:
        # Most past-due milestones were finished; the rest are overdue.
        if rng.random() < 0.6:
            return "done", due - timedelta(days=rng.randint(0, 5))
        return "overdue", None
    return ("at_risk" if rng.random() < 0.25 else "on_track"), None


@cache
def build_milestones() -> tuple[Milestone, ...]:
    """All synthetic milestones, oldest due date first."""
    rng = random.Random(SEED)
    rows: list[Milestone] = []
    number = 1000
    for project in PROJECTS:
        for team in TEAMS:
            if rng.random() < 0.35:
                continue
            for task in rng.sample(TASKS, k=rng.randint(2, 5)):
                number += 1
                due = AS_OF + timedelta(days=rng.randint(-60, 45))
                status, completed = _status(rng, due)
                rows.append(
                    Milestone(
                        id=f"MS-{number}",
                        title=task,
                        project=project,
                        team=team,
                        owner=rng.choice(OWNERS[team]),
                        due=due,
                        status=status,
                        completed=completed,
                        note=f"Synthetic milestone for the {project.lower()} project.",
                    )
                )
    rows.sort(key=lambda m: (m.due, m.id))
    return tuple(rows)


def milestones(team: str | None = None, status: str | None = None) -> list[Milestone]:
    """Milestones, filtered by team and status when given."""
    return [
        m
        for m in build_milestones()
        if (team is None or m.team == team) and (status is None or m.status == status)
    ]


def find(milestone_id: str) -> Milestone | None:
    return next((m for m in build_milestones() if m.id == milestone_id), None)
