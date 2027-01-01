# Nagbot

A self-hosted reminder bot you chat with on Telegram. It understands plain
English through a small local model, and it gets annoyed when you make excuses.

```
You:  remind me to revise at 7 every weekday
Bot:  Do you mean 07:00 (am) or 19:00 (pm)?
You:  evening
Bot:  ✅ Saved #1 revise
          Mon 4 Jan 2027 at 19:00, repeats every weekday (Mon to Fri) at 19:00
```

Say "stop" or "back off" and it drops the act and stops nagging. `/nag` brings
it back. `/list`, `/done`, `/delete`, `/undo` and `/help` work without the model.

## How it works

**Code decides when; the model only reads and writes.** The model turns your
message into a tool call such as `create_reminder(text, day, time, repeat)`.
Before anything is saved, code checks the call against your actual words. A
time you never said is refused, and "at 7" always gets a question. Confirmations
are written by code from the saved row, never by the model.

| File | Job |
| --- | --- |
| `schedule.rs` | When things are due. Pure functions, no I/O |
| `store.rs` | SQLite, and undo |
| `words.rs` | Finds times, excuses and "stop" in your message |
| `tools.rs` | Checks and carries out the model's tool calls |
| `bot.rs` | The conversation and the reminder loop |
| `mood.rs` | How annoyed it is |
| `llm.rs` | Client for any OpenAI-compatible server |
| `messenger.rs`, `telegram.rs` | The chat app, behind a trait so it can be swapped |
| `clock.rs`, `config.rs`, `main.rs` | The time, the settings, and starting up |

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design in more detail.

### What happens when...

- **The clocks change:** repeating reminders keep their local time. A time that
  doesn't exist (01:30 in spring) moves an hour later. A time that happens twice
  (01:30 in autumn) fires once, on the first.
- **The server was off:** one-off reminders arrive late and say so. Repeating
  ones send only the latest miss, and only if it is under 12 hours old.
- **The model is down or slow:** reminders are sent as plain text.
- **You ignore a reminder:** it nags twice, 20 minutes apart, but never between
  22:00 and 08:00.
- **You say "later":** 45 minutes.
- **It crashes while sending:** you might get a reminder twice, but not lose it.

Repeats can be daily, on chosen weekdays, or monthly. "Every 3 hours" and "every
other week" aren't supported.

### Rust choices

- **Traits for the clock, model and messenger.** The bot is generic over them, so
  tests swap in fakes and jump forward days at a time.
- **One thread, two loops.** `tokio::join!` runs the message and reminder loops on
  one task. They take turns while waiting, so no locks are needed.
- **Enums for outcomes.** A refused tool call is a `Stop`: ask, invalid, tell or
  failed. The compiler makes sure every case is handled.

| Crate | Why |
| --- | --- |
| `tokio` | The standard async runtime |
| `reqwest` | HTTP for both Telegram and the model |
| `rusqlite` | Simple, direct SQLite. `bundled` means nothing to install |
| `jiff` | Dates with proper time zone and clock-change rules |
| `serde`, `serde_json` | JSON |
| `regex` | Finding times in messages |
| `anyhow` | Errors with context |
| `tracing`, `tracing-subscriber` | Logs that can be limited to our own code |
| `dotenvy` | Reads `.env` |

There is no Telegram framework: the bot needs two API calls, and a small client
makes it easy to keep the token out of errors.

## Set up for development

