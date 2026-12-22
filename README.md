# quota

Shows how much of the Claude, Codex and Antigravity subscriptions is used, and keeps a history.

| Command | Does |
|---|---|
| `quota` | Opens the TUI |
| `quota status [--json]` | Fetches the quotas and prints them |
| `quota record` | Fetches and saves them, printing only errors; for a timer |
| `quota history [provider] [--days 7] [--json]` | Prints past use per day |

TUI keys: `↑`/`↓` select, `enter` opens a window's history, `←`/`→` change its range,
`r` refreshes, `esc` goes back, `q` quits.

A window's history marks its past resets and the next one, and extends the current pace to
that reset. Later resets are not shown: a 5-hour window starts when it is first used, so their
times are not known, and an unused one is shown as not started. The part after now is at most
as long as the chosen range.

## Install

Releases have binaries for Linux (x64, arm64) and macOS (arm64). With [mise](https://mise.jdx.dev):

```sh
mise use -g github:axelekwall/quota
```

From source:

```sh
cargo install --path . --locked
```

To sample every 15 minutes with a systemd user timer (its service expects the binary in
`~/.cargo/bin`; change `ExecStart` for another place):

```sh
cp systemd/quota-record.* ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now quota-record.timer
```

`journalctl --user -u quota-record` shows failed fetches.

## Where the numbers come from

Each provider's own CLI, which must be installed and signed in. quota never reads their
credentials, and asking uses no quota.

| Provider | Command |
|---|---|
| Claude | `claude -p "/usage" --output-format json`; the quotas are text inside the JSON |
| Codex | `codex app-server`, the `account/rateLimits/read` request |
| Antigravity | `agy usage --json` |

A provider is asked at most once a minute, whichever command asks. When one fails, its error
is shown with its last good numbers. `status` and `record` exit with 1 only when all fail.

- **Pace** extends the average rate since the window started to its reset. It is left out in
  the first 5% of a window.
- **Used** in the history adds up the increases between samples, so use between the last
  sample before a reset and the reset itself is missed.
- Quotas belong to the account, so the history covers use on every machine.

## Data

SQLite in `~/.local/share/quota/quota.db` (`$XDG_DATA_HOME` is respected; `QUOTA_DB` names
another file). Output that could not be parsed is kept in the `unparsed` table, the last ten
per provider, to fix the parser from.

## License

[MIT](LICENSE)
