# Backend setup

Speech recognition (`[stt] backend`), the agent (`[agent] backend`), and the
voice (`[tts] backend`) are chosen independently. Alternatively,
`[agent] backend = "grok-realtime"` (or `grok-realtime-api`) handles all
three in one speech-to-speech session. A failed login never switches to
another backend or from a subscription login to billed API access.

| Choice | Recognition | Agent | Voice | Authentication |
| --- | --- | --- | --- | --- |
| Local | `whisper` | `stub` | `piper` | None |
| Hermes | | `hermes` | `hermes` (companion) | Local service bearer token |
| Codex CLI | | `codex` | | Codex's saved ChatGPT login |
| Grok account | `grok` | `grok` (Grok Build CLI) | `grok` | Speech: `walkietalk login`; agent: the Grok CLI's login |
| xAI API | `grok-api` | | `grok-api` | `XAI_API_KEY`, billed |
| Claude CLI | | `claude` | | Claude Code's saved account login |
| Anthropic API | | `claude-api` | | `ANTHROPIC_API_KEY`, billed |
| Grok realtime | combined | `grok-realtime` | combined | `walkietalk login` |
| xAI realtime API | combined | `grok-realtime-api` | combined | `XAI_API_KEY`, billed |

Check each piece on its own before running the radio:

```bash
walkietalk agent-check "In one sentence, why does ice float?"
walkietalk tts-check "This is a voice check." --output check.wav
walkietalk listen check.wav
```

None of these opens the radio.

## Local: Whisper, stub, Piper