You need Rust and [gitleaks](https://github.com/gitleaks/gitleaks).

```sh
git config core.hooksPath .githooks   # run the safety checks before each commit
cp .env.example .env && chmod 600 .env
cargo test
```

1. Message [@BotFather](https://t.me/BotFather), send `/newbot`, and put the token
   in `.env`. Use a separate bot for testing: two copies can't share one token.
2. Run `cargo run -- chat-id`, message your bot, and add the number to `.env`.
3. Start a model server, check `MODEL_URL` and `MODEL_NAME`, then `cargo run`.

The pre-commit hook runs the formatter, clippy, tests and gitleaks. It also blocks
tokens, chat IDs, IP addresses, home paths, and your username or hostname.

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for tests, common changes and trying
out models. Coding agents should start with [AGENTS.md](AGENTS.md).

## Deploy on Ubuntu Server

These steps are for Ubuntu Server LTS with a GTX 1660 Ti (6GB).

### 1. NVIDIA driver

```sh
sudo apt update && sudo apt install -y ubuntu-drivers-common nvidia-modprobe
sudo ubuntu-drivers install --gpgpu
sudo reboot
```

Afterwards `nvidia-smi` should list the GTX 1660 Ti. If the command is missing, the
driver may still be fine: `--gpgpu` can leave the tools out. Find the driver version,
then install the `nvidia-utils` package with the same number (and `-server` ending,
if your driver packages have one):

```sh
cat /proc/driver/nvidia/version
dpkg -l | grep nvidia
sudo apt install nvidia-utils-NUMBER    # or nvidia-utils-NUMBER-server
```

### 2. Build the model server

```sh
sudo apt install -y git curl cmake build-essential pkg-config sqlite3
```

Ubuntu 24.04's own `nvidia-cuda-toolkit` (CUDA 12.0) is too old: the build stops at
`CU_MEM_LOCATION_TYPE_HOST is undefined`. If you have it, remove it with
`sudo apt remove nvidia-cuda-toolkit nvidia-cuda-dev`. Then install 12.8 from NVIDIA
(these lines are for 24.04, and need about 15GB free):

```sh
cd ~ && curl -fLO https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/x86_64/cuda-keyring_1.1-1_all.deb
sudo apt install ./cuda-keyring_1.1-1_all.deb
sudo apt update
sudo apt install cuda-toolkit-12-8
```

Before saying yes, check that apt isn't removing or changing your NVIDIA driver
packages. NVIDIA's repository carries drivers too, so check later upgrades as well.
Keep the toolkit installed: `llama-server` uses its libraries when it runs.

```sh
git clone https://github.com/PrismML-Eng/llama.cpp ~/llama.cpp && cd ~/llama.cpp
git checkout 30256a29ac568755d53fc5ee2eea3facd0a780a9   # the version tested here
cmake -B build -DCMAKE_BUILD_TYPE=Release -DGGML_CUDA=ON -DBUILD_SHARED_LIBS=OFF \
  -DCMAKE_CUDA_COMPILER=/usr/local/cuda-12.8/bin/nvcc \
  -DCUDAToolkit_ROOT=/usr/local/cuda-12.8
cmake --build build -j 4 --target llama-server
```

This is PrismML's fork of llama.cpp, which their 1-bit Bonsai model needs. It runs
Qwen too, so one build covers both.

Check that `~/llama.cpp/build/bin/llama-server` exists before going on.

### 3. Build Nagbot

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # then open a new shell
cd ~ && git clone YOUR_REPO_URL nagbot && cd nagbot
cargo build --release
```

### 4. Pick a model

```sh
mkdir -p ~/models && cd ~/models
curl -L -o qwen.gguf https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/resolve/main/Qwen3.5-4B-Q4_K_M.gguf
curl -L -o bonsai.gguf https://huggingface.co/prism-ml/Bonsai-27B-gguf/resolve/main/Bonsai-27B-Q1_0.gguf
sha256sum -c <<'SUMS'
00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4  qwen.gguf
17ef842e47450caeb8eaa3ebfbbab5d2f2278b62b79be107985fb69a2f819aa0  bonsai.gguf
SUMS
```

Compare them on this GPU. Each run prints accuracy, speed, VRAM and RAM:

```sh
cd ~/nagbot
scripts/bench.sh qwen ~/llama.cpp/build/bin/llama-server ~/models/qwen.gguf
scripts/bench.sh bonsai ~/llama.cpp/build/bin/llama-server ~/models/bonsai.gguf
target/release/eval blind qwen bonsai   # then read results/blind.md
```

Results on an M4 Pro MacBook, on 79 made-up messages with thinking off:

| | Qwen3.5 4B (Q4_K_M) | Bonsai 27B (1-bit) |
| --- | --- | --- |
| Right tool calls | 77/79 | 73/79 |
| Right time or result | 65/66 | 64/66 |
| Typical reply | 1.2 s | 3.0 s |
| Model file | 2.7 GB | 3.8 GB |

Treat small gaps as noise: this was one run each. The prompt and checks were also
improved using most of these messages, first with Qwen, which may favour it. Speed
and memory on the GTX 1660 Ti have not been measured: run the script to find out.
Bonsai may not fit in 6GB.

**Qwen is the default here.** It was faster, at least as accurate, and its replies
were preferred in a blind comparison. Bonsai is optional: skip its download and
benchmark if you don't want to compare them yourself.

### 5. Install

```sh
cd ~/nagbot
sudo useradd --system --shell /usr/sbin/nologin nagbot
sudo useradd --system --shell /usr/sbin/nologin nagbot-model
sudo install -d /opt/nagbot/bin /opt/nagbot/models
sudo install -m 755 target/release/nagbot ~/llama.cpp/build/bin/llama-server /opt/nagbot/bin/
sudo install -m 644 ~/models/qwen.gguf /opt/nagbot/models/model.gguf   # or bonsai.gguf

sudo install -m 600 .env.example /etc/nagbot.env
sudoedit /etc/nagbot.env    # fill in the token and chat ID

sudo install -m 644 deploy/*.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now nagbot-model nagbot
```

If `sudo ss -ltnp | grep 8080` shows another program on port 8080 (Docker containers
often use it), move the model server to a free port, such as 8091:

```sh
sudo sed -i 's/--port 8080/--port 8091/' /etc/systemd/system/nagbot-model.service
sudo sed -i 's|^MODEL_URL=.*|MODEL_URL=http://127.0.0.1:8091/v1|' /etc/nagbot.env
sudo systemctl daemon-reload && sudo systemctl restart nagbot-model nagbot
```

Don't run the same bot token on your laptop at the same time.

### 6. Check it

```sh
systemctl status nagbot nagbot-model
curl -s http://127.0.0.1:8080/health; echo           # {"status":"ok"} once the model has loaded
journalctl -u nagbot -f                              # logs never contain message text

nvidia-smi                                           # llama-server should be using several GB
sudo journalctl -u nagbot-model | grep -i offloaded  # should say all layers are on the GPU
ss -ltn | grep 8080                                  # must show 127.0.0.1:8080, not 0.0.0.0
```

Use your own port here if you changed it. If the bot says its brain is offline,
`nagbot-model` is the one to look at: `sudo journalctl -u nagbot-model -n 30`.
`status=203/EXEC` means `llama-server` isn't in `/opt/nagbot/bin`.

### Using Ollama instead

Set `MODEL_URL=http://127.0.0.1:11434/v1` and `MODEL_NAME=qwen3.5:4b`, and don't
enable `nagbot-model`. Ollama listens only on localhost unless told otherwise.

### Update and back up

```sh
cd ~/nagbot && git pull && cargo build --release
sudo install -m 755 target/release/nagbot /opt/nagbot/bin/ && sudo systemctl restart nagbot

sudo sqlite3 /var/lib/nagbot/nagbot.db ".backup '/root/nagbot-backup.db'"
```

The database holds your reminders as plain text, readable only by the `nagbot`
user and root.
