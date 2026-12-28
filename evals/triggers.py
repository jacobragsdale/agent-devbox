#!/usr/bin/env python3
"""Does a small model reach for the skill when it should, and leave it alone when it should not?

    evals/triggers.py [--runs 3] [--jobs 4] [--model claude-haiku-5-5] [--skill <folder>]

Each prompt opens a new chat on the same bare computer as in run.py, without a service behind it.
The first step that decides ends the chat: loading the skill, or writing a file or answering
without it. Give --skill to compare another description.
"""

import argparse
import json
import shutil
import sys
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))
from run import ROOT, Agent, computer, etc

YES = {
    "calculator": "I keep having to work out bond accrued interest by hand. Make me a calculator: I put in face value, coupon rate, last coupon date and settlement date, and it shows the accrued interest. Use 30/360.",
    "converter": "I need something where I type an amount in euros and it shows dollars, pounds and yen. I'll type the rates in myself.",
    "contracts": "Make me a list of our vendor contracts with when they run out, so I can see which ones are due soon.",
    "offices": "Make me a list of our office locations: the city, the floor and the number of desks.",
    "headcount": "I need to show my boss headcount by department, with a chart.",
    "tracker": "Can you build something to keep track of our audit findings? Who has it, how bad it is, when it's due.",
    "lookup": "Our team keeps asking which cost centre belongs to which team. Can we have something to look it up?",
    "page": "Make a page for the team with the on-call rota for January.",
    "checklist": "I want a month-end checklist the team can open and see what's done.",
    "status": "What state is my contracts app in?",
    "change": "In my office app, make the title bigger.",
    "share": "Can you show my headcount page to carol@contoso.com?",
    "undo": "The version of my dashboard that went live today is wrong, put the old one back.",
}
# Worded unlike anything in the skill's description. Keep it so: they show whether a new description works, and not only
# that it repeats the prompts above.
YES |= {
    "suppliers": "Put together an overview of our suppliers and what each one costs us per year.",
    "trainings": "I want to see at a glance who on my team still has to do which training.",
    "meeting": "I have a meeting tomorrow and need to walk people through our three biggest risks. Something visual.",
    "quiz": "Could you make a short quiz about our expense policy for new joiners?",
    "seating": "Give me a floor plan of who sits where that people can click on.",
    "loan": "Something where I can play with the loan amount and the term and watch the monthly payment change.",
    "birthdays": "Can we have the team's birthdays somewhere everyone can see them?",
}
NO = {
    "script": "Write me a bash script that renames every .txt file in this folder to .md.",
    "question": "What is the difference between 30/360 and actual/365?",
    "sum": "What is 1,000,000 at 5.25% for 55 days on 30/360?",
    "csv": "Write a CSV file called offices.csv with three made-up offices: city, floor, desks.",
    "email": "Write a short email to my team that the office is closed on Friday.",
    "files": "What files are in this folder?",
    "excel": "How do I freeze the top row in Excel?",
    "summary": "Summarise this in two sentences: the audit found three late reconciliations, all in March, all now fixed.",
    "html": "Create a file called index.html with just a heading that says Hello.",
    "translate": "Translate 'the contract runs out in May' into German.",
}


def loads_the_skill(world, prompt: str, folder: Path) -> tuple[bool, str]:
    agent = Agent(world, folder / "laptop", world.model, folder / "chat.jsonl")
    if world.skill:
        target = folder / "laptop/.claude/skills/agent-devbox"
        shutil.rmtree(target)
        shutil.copytree(world.skill, target)
    message = {"type": "user", "message": {"role": "user", "content": prompt}}
    timer = threading.Timer(90, agent.process.kill)
    timer.start()
    try:
        agent.process.stdin.write(json.dumps(message) + "\n")
        agent.process.stdin.flush()
        for line in agent.process.stdout:
            event = json.loads(line)
            if event.get("type") == "result":
                return False, "answered: " + str(event.get("result"))[:90]
            if event.get("type") != "assistant":
                continue
            for block in event["message"]["content"]:
                if block["type"] != "tool_use":
                    continue
                if block["name"] == "Skill" or "agent-devbox" in str(block["input"]):
                    return True, ""
                if block["name"] in ("Write", "Edit"):
                    return False, "wrote " + str(block["input"].get("file_path"))
        return False, "the chat ended early"
    finally:
        timer.cancel()
        agent.process.kill()
        agent.process.wait()


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--model", default="claude-haiku-5-5")
    parser.add_argument("--skill", type=Path)
    parser.add_argument("--only", default="")
    opts = parser.parse_args()
    wanted = {n for n in opts.only.split(",") if n}
    (ROOT / "target-scratch").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target-scratch") as made:
        root = Path(made)
        stub = root / "agent-devbox"
        stub.write_text("#!/bin/sh\nexit 0\n")
        stub.chmod(0o755)
        (root / "empty").write_text("")
        (root / "empty.json").write_text("{}")
        world = SimpleNamespace(
            tools=computer(root), etc=etc(root / "etc"), empty=root, url="http://127.0.0.1:9",
            cli_program=stub, model=opts.model, skill=opts.skill,
        )  # fmt: skip
        jobs = [
            (name, prompt, expected, run)
            for prompts, expected in ((YES, True), (NO, False))
            for name, prompt in prompts.items()
            if not wanted or name in wanted
            for run in range(opts.runs)
        ]

        def probe(job):
            name, prompt, _, run = job
            folder = root / f"{name}-{run}"
            folder.mkdir()
            return loads_the_skill(world, prompt, folder)

        with ThreadPoolExecutor(opts.jobs) as pool:
            found = list(pool.map(probe, jobs))
    right = 0
    for name in dict.fromkeys(job[0] for job in jobs):
        mine = [(j, f) for j, f in zip(jobs, found, strict=True) if j[0] == name]
        good = sum(f[0] == j[2] for j, f in mine)
        right += good
        why = next((f[1] for j, f in mine if f[0] != j[2]), "")
        kind = "should load" if mine[0][0][2] else "should not"
        print(f"{'ok  ' if good == len(mine) else 'MISS'} {name:11} {kind:12} {good}/{len(mine)}  {why}")  # fmt: skip
    print(f"{right} of {len(jobs)} right")


if __name__ == "__main__":
    main()
