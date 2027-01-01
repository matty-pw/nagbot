# Architecture

How Nagbot works inside, and why. For setup and how-tos, see
[DEVELOPMENT.md](DEVELOPMENT.md).

Exact limits and timings live in constants at the top of each file. Where this
page gives a number, the code is the authority.

## The main idea

**Code decides; the model interprets.** A small local model is good at
understanding "move gym to half 8", but it also invents times, misreads dates and
claims to have done things it hasn't. So the model only ever *proposes* a tool
call. Code checks the proposal, applies it, and tells the user what was saved.

## Rules that must stay true

1. Scheduling never depends on the model. If it is down or slow, reminders still
   go out as plain text.
2. Every tool call is parsed and checked before it touches the database. A clock
   time must come from the user's own words, not only from the model.
3. Confirmations are built from the row read back from SQLite. Model text never
   states what was saved, or when.
4. An ambiguous time ("at 7") always gets a question.
5. Every change the user asks for can be undone, and one undo reverses everything
   done for one message.
6. "Stop" and "back off" are handled by code, so they always work.
7. Only the owner is heard: both the chat ID and the sender ID must match.
8. The bot token never reaches a log or an error, and message text is never logged.

## Files

| File | Job | Depends on |
| --- | --- | --- |
| `main.rs` | Builds the real parts and starts the bot. Also `nagbot chat-id` | everything |
| `bot.rs` | The prompt, the conversation, slash commands and both loops | everything except `telegram`, `config` |
| `tools.rs` | Tool definitions for the model; checks and carries out its calls | `store`, `schedule`, `words`, `llm::RawCall` |
| `words.rs` | Reads times, durations, excuses and "stop" from the user's text | nothing |
| `schedule.rs` | When things are due. Pure functions | the `Reminder` type |
| `store.rs` | SQLite, settings and undo | `schedule` types |
| `mood.rs` | The annoyance score and gentle mode | `store`, `words` |
| `llm.rs` | `Model` trait, and a client for OpenAI-compatible servers | `tools` definitions |
| `messenger.rs` | `Messenger` trait: what the bot needs from a chat app | nothing |
| `telegram.rs` | The Telegram version of `Messenger` | `messenger` |
| `clock.rs` | `Clock` trait, so tests control the time | nothing |
| `config.rs` | Settings from the environment or `.env` | `telegram::Token` |
| `bin/eval.rs` | Compares models using the real bot and a frozen clock | the library |

`Bot<M: Messenger, L: Model, C: Clock>` is generic over the three things that
touch the outside world. Tests replace all three.

## When a message arrives

`Bot::reply` tries each step in order and stops at the first that answers:

1. **Slash command.** An unknown one shows the help.
2. **"Stop", "back off"** and similar: turn on gentle mode.
3. **"Undo".**
4. **The answer to a question we just asked**, such as "evening" or "3". A question
   lasts for one message; anything else drops it.
5. **The model**, through `ask_model`.

Steps 1 to 4 don't need the model. If it fails at step 5, `without_model` handles
short messages like "done" and "later", and otherwise explains the problem.

`ask_model` sends the prompt and the tool list, then:

1. `tools::parse` checks the shape of each call. Unknown fields are refused, so a
   misspelt `repeat` can't quietly become a one-off.
2. `Context::run` checks the call against the user's words and carries it out.
3. A refused call comes back as a `Stop`:

   | `Stop` | Meaning |
   | --- | --- |
   | `Ask` | Ask the user, and keep the call until they answer |
   | `Invalid` | The model got it wrong. It sees the reason and may try again |
   | `Tell` | Tell the user why nothing happened |
   | `Failed` | A real error, such as the database |

4. If the model only chatted but claimed a change, `claims_a_change` catches it
   and the model must try again. After a few tries the bot gives up politely.

If at least one call succeeded, the rest are reported to the user, not retried:
a retry could carry out the successful one twice.

## When a reminder is due

`watch_clock` calls `tick` every few seconds. For each reminder, `schedule::due`
returns what to do and what the row should look like afterwards:

- `Alert`: send it, marked as late if it is.
- `Nag`: the last alert was ignored.
- `Quiet`: save the new state without sending anything.

`tick` asks the model for one line in character, with a short timeout, and adds the
facts itself. It saves the new state only after the chat app accepts the message.
Before sending and again before saving, it checks that the row hasn't changed, as
the user may have answered in the meantime.

**Delivery:** outgoing reminders are sent *at least once*, so a crash can repeat one
but not lose it. Incoming messages are handled *at most once*: they are acknowledged
first, so a crash can lose a message but not create a reminder twice.

## Time

- A one-off is stored as an exact instant.
- A repeating reminder is stored as a rule plus a *local* time, and `next_after`
  works out the next instant. That keeps 19:00 at 19:00 when the clocks change.
- `to_instant` uses jiff's "compatible" rule: a time that doesn't exist moves later,
  and one that happens twice means the first.
- "In 20 minutes" counts from when the message was sent, not when it was read.

## Database

| Table | Holds |
| --- | --- |
| `reminders` | One row each. Times are Unix seconds (UTC); `repeat` is JSON |
| `changes` | For undo: a JSON copy of each row from before a change |
| `settings` | Key and value: `mood`, `mood_at`, `gentle` |

How a reminder's fields work together:

- `next_at` is the next scheduled time. It is empty once a one-off has been sent.
- `snooze_at` is an extra alert for the current occurrence only.
- `waiting` means it was sent and nobody has said "done" yet.
- `nag_at` and `nags_left` track nagging. `settle()` clears all of this except
  `next_at`.

Every incoming message gets a group number, and all its changes share it. Undo
reverts the newest group. Use `change` for anything the user asked for and
`save_quietly` for the scheduler's own updates, which shouldn't be undoable.

There are no migrations yet: see
[Changing the database](DEVELOPMENT.md#changing-the-database) first.

Chat history and unanswered questions are kept in memory only. A restart forgets
them, but not reminders.

## Talking to the model

These choices look odd but each fixed a real problem:

- **`tool_choice: "required"`, with a `reply` tool for chat.** Given the choice, the
  small model often talked about an action instead of taking it.
- **Confirmations are left out of its history.** It sees its past tool calls and "OK".
  When shown real confirmations, it began writing fake ones. Questions we asked are
  included, because it needs them to understand the answer.
- **A `remark` field on each changing tool.** The joke comes with the tool call, so a
  message needs one request, not two.
- **The prompt and tools come first and never vary.** The server can then reuse its
  cached work. The time, reminders and mood go in the last message. Tools are sent
  even when unused, for the same reason.
- **Banter containing a digit is dropped.** It is probably a time, and only code may
  state those.
- **Thinking is off.** Replies take far less time.

## Mood

Code keeps a score from 0 to 4, and the model acts it out. "Too lazy" raises it,
"done" lowers it, and it cools over time. "I'm busy" doesn't raise it. Gentle mode
turns off both the act and the nagging until `/nag`.
