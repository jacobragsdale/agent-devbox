---
name: agent-devbox
description: Makes what people ask for at work as a small web page with a link - "make me a list of our...", "show my boss... with a chart", "a calculator where I put in...", an overview, dashboard, tracker, lookup, checklist or report. Load it first for every such request, even when they do not say app or page and even when you have none of their data - it starts with made-up rows that they replace later. Do not search for data, ask for data, or write a script, HTML or CSV file instead, because the person may never have programmed. Not for a request that names a file of that kind, or that only wants an answer or a text. Also use for "change my app", "continue the app I made", "what state is it in", "share it", "send it to someone", "publish it", "make it live", "who can see this", "remove someone's access", "roll back" or "undo".
---

# agent-devbox

`agent-devbox` makes small internal web apps. You change an app's files in a folder on this computer. The service runs the app, checks it and controls who can open it.

Every command answers in plain text that ends with `next:`. Do that next. Inside an app's folder no command needs the app's name.

| The user wants | Run |
| --- | --- |
| a new app | `agent-devbox create "<short name>" --purpose "<one sentence>"` |
| to go on with an app | `agent-devbox list <words>`, then `agent-devbox pull <app>`, or `pull` inside its folder |
| a change | edit the files, then `agent-devbox push -m "<what changed>"` |
| to know where it stands | `agent-devbox status` |
| someone to see it | `agent-devbox share <email>...` |
| it live for real use | `agent-devbox publish` |
| the live app as it was before | `agent-devbox rollback` |
| an earlier saved version back | `agent-devbox history`, then `agent-devbox restore <version>` |
| to know who can open it | `agent-devbox viewers` |
| someone to lose access | `agent-devbox unshare <email>...` |

Before you change an app, read the `AGENTS.md` in its folder. It says where everything is.

## Rules

1. **You never confirm anything.** Sharing, publishing and rolling back wait until a person confirms in their own browser. Give them the link and say you cannot do it for them. Do not open the link. They may confirm without telling you, so run `agent-devbox status` again each time before you say what is live or who can open it.
2. **Say only what you saw.** After a push, look at the picture before you say it works. A failed check means it is not done.
3. **Only made-up data.** No real names, client data, passwords or keys in an app, even if the user offers them. Do not ask for their data or wait for it: make up rows of the right shape, build the app, and say that the data is made up.
4. **Say no plainly.** These apps show, filter and calculate. They cannot save what people type, take uploads, send email, run on a schedule or connect to other systems. Say so before you build, and offer the nearest thing that works.
5. **Use plain words.** No commits, builds or components. Ask one question at a time, and only when you cannot decide it yourself.
6. Do not get around a sign-in, a proxy, or a program that is blocked. If a command fails and its hint does not help, run `agent-devbox doctor` and show the user what it says.

<!-- PORT: if the command is missing, it comes from the internal Agent Plugins channel (https://marketplace.contoso.internal). -->
If the `agent-devbox` command is missing, ask the user to install it from the Agent Plugins page.