The `stub` agent always answers with a fixed pretend reply; it needs nothing.
For Whisper, set `[stt] model` and run `walkietalk models` once. For Piper,
install the program and a voice as described in the
[installation guide](INSTALL.md#5-piper-voice-local-speech).

## Hermes

[Hermes](https://hermes-agent.nousresearch.com/docs/user-guide/features/api-server)
is an agent environment with its own instructions, skills, memory, and model
credentials. Enable its API server and its Runs API, then:

```toml
[agent]
backend = "hermes"

[agent.hermes]
url = "http://127.0.0.1:8642"          # without /v1
token_env = "WALKIETALK_HERMES_TOKEN"
model = ""                             # empty uses the profile's model
reasoning_effort = "low"               # "default" uses the profile's reasoning
```

and in `credentials.toml`:

```toml
WALKIETALK_HERMES_TOKEN = "the API server's bearer token"
```

The bridge sends the request, its guidance, and the bounded radio history as
a run, polls it, and stops the run if the reply is abandoned. Raise
`[agent] timeout_seconds` if your environment needs longer. `web_search = false`
asks Hermes not to search; the tools Hermes offers are still decided by its
profile, and anything it allows without approval can be requested over the
radio. Runs that ask for approval are refused.

`model` and `reasoning_effort` are requested for each radio run, so radio
turns can use a faster model than the profile's other clients without changing
the profile; its instructions, skills, memory, and tools stay the same.
`reasoning_effort` is `default`, `none` (reasoning off), or a level such as
`low`; which levels apply depends on the model. Restart `talk` after changing
either setting.

For Hermes's voice, see [Hermes speech](HERMES-SPEECH.md). Do not
expose the bearer-protected API on an untrusted network; use an SSH tunnel.

## Codex

Install the [Codex CLI](https://developers.openai.com/codex/cli) and log in with
ChatGPT as the user who runs walkietalk:

```bash
codex login
codex login status     # must say "Logged in using ChatGPT"
```

```toml
[agent]
backend = "codex"

[agent.codex]
executable = "codex"
model = ""                 # empty uses the CLI default
reasoning_effort = "low"
```

Each reply runs `codex exec` in an empty temporary directory with a read-only
sandbox, your desktop Codex configuration ignored, and shell tools, apps,
hooks, and sub-agents disabled. Web search is live only when
`[agent] web_search = true`. API-key logins are refused.

## Grok

Grok has two kinds of login: walkietalk's own sign-in to your Grok plan for
speech, and the Grok Build CLI's login for the `grok` text agent.

### Grok plan sign-in (speech)

These backends use the Grok plan sign-in:

- `[stt] backend = "grok"`: xAI speech-to-text. Wake phrases and sleep phrases
  are sent as recognition hints; the shutdown code is not.
- `[tts] backend = "grok"`: xAI text-to-speech with `[tts.grok]` voice,
  language, and speed.
- `[agent] backend = "grok-realtime"` ([Grok realtime](#grok-realtime)).

Sign in once as the user who runs walkietalk:

```bash
walkietalk login
```

It opens your browser at auth.x.ai (with `--no-browser` it only prints the
address), waits up to five minutes for the sign-in, and saves the result in
`xai-token.json` in the settings directory (`~/.config/walkietalk/` by
default), readable only by you. The sign-in returns to walkietalk on
`http://127.0.0.1:56121/callback`, or on another free local port if that one
is taken. `walkietalk login --status` and `walkietalk check` show whether a
sign-in is saved and whether its access token is current, without network
access or printing tokens.

walkietalk reads the file before each request and refreshes the access token
shortly before it expires. If xAI refuses the token (HTTP 401 or 403, or HTTP
400 "Incorrect API key"), walkietalk refreshes it and retries once. If that
fails too, or the refresh itself is refused, it stops and asks you to run
`walkietalk login` again. Refreshes take a lock file beside the token, so
several walkietalk processes can share one sign-in.

The Grok CLI's own login (`~/.grok/auth.json`) is never used for speech.
Upgrading from a version that used it? Run `walkietalk login` once. Access
still depends on your plan.

### Grok Build CLI (text agent)

For `[agent] backend = "grok"`, install the
[Grok Build CLI](https://docs.x.ai/build/overview) and log in with it:

```bash
grok login
```

The CLI keeps its login under `$GROK_HOME` (default `~/.grok`) and uses it
itself; walkietalk only checks that one is saved. Set `[agent.grok] model` to
a model in your catalog. Before each reply the bridge checks `grok inspect`:
API-key login must be disabled, and hooks, MCP servers, plugins, LSP servers,
and custom model providers must be inactive. The CLI runs with an empty home
directory (keeping `GROK_HOME` for the login), and only web search is allowed,
when enabled.

## xAI API (billed)

`[stt] backend = "grok-api"` and `[tts] backend = "grok-api"` use an
[xAI API](https://docs.x.ai) key instead of the Grok plan sign-in:

```toml
XAI_API_KEY = "your billed API key"
```

`[stt] api_key_env` and `[tts.grok] key_env` name the variable. The plan
sign-in is never used for these, and these keys are never used for the plan
backends.

## Claude CLI

Install [Claude Code](https://code.claude.com/docs/en/setup) and log in with
your Claude account:

```bash
claude auth login
claude auth status
```

```toml
[agent]
backend = "claude"

[agent.claude]
executable = "claude"
model = "claude-sonnet-5"
reasoning_effort = "low"
```

Each reply runs `claude -p` in safe, restricted mode in an empty temporary
directory, without user or project settings, hooks, MCP servers, slash
commands, or session persistence; only `WebSearch` is offered when enabled.
The CLI must be logged in with a Claude account (not an API key) and must
support `--safe-mode`, `--restricted`, `--permission-prompts`, and
`--no-session-persistence`; otherwise the bridge refuses before asking.

## Anthropic Messages API (billed)

```toml
[agent]
backend = "claude-api"

[agent.claude_api]
key_env = "ANTHROPIC_API_KEY"
model = "claude-sonnet-5"
reasoning_effort = "low"
```

```toml
ANTHROPIC_API_KEY = "your billed API key"
```

Only a completed final answer is accepted; truncated answers are discarded.
Web search uses Anthropic's server-side tool when enabled.

## Grok realtime

`[agent] backend = "grok-realtime"` streams captured audio to xAI's realtime
voice and plays its spoken reply as it arrives. It uses the Grok plan sign-in
(`walkietalk login`), like the `grok` speech backends; access depends on your
plan. `grok-realtime-api` is the same session on a billed key,
`XAI_API_KEY` (or `[agent.realtime] key_env`). Neither ever falls back to the
other.

Try one turn without the radio:

```bash
walkietalk voice-agent-check question.wav --output reply.wav
walkietalk voice-agent-check question.wav --output reply2.wav --supervised   # simulated keying
```

How it works in `talk`:

- Audio streams to the session while someone speaks, so unaddressed audio is
  uploaded before the wake check. When the utterance ends, the server's own
  transcript goes through the shutdown, sleep, and wake gates.
- Rejected, control, and empty utterances are deleted from the remote
  conversation before any reply is requested.
- The transmitter keys only when audible speech arrives and unkeys around tool
  calls. A reply longer than `max_tx_seconds` continues in further
  transmissions, as described under `[radio]` in
  [CONFIGURATION.md](CONFIGURATION.md).
- The session keeps the whole conversation; `history_turns` does not apply to
  it. When the connection drops or is restarted after a failed reply, the next
  one resumes the same conversation. xAI drops it after 30 minutes without use.
- Audio that gets no transcript is ignored without ending the session.
- Confirmations and voice station IDs are spoken by the realtime voice on a
  short separate connection.
- With messaging enabled, the configured `[tts]` voice still reads contact
  messages, and `[stt]` transcribes incoming voice notes when
  `transcribe_voice` is on.

The realtime session uses its own `connect_timeout_seconds` and
`idle_timeout_seconds`, not `[agent] timeout_seconds`. Each connection reads
the login, refreshing an expired token; a rejected login token is refreshed and
tried once more. A rejected key or login stops `talk`; network failures are
retried each second.
