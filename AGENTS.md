# Instructions for coding agents

Nagbot is a self-hosted Telegram reminder bot in Rust. A small local model reads
messages and writes replies; code decides everything else.

Read before changing things:

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how it works, the rules that must
  stay true, and why odd-looking choices were made
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md): tests, recipes and model testing
- [README.md](README.md): what it does, and how it is deployed

## Commands

```sh
cargo test                                  # no network, model or token needed
cargo fmt
cargo clippy --all-targets -- -D warnings
scripts/check.sh                            # all checks; scans staged changes
git config core.hooksPath .githooks         # once per clone: check every commit
```

## Ask first

- **Pushing.** Commit locally and wait for the owner to ask for a push.
- **Running the bot** (`cargo run`). It uses the real token, can send real messages,
  and clashes with any other copy using that token. Tests and `eval` don't.
- **Anything on the server.** Don't connect to it. Give the owner the commands.
- **Adding a dependency.** Explain why it's needed, and add it to the README table.

## Secrets and privacy

This repository may be public.

- Don't print, copy or log anything from `.env`. To change settings, edit
  `.env.example` and tell the owner what to add.
- Never commit tokens, chat IDs, IP addresses, hostnames, usernames, home directory
  paths, real reminders or chat history. Use made-up data in tests and docs.
- Telegram URLs contain the token. Keep `without_url()` on every `reqwest` error, and
  don't log message text.
- Don't skip the pre-commit hook (`--no-verify`) or weaken `scripts/check.sh` to get
  a commit through. Fix the cause.
- The model server must listen on `127.0.0.1` only.

## Code rules

- Stable Rust, and no `unsafe` (the compiler forbids it).
- Keep it small and readable. Prefer a plain function to a new abstraction, and
  comment on *why*, not *what*.
- Get the time from `Clock`, never `Timestamp::now()`, outside `clock.rs`.
- Keep `schedule.rs` and `words.rs` free of I/O.
- Keep Telegram details inside `telegram.rs`, `config.rs` and `main.rs`.
- Don't trust the model. Check new tool fields against the user's words, and build
  confirmations from the saved row.
- Text the user sees is in British English. Times are 24-hour, in the configured
  time zone.

## Before you finish

1. Add a test for any change in behaviour. For a bug, write the failing test first.
2. Run `cargo fmt`, clippy and the tests.
3. If you changed the prompt, tool definitions or tool checks, test with a real model
   (see the development guide), or say clearly that you didn't.
4. Update the docs in the same piece of work: README for users, the architecture
   page for design, this file for rules.
5. Commit in small, logical steps. Report what you tested and what you didn't.
