---
title: Skill library
description: amoeba-skills: a company skill library with review, per-role access and pinned approval.
---

# Skill library

Amoeba hosts your company's AI skills in one Git repository, so everyone's agents use the same reviewed skills, and each person sees only the skills granted to their role.

## Why it is safe

- **Reviewed before anyone uses it.** Staff propose a skill or a change; an admin publishes it from the console. Publishing is never possible from an AI client.
- **Granted per role.** A published skill is invisible until an admin grants it to roles in the app's access catalog.
- **Pinned on approval.** Approval records the skill's content. An edit, even straight in Git, hides the skill from agents until it is approved again.
- **Imports are pinned too.** Skills imported from another Git repo are copied at the commit you previewed, and a sync only fetches: changes wait for an admin.
- **Counted as private data.** Reading a skill marks the session for the flow guard, so an agent that also read untrusted content cannot send it out.
- **Warnings for risky instructions.** Review flags skills that tell an agent to write and run code, pipe a download to a shell, decode hidden code, write to system locations or hide what it does; publishing one needs an explicit acknowledgement. See [Malicious AI skills and what stops them](malicious-agent-skills.md).

Agents load granted skills through `/mcp/hub` like any other tool. The nightly [end-to-end test](testing.md) checks each point above on a real server.

## Skills service

The skills service (`amoeba-skills`, in `services/amoeba-skills/`) keeps the company's AI skills (`SKILL.md` folders) in one Git repository that Amoeba creates for you. Staff find and read skills from their AI client through `/mcp/hub`, where each published skill is its own tool granted per role, and propose new skills or revisions as drafts. Admins review the diff, confirm the skill's type (`chat` or `workspace`) and publish; they can also reject, archive and roll back. A revision never overwrites a newer one (409), and a reader who started on one version keeps reading that version's files.

```
GET    /v1/amoeba-skills/skills/<name>                       SKILL.md, version, file list
GET    /v1/amoeba-skills/skills/<name>?file=<path>&version=<sha>
POST   /v1/amoeba-skills/proposals                           {"name", "base_version", "message", "files": [{"path","content"}]}
GET    /v1/amoeba-skills/proposals[/<id>]                    admins: all; authors: their own
POST   /v1/amoeba-skills/proposals/<id>/publish              {"runs": "chat" | "workspace"}   admin
POST   /v1/amoeba-skills/proposals/<id>/reject               {"reason"}                      admin
POST   /v1/amoeba-skills/skills/<name>/archive | /rollback   {"version"}                     admin
GET    /v1/amoeba-skills/export                              the whole repository, as tar    admin
```

To try it from start to finish, follow the [skill library recipe](https://github.com/dickyj-grc/Amoeba/tree/main/examples/recipes/skill-library).

Install `examples/app-packages/amoeba-skills`, then add `{source: endpoint, path: /access-catalog}` as its access catalog in Settings and grant each skill to the roles that should see it. A new skill has no grant, so it is invisible until you choose roles. See [`lat.md/skills.md`](https://github.com/dickyj-grc/Amoeba/blob/main/lat.md/skills.md) for the design.

## Importing skills from Git

Admins can import skills from a public HTTPS Git repository, for example a vendor's or another team's skill collection. Give the app egress (`sandbox: egress: true`) so it can reach the Git host.

```
POST   /v1/amoeba-skills/imports/preview            {"url", "ref"}: lists every SKILL.md; nothing goes live
POST   /v1/amoeba-skills/imports                    {"url", "commit", "skills": {...}}: copies that commit
GET    /v1/amoeba-skills/imported/<source>/<name>   read an imported skill (after a grant)
POST   /v1/amoeba-skills/imports/<source>/sync      fetch upstream again; nothing is published
GET    /v1/amoeba-skills/imports/<source>/pending   what changed upstream
POST   /v1/amoeba-skills/imports/<source>/publish   publish some or all of it
```

Each imported skill is its own catalog resource, `<source>_<name>`, granted like any other. Internal addresses, `http://` and `file://` sources are refused.

