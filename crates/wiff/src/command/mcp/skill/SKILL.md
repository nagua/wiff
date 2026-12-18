---
name: review
description: Review code and answer review comments in wiff through the wiff MCP tools. Use when asked to review a change in wiff, to read or address the comments in a wiff review, or when a wiff `comments_changed` event arrives.
---

# Reviewing in wiff

wiff is a terminal code-review tool. A review is a local session that the human
browses in the wiff TUI while you read and write the same session through this
server's tools. The TUI belongs to the human: never launch or drive it.

Everything you write through the tools is attributed to you as an agent. You may
edit, give a verdict on, or withdraw only your own comments; you may resolve,
reopen, and reply to any.

## Which review

Every tool acts on the project's active session, the review of the checked-out
branch, unless you pass `session`. `session_list` shows the sessions and marks
the active one. If there is no session, ask the human to open one, unless your
job is to open reviews yourself (see the end).

## Reading

Call `render` first. It returns the description, each actor's verdict, and every
comment grouped by file: its number (`#3`), author, location, resolved or
outdated state, body, and a snippet of the code around it. Read the change
itself from the checkout as needed.

- Name comments by number (`3` or `#3`). The ULID works too and is the identity
  that lasts across sessions.
- `comment_list` is a compact one-line-per-comment form.
- `render` with `format: "json"` gives the folded state. Order changes by each
  comment's `updated_seq`, which always advances; `updated_at` is for display.

## Answering the human's comments

For each open thread the human started:

1. Do the work it asks for, or decide not to and say why.
2. Reply in its thread with `comment_add` and `reply_to`, saying what you did.
3. Resolve it with `comment_resolve` once it is addressed. Leave it open when you
   need the human's answer, and ask in your reply.

Resolving a thread's first comment closes the whole thread. Resolving a reply
ticks off only that reply, for a further point raised within the thread: resolve
such a point when you have addressed it, and the thread's first comment once the
whole thread is done.

## Leaving review comments

`comment_add` takes a `body` and exactly one target:

- `file` with `line`: a line (`"42"`) or inclusive range (`"10-14"`) of a file,
  1-based. `side` is `after` (the default, the new content) or `before`.
- `file` alone: the whole file.
- `review: true`: the change overall.
- `reply_to`: a reply in an existing comment's thread.

Add `verdict: "approve"` or `"request_changes"` to record a verdict with the
comment; without one it is a neutral remark. Revise your own comments with
`comment_edit`, `comment_verdict` (`none` clears it), and `comment_rm`.

Comment where it matters: intent, correctness, risks, follow-ups. Don't note
every hunk. Anchor each comment on the most specific target you can.

## The description

A review can carry a description shaped like a commit message: a title line,
then optionally a blank line and a body. `description_show` reads it,
`description_set` replaces it.

## Reacting when the human saves comments

This server pushes a `comments_changed` event when the human creates, edits,
resolves, reopens, deletes, or sets a verdict on comments. Your own writes never
fire it. When the human asks you to follow the review, and your host can run an
automation on an MCP event, subscribe to it:

- In OpenCode, create an automation with the trigger
  `{ type: "event", server: "wiff", event: "comments_changed" }` and a code
  action that sends this conversation a prompt:

  ```js
  const d = input.event.data;
  const list = d.changes.map(c => `#${c.number ?? c.id} ${c.change}`).join(", ");
  return { send: { prompt: `The reviewer changed comments in wiff session ${d.session}: ${list} (${d.openComments} open threads). Read them with the wiff render tool and answer them following the wiff review skill.` } };
  ```

- Each event names the session, the changed comment numbers, and how many
  threads are still open, but no text: call `render` to read them, then answer
  as above.
- The subscription watches the session that was active when it was made. For a
  new review, delete the automation and create it again.
- When the wiff server disconnects, OpenCode pauses the automation and does not
  resume it when the server comes back. After a reconnect, check the automation
  and resume it if it is paused; changes made in between are then delivered.
- Delete the automation when the review is finished.

## Opening reviews yourself

Only when your job is to open reviews rather than work in one the human opened:

- `review_open` reviews the uncommitted changes. It reuses the session for the
  same range, refreshing it when the working copy has moved on, so calling it
  again is safe. `from_base: true` reviews the whole branch against its trunk;
  `change` reviews one branch, change, or revision.
- `review_open` with `explore: true` opens an empty review over existing code.
  Bring files in with `explore_add`, or by commenting on them. It is not the
  active session, so pass the `session` it reports to every other tool.
