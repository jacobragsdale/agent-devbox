#!/usr/bin/env python3
"""Prints a chat of an eval run as a person would read it: evals/show.py <chat.jsonl> [--long]"""

import json
import sys
from pathlib import Path

limit = 4000 if "--long" in sys.argv else 700


def cut(text: str) -> str:
    return (
        text if len(text) <= limit else f"{text[:limit]} ... ({len(text)} characters)"
    )


for line in Path(sys.argv[1]).read_text().splitlines():
    event = json.loads(line)
    if "said" in event:
        print(f"\n=== PERSON: {event['said']}")
    elif event.get("type") in {"assistant", "user"}:
        content = event["message"]["content"]
        for block in content if isinstance(content, list) else []:
            if block["type"] == "text" and event["type"] == "assistant":
                print(f"\n--- AGENT: {cut(block['text'])}")
            elif block["type"] == "tool_use":
                shown = block["input"].get("command") or json.dumps(block["input"])
                print(f"\n[{block['name']}] {cut(shown)}")
            elif block["type"] == "tool_result":
                result = block["content"]
                if isinstance(result, list):
                    result = "\n".join(b.get("text", f"<{b['type']}>") for b in result)
                print(f"    -> {cut(str(result))}".replace("\n", "\n       "))
