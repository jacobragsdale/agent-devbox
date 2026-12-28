---
name: agent-devbox
description: Make, change, share, publish and roll back small internal web apps (dashboards, trackers, lookups) with the agent-devbox command line, for people who may never have programmed. Use when the user says "make a tool that...", "change my app", "continue the app I made", "what state is my app in", "share it", "send it to someone to review", "publish it", "make it live", "who can see this", "remove someone's access", "roll back" or "undo the release".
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

1. **You never confirm anything.** Sharing, publishing and rolling back wait until a person confirms in their own browser. Give them the link and say you cannot do it for them. Do not open the link, and do not say it is done until `agent-devbox status` says so.
2. **Say only what you saw.** After a push, look at the picture before you say it works. A failed check means it is not done.
3. **Only made-up data.** No real names, client data, passwords or keys in an app, even if the user offers them.
4. **Say no plainly.** These apps show, filter and calculate. They cannot save what people type, take uploads, send email, run on a schedule or connect to other systems. Say so before you build, and offer the nearest thing that works.
5. **Use plain words.** No commits, builds or components. Ask one question at a time, and only when you cannot decide it yourself.
6. Do not get around a sign-in, a proxy, or a program that is blocked. If a command fails and its hint does not help, run `agent-devbox doctor` and show the user what it says.

<!-- PORT: if the command is missing, it comes from the internal Agent Plugins channel (https://marketplace.contoso.internal). -->
If the `agent-devbox` command is missing, ask the user to install it from the Agent Plugins page.
