# Development guide

How to change Nagbot safely. Do the
[README setup](../README.md#set-up-for-development) first, and read
[ARCHITECTURE.md](ARCHITECTURE.md) before changing behaviour.

## Everyday commands

```sh
cargo test                            # everything; no network, model or token needed
cargo test --test conversation undo   # one test file, filtered by name
cargo fmt
cargo clippy --all-targets -- -D warnings
scripts/check.sh                      # what the pre-commit hook runs
```

`scripts/check.sh` looks for secrets in *staged* changes only, so run `git add`
first. It needs gitleaks.

`cargo run` starts the real bot with the token in `.env`. Two copies can't share a
token, so never use the live bot's token for development.

## Tests

| Where | What it covers |
| --- | --- |
| `src/words.rs` (bottom) | Reading times, durations and moods from text |
| `tests/scheduling.rs` | Due times, clock changes, missed reminders, storage, undo |
| `tests/conversation.rs` | Whole conversations with a fake clock, model and chat app |
| `tests/telegram.rs` | Owner check and token hiding, against a fake local server |

In `tests/conversation.rs`, a `World` holds the bot and its fakes:

```rust
#[tokio::test]
async fn snoozes_when_busy() {
    let w = World::new(); // Monday 4 January 2027, 12:00 in London
    w.say(
        "remind me to stretch in 10 minutes",
        &[("create_reminder", r#"{"text":"stretch","in_minutes":10}"#)],
    )
    .await;
    w.wait(10).await; // moves the clock, runs the scheduler, returns what was sent
    let reply = w.say("I'm busy, later", &[("snooze_reminder", "{}")]).await;
    assert_has!(reply, "Snoozed", "12:55");
}
```

- `say` scripts the model's tool calls, `model_says` scripts plain chat, and `tell`
  is for messages that must not reach the model.
- To test a guard, script the model's *mistake* and check that it did no harm.
- Use made-up data only. Never paste in real reminders or chats.

## Recipes

### Adding a tool

In `src/tools.rs`:

1. Add it to `Tool`, and any new fields to `Args`. Number fields also go in `tidy`,
   because small models put numbers in quotes.
2. Describe it in `definitions()` and add its name to `parse()`.
3. Add a method and call it from `Context::run`. Check the call against `self.said`,
   save with `store.change` so that undo works, and build the reply with
   `describe()` from the saved row.

Then:

4. Mention it in `PROMPT` in `src/bot.rs` if the model needs help choosing it.
5. Add conversation tests, including a wrong call.
6. Add messages to `eval/cases.json` and run the model test below.

### Adding a slash command

Add it to `Bot::command` and to `HELP` in `src/bot.rs`. It must work without the
model. Test it with `tell`.

### Adding a setting

Add it to `Config` in `src/config.rs` with a default, and to `.env.example`. Error
messages should name the setting but never show its value. On the server, settings
live in `/etc/nagbot.env`.

### Changing the database

`SCHEMA` uses `CREATE TABLE IF NOT EXISTS`, so adding a column there does nothing to
a database that already exists. There is no migration code yet. The first change to
a table needs some: for example, check SQLite's `user_version` in `Store::with` and
run `ALTER TABLE` when it is old.

A new `Reminder` field also needs:

- a place in `write` and `from_row`
- `#[serde(default)]`, unless it is an `Option`. Undo stores old rows as JSON, and
  those won't have the field
- a test that opens a database made with the old schema

Changing `Rule` or `Repeat` has the same problem, as they are stored as JSON too.

### Swapping the chat app

Implement `Messenger` from `src/messenger.rs`, create it in `main.rs` in place of
`Telegram`, and add its settings to `config.rs`. `receive` must return only the
owner's messages, and `send` must return `Ok` only once the message is accepted.
Keep secrets out of its errors, as `telegram.rs` does.

## Testing with a real model

The automated tests use a fake model, so they can't tell you whether a prompt or tool
description works. After changing `PROMPT`, `definitions()` or a check in
`tools.rs`, start a model server and run:

```sh
MODEL_URL=http://127.0.0.1:8080/v1 cargo run --release --bin eval -- run my-change
```

`eval` doesn't read `.env`, so set `MODEL_URL` as above. It uses a temporary
database and never contacts Telegram. Results go in `results/`, which git ignores.

To compare the personality of two runs without knowing which is which:

```sh
cargo run --release --bin eval -- blind my-change other-label   # writes results/blind.md
```

Each case in `eval/cases.json` has a message (`say`) and the expected `tools`.
Optional fields:

| Field | Meaning |
| --- | --- |
| `due`, `repeat` | The expected local time, and repeat wording from `Repeat::describe` |
| `asks` | The bot should ask a question and save nothing |
| `existing` | Start with the three sample reminders in `eval.rs` |
| `id`, `gone` | Which reminder to check, and whether it should be gone |
| `fresh` | Not used for tuning, so a fairer test |

Tips:

- Run it before and after a change, and read the mistakes as well as the totals.
  One or two messages either way is noise.
- If you tune the prompt to fix a `fresh` case, remove its `fresh` mark and write a
  new one.
- If the model keeps making a mistake, add a check in code. That works with every
  model; a longer prompt might not.

## Releasing to the server

Follow [Update and back up](../README.md#update-and-back-up) in the README. Two
things it doesn't cover:

- Files in `deploy/` are only copied at install time. After changing one, copy it to
  `/etc/systemd/system/` again, then run `sudo systemctl daemon-reload`. This
  overwrites edits made on the server, such as a different port.
- `scripts/bench.sh` loads a second copy of the model. Stop `nagbot-model` first, as
  both may not fit on the GPU.

## Known gaps

As of January 2027:

- Speed and memory on the GTX 1660 Ti haven't been recorded in the README.
- Ollama is untested. It may ignore `tool_choice: "required"`, which would make
  tool calls less reliable.
- Bonsai hasn't been tried on the server or with standard llama.cpp.
- "Every 3 hours" and "every other week" aren't supported.
- There are no database migrations.
