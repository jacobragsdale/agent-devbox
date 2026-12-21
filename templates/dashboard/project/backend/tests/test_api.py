"""API tests. Run them with `check`, or `cd backend && .venv/bin/python -m pytest`."""

from __future__ import annotations

from fastapi.testclient import TestClient

from app import data
from app.main import app

client = TestClient(app)


def test_healthz() -> None:
    response = client.get("/healthz")
    assert response.status_code == 200
    assert response.json()["status"] == "ok"


def test_data_is_deterministic_and_synthetic() -> None:
    first = data.build_milestones()
    data.build_milestones.cache_clear()
    assert data.build_milestones() == first
    assert len(first) > 20
    body = client.get("/api/summary").json()
    assert body["synthetic"] is True
    assert body["as_of"] == data.AS_OF.isoformat()


def test_summary_counts_match_the_list() -> None:
    summary = client.get("/api/summary", params={"team": "Operations"}).json()
    rows = client.get("/api/milestones", params={"team": "Operations"}).json()
    assert summary["total"] == len(rows)
    assert summary["overdue"] == sum(r["status"] == "overdue" for r in rows)
    assert sum(o["overdue"] for o in summary["overdue_by_owner"]) == summary["overdue"]
    assert all(r["team"] == "Operations" for r in rows)


def test_overdue_rows_say_how_late_they_are() -> None:
    rows = client.get("/api/milestones", params={"status": "overdue"}).json()
    assert rows
    assert all(r["days_overdue"] > 0 for r in rows)


def test_detail_and_missing_milestone() -> None:
    first = data.build_milestones()[0]
    detail = client.get(f"/api/milestones/{first.id}")
    assert detail.status_code == 200
    assert detail.json()["note"].startswith("Synthetic")
    missing = client.get("/api/milestones/MS-0")
    assert missing.status_code == 404
    assert missing.headers["content-type"].startswith("application/problem+json")


def test_unknown_team_is_a_404() -> None:
    assert client.get("/api/summary", params={"team": "Nobody"}).status_code == 404


def test_unknown_api_path_is_json_not_html() -> None:
    response = client.get("/api/does-not-exist")
    assert response.status_code == 404
    assert response.json()["title"] == "Not found"


def test_the_api_is_read_only() -> None:
    assert client.post("/api/milestones", json={}).status_code in {404, 405}
