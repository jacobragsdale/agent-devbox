# {{app_name}}

## Purpose

{{app_purpose}}

## Decisions

- Started from the platform's dashboard template: React and Basis UI in `frontend/`, FastAPI in `backend/`.
- The data is synthetic, generated in `backend/app/data.py`. It is not real and is labelled so on every page.
- The app only reads. It has no forms that save, no uploads and no database.

## Limitations

- Every number on screen comes from the synthetic generator, as of a fixed date (30 November 2026).

## Unfinished work

- The pages still show the template's example (overdue project milestones). Replace them with this app's own.
