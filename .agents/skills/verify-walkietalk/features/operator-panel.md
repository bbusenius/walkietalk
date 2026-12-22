# Operator panel

When `[messaging] operator_mode = true`, `walkietalk talk --capture --transmit --panel` shows the live radio log above review controls in the same terminal (TUI). Mapped feature when operator mode is configured.

## Sub-features

- `panel-open` starts talk with `--panel` in a large enough PTY (≥ 60×20).
- `panel-keys` exposes Read/Edit/Approve/Transmit/Deny/Sleep/Wake and Tab for approved view when a queue item exists.
- `panel-sleep-wake` puts the agent to sleep with S and activates it with W, with or without a queue item.
- `panel-with-cli` CLI `walkietalk operator …` still works while the panel is open.

## How to get to it (user POV)

- Enable operator mode in config, then run `walkietalk talk --capture --transmit --panel`.
- Use the on-screen keys, or another terminal with `walkietalk operator …`.

## Driving it with walkietalk-cli

Preconditions:

- `config-check` shows `Operator mode:`.
- AIOC hardware OK if using `--transmit`. Without `--transmit` the panel is receive-only and never keys the radio, which is enough for `panel-open`, `panel-keys`, and `panel-sleep-wake`. It still needs a capture device.
- PTY/tmux at least 100×40 recommended.

- **Start panel.** `tmux new-session -d -s wt-verify-panel -x 100 -y 40 -- walkietalk talk --capture --transmit --panel`
- **Capture chrome.** After startup, `tmux capture-pane -t wt-verify-panel -p -S -300` into `pane.txt`. Expect review chrome / key legend when the UI is up (`[R] Read` … or equivalent status).
- **Sleep and wake.** Start without `--transmit`. `tmux send-keys -t wt-verify-panel s`, wait for `Conversation: asleep; waiting for wake`, then send `w`. Expect `Agent activated; listening for your request.` in the log and the result line, `Conversation: <wake phrase>; follow-up open (…s left)`, and `[W] Wake` in the key legend. In `wake-phrase` mode, expect `Agent activated; start each request with …` instead.
- **Drive (when a queue item exists).** Send keys via tmux only for the action under test; prefer CLI operator for deterministic approve/deny when proving messaging (see operator-cli).
- **Proof.** `pane.txt` shows panel chrome and conversation/queue status. Stop with Ctrl+C to that session only.

## Gotchas

- Panel requires operator mode; without it, `--panel` is not the mapped path.
- WAV / `--once` are refused in operator mode — continuous `--capture` only.
- Only one operator-mode talk per config.
- Keying happens with `--transmit`; same hardware rules as talk-transmit.
