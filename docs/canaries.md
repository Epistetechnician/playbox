# Member canaries

A room can plant a fake secret in every member's tasks, different for each member. If one turns up somewhere it should not, the host can
tell whose sandbox it came from.

```bash
playbox up --repo . --state ./room --runtime libkrun --canary prod_db_password
```

Each task then finds `/run/secrets/prod_db_password` next to any real secrets it was granted. The value opens nothing. Pick a name that
would tempt someone in your setting. It must not be the name of a real secret.

## Tracing a leak

Save the leaked text and ask:

```bash
playbox canary-trace --state ./room leaked.txt
```

It prints the id of each member whose canary is in the text, or exits with an error if there is none. It finds the value as plain text,
hex or base64, and across line breaks.

## Alerts while the room runs

The host also looks for canaries in task output, returned patches, room messages, conversations and shared memory. A match is written to
the audit log as `canary_seen`, with the member it was given to, who it came from and where, and printed on the host's terminal. Nothing
is blocked in these places. A match in a member's own task output means only that the task read the file, which a broad search can do by
accident.

## What is blocked

Two ways out are stopped as well as logged, with `"blocked": true` in the audit entry. Both look for every member's canary, not only the
sender's.

- **Requests through the `BOX-7` egress proxy.** The host checks the path, query, forwarded headers and body, also after percent-decoding
  and inside JSON strings. The task gets `403 request_refused` and nothing reaches the upstream. The egress log says `canary_in_request`
  and leaves the path out. The audit log has one entry for each task, upstream and canary, however often the task retries.
- **Pushed git bundles.** The host unpacks the bundle and checks the files, file names and commit messages in every commit the room's
  repository does not have yet, including files that a later commit removed. A refused push updates no branch, and still counts towards the
  member's push quota.

An agent that reads its canary usually sends it to the model with the rest of the conversation. Every later request that repeats it is
refused too, so that task cannot go on. A real secret read the same way would have left the sandbox.

Members are not told why. A refused request or push gives no reason, but a careful member can guess it. The room's feed, the secrets reported with a task and the host's signed statement leave canaries out.

## How it works

`canary.key` in the state directory holds a random key, readable by the owner only. A member's value is derived from that key and the
member's id, so it stays the same for the life of the room and is never stored. The audit log records which members were given one
(`canary_planted`), and tracing needs both files. Keep them for as long as you may want to trace a leak.

## Limits

- It identifies the sandbox, not the culprit. Someone else may have taken the value from that member.
- A value that was changed, encrypted, compressed or cut short is not found.
- A careful member can compare the secrets they asked for with the files they see, and leave the extra one alone.
- A task with `network: true` or a host list can send data without the proxy, and that traffic is not checked.
- A canary split over several requests, or over several files or commits in a push, is not found.
- A push that unpacks to more than 4 GiB of new content is refused, because it is not checked.
- Capability calls and steering runs do not get a canary, only members' own tasks.
- It needs the `docker` or `libkrun` runner and a state directory. A room that asks for canaries without them does not start.
- The audit log names the members who were given a canary, and `playbox gate export` includes that log.
