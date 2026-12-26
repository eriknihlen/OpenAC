+++
title = "Let an AI play"
weight = 15
+++
An AI on your computer, such as Claude Code, can use the OpenAC launcher and
play in the game clients it starts: you tell it what you want in plain words,
and it starts a character, looks around, fights, loots, trades and talks. It
is off until you turn it on, and nothing outside your computer can reach it.

Check the rules of the server you play on first: many allow no unattended
play.

## Turn it on

1. In the launcher, open **Settings** (the gear) and tick **Allow AI agent**.
2. Choose how much it may do, in the launcher and in the game (below).
3. Press **Copy** and run the copied line in a terminal. It looks like this:

   ```text
   claude mcp add openac -- "C:\...\app\client\openac.exe" agent-mcp
   ```

   Another AI client that speaks the Model Context Protocol is set up with
   the same program and `agent-mcp` as its argument.
4. Start Claude Code and ask, for example: *Which of my characters are
   running? Start Example Character and tell me where she stands.*

The launcher must be running. Clients that already ran when you ticked the
box must be restarted before the AI can play in them.

## What to ask

Plain words are enough; the AI finds the right actions. For example:

- *What is my character carrying that a vendor would buy? Sell it.*
- *Look at what is around me, and tell me which of it is dangerous.*
- *Tell me when somebody sends me a tell, and what they said.*
- *Which skill can I afford to raise? Tell me the price before you do it.*
- *Start all the clients I have checked and tell me if one does not come up.*

An AI thinks for a few seconds between actions, which is slow for a fight. If
the MossTank plugin is installed, the AI can hand it the fighting, healing,
buffing and looting, and decide what to do next itself; GoArrow does the same
for travelling:

- *Hunt here with MossTank until my pack is full, then stop.*
- *Travel to Holtburg with GoArrow.*

You install both from the launcher's plugin list.

## What it may do

| In the launcher | |
|---|---|
| **read** | sees your clients, accounts, plugins, settings and the launcher's log; never a password |
| **act** | also starts, stops and restarts clients, opens and closes their windows, and connects to them |
| **manage** | also adds, changes and removes servers and accounts, installs and removes plugins, changes settings and installs updates |

| In the game | |
|---|---|
| **read** | sees the game: your character, what is around it, chat |
| **act** | also plays: moves, fights, casts, loots, buys and sells, answers questions, speaks |
| **command** | also types any line into the chat box: client commands, plugin commands, server commands |

Your logon commands can be changed only with **manage** in the launcher and
**command** in the game.

The choice for the launcher holds at once. The choice for the game holds for
clients started from then on.

Before it removes an account, a server or a plugin, and before a plugin is
installed, the launcher answers the AI with what would happen and does
nothing; only a second call that confirms it goes ahead. The AI is told to ask
you in between, but it is the AI that calls: leave **manage** off unless you
need it. Whatever you give it, the AI's own program asks you before it uses
a tool, unless you told it not to.

Through this, no saved password can be read or sent to another server: the AI
cannot move a server that has accounts, and a server it adds starts with none.
Look at a server's address before you add an account to one the AI made. An AI
that may also read your files is another matter: the launcher keeps passwords
in plain text in its settings folder.

A password you dictate to the AI goes into the launcher and never comes out
again, but it does pass through the AI. Type passwords into the launcher's own
window if you would rather not.

## Stop it

- Tell the AI to stop: `stop` ends what the character is doing.
- Type `/agent pause` in the game window's chat or at the console: the AI may
  look and stop things, but do nothing else, until you type `/agent resume`.
  A plugin it started, such as MossTank, goes on; stop that one yourself.
- Press **Stop** or **Stop all** in the launcher. It also ends a restart the
  AI began, and the client stays down.
- Untick **Allow AI agent**: the launcher ends every connection at once and
  forgets the token. An AI already playing in a client keeps that one
  connection until the client ends, so stop the client too.

## What it did

Every action, done or refused, is one line in a file. The launcher's is
`launcher-agent-audit.jsonl` in `logs/launcher`, and the clients' is
`agent-audit.jsonl` in `logs` (Settings, Logs, **Open folder**). Passwords and
tokens are never in them.

## More

[Launch options](@/docs/launch-options.md#the-agent-bridge) describes the
endpoints behind this, for writing a program of your own.
