# Evals

A small model plays the builder's agent and uses the whole service, for a person who does not program. The question is not whether the model is clever but whether the commands, the skill and the starter are clear enough that it does not have to be.

```bash
evals/run.py --list                       # the scenarios
evals/run.py --jobs 3                     # all of them, side by side: about 6 minutes
evals/run.py --only undo --runs 5         # one, five times
evals/show.py <results>/<scenario>-1/chat-1.jsonl [--long]
```

It needs Docker, `bwrap`, a signed-in `claude`, and the development image as `adb-evals-app:1` (`ADB_EVALS_IMAGE` names another). A full round with Haiku costs about 0.30 USD. Results go to `~/.cache/agent-devbox-evals/<label>/`: each chat, each picture the browser took, and `results.json`.

## How it works

- **`lab.py`** runs the service on this machine: PostgreSQL, the real API and CLI, Traefik with the real sign-in, and one container per preview and release with the real preview runner. It stands in for the deployer and the cluster, which `scripts/apps-cluster-e2e.py` tests. Each parallel job has a lab of its own.
- **`run.py`** starts the agent in a sandbox that looks like a work computer: the skill, the `agent-devbox` command, a shell and nothing else. No Python, Node, Git or files of yours. It sees only the sign-in file of your Claude folder.
- **`scenarios.py`** holds the conversations. The person writes the way people do: short, vague, one wish at a time. They come back in a new chat, on another computer, change their mind, or ask for something the service must refuse.
- **`browse.mjs`** opens links as one of the people, in a real browser that can reach only the lab.

**Nothing is scored from what the agent says it did.** Facts come from the server and from the running page: was a version saved, did its checks pass, does the page show what was asked, can Carol open it before and after the owner confirms. What the agent says counts only where the words are the point, such as giving the right link or admitting that something cannot be done.

**Read the stumbles too.** Each result lists the steps that went wrong on the way, such as a command that answered with an error or a check that failed. A small model often works around a broken command and still passes: `restore` once refused every version that `history` printed, and the scenario passed because the agent undid the change by hand.

## Adding a scenario

Write a function with `@scenario` in `scenarios.py`. Its docstring's first line is its description. Use `s.work(agent, "...")` for a request that must end in a pushed, checked version, `s.look(...)` for what the page then shows, and `s.must("fact", condition)` for anything else. Test what the person would notice, not how the agent did it.

## Does the agent reach for the skill at all?

`evals/triggers.py` answers that in about a minute, without a service: each prompt opens a new chat, and the first step that decides ends it. Run it after any change to the skill's description. Several of its prompts are worded unlike anything in the description. Keep it that way, or it only shows that the description repeats the prompts.

With Haiku 5.5 on 27 December 2026, the skill loaded for 75 of 80 requests that need it and for none of 40 that do not. Before the description said that no data is needed and to load it first, a request such as "make me a list of our contracts" made the agent search the computer for contracts and then ask for them.
