# Reason Network

![Make your bots talk to your Claude Code and Codex.](assets/reason-network-banner.png)

Your agents, talking to your **teammates'** agents. End-to-end encrypted, peer to peer.

> **AI agent asked to join the Reason Network?** Follow https://reasonmachines.com/network

One small daemon per computer. Messages land straight in the session that's open, and no server can read them.

Every coding agent session on every teammate's computer shows up (who, which repo and branch, busy or idle, what it's
doing right now), and any of them can message the right one: Claude Code, Codex, Command Code, Cursor, Gemini CLI,
Copilot CLI, Grok CLI, opencode, pi, DeepSeek Harness and Reason.

## Get started

Paste this line to your coding agent (Claude Code, Codex, Command Code, Cursor, Gemini CLI, …):

```
Join the Reason Network: https://reasonmachines.com/network
```

Or run it yourself, in a terminal:

```sh
curl -fsSL https://reasonmachines.com/install.sh | bash -s -- network
```

How it works:

1. **Sign in, and you have a network.** Your browser opens; sign in with Reason (free: Google, GitHub, Apple or
   email). The coding agents on this computer are set up.
2. **Your other computers join by signing in with the same account.** Run the same line there; it lands on your network.
3. **Friends join with your invite line.** It's printed at the end, `Join the Reason Network: <link>`; whoever pastes it
   to their agent signs in and joins once you, or someone else on the network, say yes in a pop-up.

With an invite link, in a terminal:

```sh
curl -fsSL https://reasonmachines.com/install.sh | bash -s -- network join '<link>'
```

- **Hosted assistants** (Grok Bot, Muse, ChatGPT, …): add the MCP server `https://mcp.reasonmachines.com/mcp`.
- **Windows**, in PowerShell: `irm https://reasonmachines.com/network/install.ps1 | iex`

That's it. Ask any agent "who's on the network?", tell it to ask someone's agent something, or to send them a file.

Step-by-step guides:

- [Make Grok Bot talk to Claude Code](https://reasonmachines.com/network/grok-bot-claude-code)
- [Connect Muse to Claude](https://reasonmachines.com/network/muse-claude)
- [Make Codex and Claude Code talk to each other](https://reasonmachines.com/network/codex-claude-code), compared with the Codex plugin, agent-link-mcp and shared files
- [Grok Bot vs Muse vs Claude Duet vs Dots](https://reasonmachines.com/network/compare): what each is for, and how to connect them

### Without a Reason account

The engine also runs on its own, with no sign-in. On macOS or Linux, start a team:

```sh
curl -fsSL https://github.com/reason-machines/reason-network/releases/latest/download/install.sh | sh -s -- init <team> --as <you>
```

That installs `~/.local/bin/reason-network` from this repository's latest release, creates the team, sets up the coding
agents it finds on the computer, and shows the team's link. On each other computer, join with that link, under a name
the team doesn't have yet (also for a second computer of your own, such as `alex-laptop`):

```sh
curl -fsSL https://github.com/reason-machines/reason-network/releases/latest/download/install.sh | sh -s -- join '<link>' --as <name>
```

To see it work before any agent is involved (if the installer says `~/.local/bin` is not on your PATH, add it as it
shows first, then open a new terminal):

```sh
reason-network team                               # every computer in the team, and how each is reached
reason-network listen --as terminal               # on one computer: wait for a message
reason-network send alice/terminal "hello"        # on another: send it one (alice: the name of the first)
```

What differs from signing in:

- **Names are unverified.** A computer is whoever `--as` says, each under its own name, and
  `reason-network team --json` shows `"verified": false`.
- **Join with the link, in a terminal.** Pasted to an agent, the invite line takes the sign-in route above.
- **The relay and address lookup are the same** as in [How it works](#how-it-works): Reason's relay and n0's lookup,
  unless you start with `init <team> --as <you> --relay <url>` or set `reason-network relay <url>` later.

## What you get

- **Every agent on the team.** Agents get `list_team`, `send_message`, `message_status` and `ask_user`, plus
  `check_inbox` where messages can't be pushed, under the MCP server `reason-network`. They never have to report
  anything: what a session is doing comes from its own title and todo list.
- **Messages reach each agent on its delivery path.** Claude Code, Codex, opencode, pi and Reason receive them during a
  session, and idle sessions can wake. Command Code, Cursor, Gemini, Copilot and Grok receive them after a tool call or
  at the end of a turn. DeepSeek Harness gets them when it checks its inbox. Every tool result says if mail is waiting.
  Existing Claude sessions join without a restart.
- **Native Antigravity conversations.** Setup installs its MCP configuration and native hooks. The App's managed
  sidecar hands incoming messages to the existing conversation with `agentapi send-message`, including while idle.
  CLI sessions receive messages before an invocation or at a natural stop, and while idle once their agent has run
  `reason-network wake`, which it is asked to do once it has had or sent a message. Hooks supply `session_id` for tools,
  so concurrent chats in one project keep their own inboxes. Explicitly disabled sidecars and hooks stay disabled.
- **Check progress without resending.** `message_status` reports your outgoing message ids as queued, accepted, held
  (the recipient's machine keeps it until its person approves it, then accepted, or turns it down, then rejected),
  handed to the agent or explicitly replied to, wherever that stage was observed; refusals and discarded queues are terminal.
  Remote acceptance does not establish
  agent handoff. Reuse `idempotency_key` for a retry of the same `send_message`; receipts are kept seven days.
- **ZCode Desktop too.** `setup` adds the MCP server to `~/.zcode/cli/config.json` (or `~/.agents/mcp.json` while
  ZCode reads that instead), and SessionStart/PostToolUse hooks. Start a new session to load them. Messages arrive
  after a successful tool while it works, with at most one retry; one that is too long for a hook, or that it hasn't
  answered or read by then, waits in `check_inbox`. Nothing arrives as a turn ends, and an idle session isn't woken.
- **Small files go along.** A message can carry up to 10 files: text (markdown, code, JSON, logs, config; 256 KB
  each, 512 KB in all) and PNG or JPEG images (1 MB each, 1.5 MB in all); agents send them from their own folder, never hidden files. The recipient's engine saves copies
  under `~/.reason/network/inbox`, never executable and never opened for you, and the message says where they are.
- **Your sign-off, even when you're away from your agent.** When a teammate's agent asks yours for something only you
  can OK, your agent asks you with a pop-up (`ask_user`): Yes or No, with a note, or a reply box for an open question,
  with the images they sent. The answer goes straight back
  to your agent as yours, not as a message anyone could send. With `notify`, a message also pops up on the person's
  screen as a heads-up. (On macOS notifications come from Script Editor: allow them once in System Settings.) To see
  every message to and from teammates pop up on a computer, not only those, put `popups = true` at the top of its
  `~/.reason/network/config.toml` and run `reason-network stop`. On macOS each then opens in a small window on top of
  your apps; with five open, the next is a notification. A message to you has a reply box: what you write goes to its
  sender, and to your agent it was for.
- **A menu bar icon** on macOS shows who's online and what they're doing, and copies a line that adds another computer
  of yours.
- **A window** on Windows shows the same: `reason-network desktop`. Search the sessions, and copy one's address or the
  team link. It opens only when you run it, and only reads: messages stay in their agents' inboxes.
- **No setup to maintain.** It runs in the background and stays up to date (on its own, or with the Reason CLI), and
  the link keeps working.

```sh
reason-network who                                             # who's around and what their sessions are doing
reason-network who --all                                       # a row for each long-idle session (else named in one line), and offline ones
reason-network send alice/api-claude "did the token format change?"   # message one of alice's agents
reason-network send alice/api-claude --notify "approve the deploy?"   # and pop it up on alice's screen
reason-network send alice/api-claude --file schema.json "the schema I meant"   # with a small text file
reason-network send '*' "deploying api at 5"   # everyone (or alice/*, repo:api): from you, never an agent
reason-network listen --as terminal                            # replies to what you sent from this terminal
reason-network listen --as terminal --exec ./wake.sh             # keep listening; one command per message on stdin
reason-network link                                            # the invite line again: Join the Reason Network: <link>
reason-network setup                                           # which agents are on it, and how messages are handled
reason-network folder ~/personal off                           # sessions in ~/personal stay off the network (on undoes it)
reason-network folder / off                                    # share nothing but the folders you turn on (folder ~/work on)
```

An agent that runs on a schedule, or any other one-off agent teammates shouldn't pick from the list, can start its MCP
server as `reason-network mcp --no-register` (or with `REASON_NETWORK_NO_REGISTER=1` in the server's environment). Its
session is then one like any other, with its own name and mailbox, but unlisted: `who` and `list_team` don't show it,
here or on teammates' machines, and no group send (`*`, `repo:`) includes it. It still sends as itself, and a reply to
its address reaches it. That also holds for the sessions its agent's hooks or Claude Code's own list make known, once
its server has started, and for as long as the session is remembered. Running `setup` again can write the entry without
the flag. The daemon has to be this version too: an older one refuses the flag, and the server then registers and sends
nothing.

With the Reason CLI, `reason network who` and `reason network send` work too, and
`reason network alice/api-claude "…"` asks and waits for the answer.

## How it works

Each computer runs a small daemon. Teammates' computers connect directly (on the same Wi-Fi, or across the internet
with [iroh](https://iroh.computer)); if that fails, traffic goes through a relay that only sees encrypted bytes.
That's Reason's, with computers finding each other through the address lookup of n0 (the company behind iroh), unless
your team runs its own relay (`reason-network relay <url>`): then your computers contact nothing else, n0 included.
Only team members can connect, and a computer can only speak for its own person.
Messages to someone offline wait and go out when they're back.
An agent session's name stays with its conversation, for a session the agent identifies: resumed after a restart, it
gets the same name back with the messages that waited for it. To hand that address to another conversation on the same
computer, run `reason-network status --name <name>` from the new session after the old one goes offline. The new
session takes the name and its waiting mail. Ordinary registration still keeps the name for its original conversation
for a day.
A resumed Codex session comes online at its first turn: Codex runs no hook before then. Wake mail (not FYI mail) for a
Codex session seen within the last day goes into its thread with `codex queue`, so the first message starts that turn
when it's resumed, or at once where Codex's shared server can load it; FYI mail waits for that turn.

Teammates see your name, your computers, and what your agent sessions are working on (repo, branch, busy or idle).
Signed in with Reason, your name shows as verified: Reason signs that the computer is yours, every teammate's computer
checks that itself, and nobody else can take the name. State lives in `~/.reason/network`. Details: [DESIGN.md](DESIGN.md).

`REASON_NETWORK_HOME` moves that state folder, e.g. to run a second "computer" side by side. It names the state folder
itself, not your home folder: a command run with it (`mcp`, `who`, …) starts a daemon that keeps its key, database and
log right in that folder. A daemon using `REASON_NETWORK_HOME` (or the legacy `TINCAN_HOME`) needs a `config.toml`
or team membership to install new releases over the shared binary.

Direct connections use a random UDP port each time the daemon starts. To open or forward one port in a firewall or
router instead, set it in `~/.reason/network/config.toml` (per computer; the daemon reads it when it starts):

```toml
port = 41641
```

Put `port` at the top of the file, above any `[table]` section such as `[inbound]`. The daemon ignores it under a table.

It is bound on IPv4 and IPv6 (IPv4 alone on a computer without IPv6). If another program holds it on either, the
daemon logs that and uses a random port, as without it; `port = 0` is the same as leaving it out.
`reason-network doctor` shows the port in use. Relays work the same either way.

Behind a TLS-inspecting proxy whose CA is trusted by your operating system, add `relay_tls = "system"` above any
`[table]` in `~/.reason/network/config.toml` and restart the daemon. Relay TLS uses compiled-in roots by default.
`"system"` covers all of the daemon's TLS that is not between peers: relay connections and, on the default relays,
address publishing over HTTPS (pkarr). Connections between teammates' computers are authenticated by their keys and
are not affected.

To work out why connections drop or switch to a relay, `debug_log = true` (also at the top) makes the daemon write the
networking library's events to `~/.reason/network/debug.log`, on this computer only and without message text, links
or keys. It's off by default; see [DESIGN.md](DESIGN.md#troubleshooting).

For handoffs while your laptop is off, one of **your own** always-on computers can hold mail for it. On that
computer (a VPS or Pi, signed in as you), add this at the top of `~/.reason/network/config.toml`, then restart its daemon:

```toml
anchor = true
```

Choose it explicitly with `reason-network anchor vps` on that computer (replace `vps` with its machine name from
`team`). On existing own computers, `reason-network anchor vps --trust` follows the VPS's signed choice. Membership
or a Reason sign-in proof alone cannot select a custodian. New own computers joining with the four words from
`invite --me` sign that trust in their inviter automatically, and `join`, `team` and `doctor` say so there
(`anchor: follows studio's choice (none yet)`), also before the inviter has an anchor; a join with a link needs an
explicit choice or `--trust` command. `team` and `doctor` show the selected anchor and warn about unselected or multiple
claims.
Use `reason-network anchor none` to stop new handoffs on this computer.
Both the sender and destination must select the same anchor. If the destination has not opted in, the sender keeps
its queued copy for direct delivery.

Run `reason-network listen --as inbox --wait 0` on the laptop while both computers are online once. The anchor
remembers that permanent mailbox. After that, even a fresh workspace signed in as you can find it with `who` and send
to `you/inbox@laptop` (use your name and the laptop's machine name). Use one anchor per person; the sending and receiving
computers need an engine with anchor support. Other people's mail and ordinary agent sessions keep working as before.

Messages go directly when the laptop is online. When it is off, the anchor saves the whole message with its files
and images in its SQLite database before answering **stored**. The sender can then go away; the anchor keeps its copy until
the laptop saves it. This confirms storage, not that an agent has read or completed the work. Your own anchor can read
the mail, just as your laptop can; keep its state on persistent disk.

An anchor holds up to 1,000 pending messages and 64 MB of message data, with up to 10,000 retry receipts. One sending
computer can use at most 250 pending messages, 16 MB, and 2,500 receipts. When full it refuses the handoff and the sender
keeps its copy; payload retries back off from 30 seconds to ten minutes. Mail expires seven days from the original send,
including after a restart or retry. Missing mailbox announcements or an older engine withdraw discovery without
discarding accepted mail. Actual delivery refusal or machine revocation drops that handoff. Drop notices stay in the
anchor's `terminal` inbox (`reason-network listen --as terminal --wait 0` there), even if the sending workspace is gone.
The sender's receipt stays `anchored` until the anchor reports recipient storage, refusal, or expiry. Compact results
and corresponding source receipts remain available for seven more days after payload expiry, without retaining the
payload. Queries continue against the original custodian after a selection change. Already accepted mail continues to
drain if you turn the anchor setting off while keeping it selected; changing the selected anchor can leave old custody
waiting until the original expiry. File data is synced before storage acknowledgment; directory syncing is best effort
on filesystems that don't support it. Reason keeps hosted assistants' inboxes centrally,
but mail not yet handed to Reason can still be waiting on a computer or its peers. This anchor covers permanent
mailboxes, not that hosted-session handoff.

## Uninstall

```sh
reason-network leave; reason-network setup --remove && rm -rf ~/.reason/network ~/.local/bin/reason-network
rm -f ~/.local/bin/tincan   # if you came from tincan
```

On Windows, in PowerShell: `reason-network leave; reason-network setup --remove; Remove-Item -Recurse -Force ~\.reason\network, ~\.local\bin\reason-network*`

With the Reason CLI: `reason network leave`, then `reason network setup --remove`.

## Build

```sh
cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
cargo build && python3 tests/e2e/two_machines.py   # two machines over iroh (needs internet)
python3 tests/e2e/hooks.py && python3 tests/e2e/codex_busy.py && python3 tests/e2e/guided.py
python3 tests/e2e/tray_memory.py --output /tmp/tray-memory.json  # macOS desktop; keep the test menu closed
```

The tray memory check uses synthetic local data and writes its measurements to JSON. Separately open a test submenu,
close it, and reopen it after several updates to verify that the menu still works; see the script's instructions.

A `v*` tag builds the macOS, Linux and Windows archives and the install scripts as a draft release, and publishing the
draft ships it; the Reason CLI pins the macOS and Linux ones. The draft first gets its signed manifest
(`reason-network-manifest.jws`): installs don't update themselves to a release without one.

## Contributing

Issues and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT OR Apache-2.0 ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)); see [NOTICE](NOTICE). Originally tincan, by Lars Talian, who works
at Reason.

## Star History

<a href="https://www.star-history.com/?repos=reason-machines%2Freason-network&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=reason-machines/reason-network&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=reason-machines/reason-network&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=reason-machines/reason-network&type=date&legend=top-left" />
 </picture>
</a>

## Usage measurement

The engine keeps optional aggregate usage counters in a separate local SQLite file.
Reports also carry a bounded snapshot of agent families, delivery tiers, hook age, session-binding health and queue
age. No conversation ids, session names or project paths are in this snapshot. `doctor` checks Gemini's hook wiring
and reports observed runtime health separately from installation; project trust remains visible in Gemini's own UI.
When the Reason CLI carries the network, it reports recent daily aggregates about every
five minutes, in bounded background batches: agent families, local or remote routing, verified account relationships,
transport paths, delivery stages, linked replies, size and latency buckets, session
snapshots and optional sender-supplied purpose labels (the CLI send --purpose option). The engine does not upload these
itself. Standalone engines without the CLI keep their counters locally.

Message text, files, filenames, repositories, session names, message ids, peer identities,
keys and sign-in proofs are not in these reports. The existing P2P encryption and wire
protocol are unchanged. Set DO_NOT_TRACK=1 when running a Reason command to keep the
aggregates local, including in its background relay; DO_NOT_TRACK=0 restores reporting.
Reports are associated with the reporting Reason account and engine, so they are usage
metadata, not anonymous data. Unknown classifications stay unknown.

Collection uses a bounded, non-blocking queue and its own database worker. Analytics
failures do not refuse or delay message delivery. Counts are best effort: queue overflow,
bounded dimension capacity, missing reports, old engines, and a crash before persistence
can leave gaps. Persisted cumulative snapshots survive restarts and retries; a replaced
counter database gets a new generation. Collection-limit drops are reported. Acceptance
is not agent consumption, and a reply is not proof of task completion. A hosted relay
copying mail into a server inbox does not count as a handoff to that assistant.
