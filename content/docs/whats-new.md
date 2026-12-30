+++
title = "What's new"
weight = 20
aliases = ["docs/whats-new.html"]
+++
The latest releases, with credits. Every release, with its downloads and full
changelog, is on GitHub:
[releases](https://github.com/eriknihlen/OpenAC/releases) (the Rust client
from 0.2.0 on, and the C# client up to 0.1.33). The Rust client's releases
before 0.2.0 are at
[openac-rust releases](https://github.com/eriknihlen/openac-rust/releases).
The entries below 0.2.0 cover both clients, as they were maintained side by
side until then.

## OpenAC (Rust) 0.2.33 (2026-12-30)

- A character logged in for more than a day no longer slowly loses its
  movement: the client's movement clock added up the time in a number too
  coarse for long sessions, so after one to four days, depending on the frame
  rate, jumps stopped leaving the ground and the server was no longer told
  where the character went. It keeps its pace now however long the session is
  ([#402](https://github.com/eriknihlen/OpenAC/pull/402)). Code by eriknihlen
  and Claude.
- Particle effects had the same fault in a window: after a day or more they
  froze and piled up in memory. They age and end on time now
  ([#403](https://github.com/eriknihlen/OpenAC/pull/403)). Code by eriknihlen
  and Claude.
- The game's mouse cursor can be made larger (up to 300 %) and given another
  colour: Options, Configuration, Interface, "Cursor Size" and "Cursor Color"
  ([#400](https://github.com/eriknihlen/OpenAC/pull/400)). Code by Ketock.

## OpenAC (Rust) 0.2.32 (2026-12-25)

- A client uses less of the processor, above all with plugins and many
  enchantments: the enchantments' effect on attributes, skills and vitals is
  worked out when they change, not at every look, and what the other clients on
  the computer report is no longer copied at every look. Ten clients without a
  window used about 15 % less in a test
  ([#397](https://github.com/eriknihlen/OpenAC/pull/397)). Code by eriknihlen
  and Claude.
- Clients on the same computer share one copy of a plugin's compiled code in
  memory instead of each keeping its own: in the same test about 50 MB less per
  client ([#397](https://github.com/eriknihlen/OpenAC/pull/397)). Code by
  eriknihlen and Claude.
- After a plugin or client update one client has the plugins compiled, in a
  short-lived process of its own, and the others use the result. Before, every
  client compiled them all at once and kept the memory that took until it was
  restarted. The first start of this version compiles each plugin once more
  ([#398](https://github.com/eriknihlen/OpenAC/pull/398),
  [#399](https://github.com/eriknihlen/OpenAC/pull/399)). Code by eriknihlen
  and Claude.
- A launcher that stays open for days no longer gets slower: it keeps the
  newest 50 ended sessions in its list, and each account's newest. Log folders
  stay ([#396](https://github.com/eriknihlen/OpenAC/pull/396)). Code by
  eriknihlen and Claude.
- The launcher's Play selected starts only the clients that are ready, and the
  button says how many those are. Its errors scroll within a few lines, and a
  button clears them ([#393](https://github.com/eriknihlen/OpenAC/pull/393)).
  Code by Kolossos.

## OpenAC (Rust) 0.2.31 (2026-12-22)

- The launcher's console works like the game's chat box: a menu picks the
  channel, Up and Down bring back earlier lines, a click on a name starts a
  tell, and Enter keeps the cursor in the field. The Console button is now
  beside Options on characters that run without a window
  ([#389](https://github.com/eriknihlen/OpenAC/pull/389)). Code by Kolossos.
- The console's window no longer grows while it says a line was not sent. Code
  by eriknihlen and Claude.
- The launcher's header shows the client's version again, above the launcher's
  ([#391](https://github.com/eriknihlen/OpenAC/pull/391)). Code by Kolossos.
- A launcher that had a newer release unzipped over it can update itself again
  ([#388](https://github.com/eriknihlen/OpenAC/pull/388)). A launcher that
  already says its files do not match its install record needs its
  `launcher.install.json` deleted once, or a fresh folder. Code by Kolossos.
- Plugin API 1.21: a plugin's list can act on a right click on a row. MossTank
  0.8.18 uses it: a left click selects, a right click removes. Plugins built for
  older API versions behave as before. Code by eriknihlen and Claude.
- Playing over a remote link: both ends must run 0.2.31.

## OpenAC (Rust) 0.2.30 (2026-12-21)

- Linux with an NVIDIA card: a client gives all its GPU memory back when its
  game window closes. Since 0.2.28 it held on to 60 to 85 MB, because giving
  it back had made the graphics driver hang on some machines. That hang did
  not come back in about 190 window closes on three machines. If it does, the
  character plays on, the client has to be restarted to open its window
  again, and its log now names the card, the driver and how long the window
  and the computer had been on
  ([#347](https://github.com/eriknihlen/OpenAC/issues/347), which stays open).
  Code by eriknihlen and Claude, report by Kolossos.

## OpenAC (Rust) 0.2.29 (2026-12-21)

- Plugin API 1.20: a plugin's text box can keep the cursor after Enter, so
  you can type line after line without clicking back into it. MossTank's
  Monster Rules window uses it. Plugins built for older API versions behave
  as before. Code by eriknihlen and Claude.
- Right-clicking a row in a plugin's list now selects that row and tells the
  plugin which row it was, so its context menu acts on the row you clicked.
  Code by eriknihlen and Claude.

## OpenAC (Rust) 0.2.28 (2026-12-19)

- A monster that died and went out of range no longer leaves an invisible
  obstacle behind, which a character or a bot could get stuck on until it
  logged in again ([#379](https://github.com/eriknihlen/OpenAC/issues/379)).
  Code and report by Kolossos.
- A walk no longer waits for, or goes around, other players the character
  passes through anyway, so a group in a narrow corridor does not use up its
  tries ([#362](https://github.com/eriknihlen/OpenAC/issues/362)). Code and
  report by Kolossos.
- When your character's player killer status changes while you play, it
  bumps into, or passes through, other players by the new status at once,
  not only after the next login
  ([#373](https://github.com/eriknihlen/OpenAC/issues/373)). Code and report
  by Kolossos.
- Linux with an NVIDIA card: a game window opens again on a client that had
  one closed, where a hang in the graphics driver could make that need a
  restart of the client. The client keeps some GPU memory for it after a
  window closes ([#347](https://github.com/eriknihlen/OpenAC/issues/347),
  which stays open until it has run on the affected driver). Code and report
  by Kolossos.

## OpenAC (Rust) 0.2.27 (2026-12-17)

- A launcher that runs for days keeps starting clients. Every client that
  ended left one connection to it open in the launcher, and on Linux the
  launcher in the end could start no more ("too many open files"),
  soonest after a long server outage, when every client is started again
  and again ([#384](https://github.com/eriknihlen/OpenAC/issues/384)).

## OpenAC (Rust) 0.2.26 (2026-12-16)

- Let an AI play: an AI on your computer, such as Claude Code, can start
  your clients and play in them. It is off until you tick **Allow AI agent**
  in the launcher's settings, you choose how much it may do, nothing outside
  your computer can reach it, and every action it takes is written to a file.
  Check your server's rules first. How to set it up:
  [Let an AI play](@/docs/ai-agent.md).
- `/train <skill>` and `/raise attr|vital|skill <name> [ranks]` at the
  console train a skill or raise a stat without the character window, at the
  game's own prices.
- A walk that gets blocked says why: the creature or object, the wall, or
  the server putting the character back
  ([#361](https://github.com/eriknihlen/OpenAC/issues/361)). Code and report by Kolossos.
- The launcher says how a client ended, such as "killed by SIGKILL (9)", and
  writes it to `client-exit.txt` beside the client's log
  ([#354](https://github.com/eriknihlen/OpenAC/issues/354)). Code and report by Kolossos.
- Linux: a client with a window is no longer killed a few minutes after its
  sound starts ([#353](https://github.com/eriknihlen/OpenAC/issues/353)), and the client and the launcher show their
  own icons on the desktop. Code and report by Kolossos.
- Closing a game window no longer freezes the client when the graphics
  driver hangs; the session plays on
  ([#347](https://github.com/eriknihlen/OpenAC/issues/347), which stays open until it has run on the affected
  driver). Code and report by Kolossos.
- Plugin API 1.18 and 1.19: a plugin can train skills and raise stats at the
  game's prices, sees what blocked a walk, and is told when the server
  refused a trade or an item move, or when the client did not send one. A
  refusal without an error code used to look like a success. Plugins built
  for older API versions load as before.

## OpenAC (Rust) 0.2.25 (2026-12-08)

- More in the client log, to find out why the server sometimes stops
  answering a character's movement
  ([#339](https://github.com/eriknihlen/OpenAC/issues/339)): each time the
  server tells the character to walk somewhere (such as to a monster it
  attacks) and whether the character did, with repeats folded into one
  line; long falls; and in the "server could not find the player" report,
  the time of day, where the server last had the character and how far
  that is from where the client has it, and the server's last orders.
- Nothing else changes: no new plugin API, and plugins behave as before.

## OpenAC (Rust) 0.2.24 (2026-12-07)

- Plugin API 1.17: a plugin can read an object's icon underlay (the
  backdrop behind its icon, such as a rare's) for objects the character
  does not carry too, such as an item another player offers in a trade.
  [DoThingsBot](https://github.com/eriknihlen/openac-dothingsbot) 0.1.5
  uses it to turn down a customer's rare while its rare timer runs, as
  the original did.
- Plugins built for older API versions load and behave as before.

## OpenAC (Rust) 0.2.23 (2026-12-05)

- Plugin API 1.16, made for the new
  [DoThingsBot](https://github.com/eriknihlen/openac-dothingsbot) plugin
  (trevis's tinker, buff, craft and portal bot, ported to OpenAC). A plugin
  can now:
  - ask another player for a trade, and hear every step of it: an item
    taken back or refused, its own acceptance, an acceptance withdrawn or
    cleared, the trade completed, who cleared it, and why the server
    closed it;
  - see how long each of the character's enchantments lasts in all, and
    who cast it;
  - read the yes/no question the server has open (such as the craft
    success question) and answer it;
  - stop the character the way the stop key does;
  - add lines to the end of a saved file, and see when a saved file last
    changed.
- A trade acceptance that comes again after an item was refused (an
  attuned item) now reaches plugins; before, the second one was lost.
- Plugins built for older API versions load and behave as before.

## OpenAC (Rust) 0.2.22 (2026-12-04)

- A headless client no longer tells the server it moved while it is still
  in portal space after a teleport, a recall or a death's respawn. It now
  sends that message when it arrives, just before it says the teleport is
  over. With 0.2.21, bots could be "lost" by the server after a recall,
  until they logged in again.
- The game window opens where it was when it last closed: the same size
  and position, and maximized if it was. A position on a monitor that is
  no longer connected is ignored. Fullscreen opens as before. Code by
  PeterSoder.
- Plugin API 1.15: a plugin can send a tell to an object by its id
  (`chat_tell_object`), the way the chat window tells a picked target. NPCs
  such as the spell professors only hear a tell sent that way. Plugins
  built for older API versions load as before.

## OpenAC (Rust) 0.2.21 (2026-11-29)

- A headless client (one without a window) now comes out of a teleport,
  a recall or a death's respawn at the same moment a windowed client does,
  at the end of the portal animation (about 6.6 seconds), instead of about
  0.2 seconds after it began. Bots now tell the server their teleport is
  over when a normal client would, which should stop characters being
  "lost" by the server after a recall.
- A headless login waits for the same portal animation time too.

## OpenAC (Rust) 0.2.20 (2026-11-28)

- On some graphics cards, roads and the ground patches around them were
  drawn as streaky, flickering noise. The ground now picks its textures
  the same way on every graphics card.

## OpenAC (Rust) 0.2.19 (2026-11-26)

- Plugins are no longer stopped as stuck when the disk is slow, such as
  during a backup. Time a plugin spends waiting for the client to read or
  save its files no longer counts against its 10-second limit, up to
  50 seconds per call. A file read or save that takes a second or more is
  written to the client log.
- New client log lines for characters left at 0 health after a death
  recall: refused health updates, when the client reports a teleport
  arrival, and a warning if health is still 0 half a minute after
  arriving.

## OpenAC (Rust) 0.2.18 (2026-11-25)

- The plugin engine is updated to wasmtime 48.0.10, keeping our fix for
  the Windows memory leak in plugin calls.
- Plugin text patterns (regular expressions) use fancy-regex 0.20, which
  fixes several wrong matches in rare patterns and accepts long
  look-behinds, as .NET does.

## OpenAC (Rust) 0.2.17 (2026-11-25)

- Bots on the same computer that share their health with each other (for
  a healer bot such as MossTank's helper) no longer see a stuck value. A
  reading older than 15 seconds is dropped, and every client keeps sending
  its health while another wants it. Update every client on a computer,
  then close them all once, so the shared hub restarts with the new rules.
- Library updates.

## OpenAC (Rust) 0.2.16 (2026-11-21)

- Logging in no longer fails on one lost packet: the client asks the
  server again every 2 seconds, for up to 40 seconds, as the original
  client did. Before, it asked once and gave up after 10 seconds.
- Entering the world waits up to 110 seconds before giving up, as the
  original client did.
- When your trade partner cancels, the trade window stays open, emptied,
  until you close it, as in the original client. The accept message now
  carries what the original sends.
- Trees and rocks that stand at an angle now lean the way the original
  client draws them, and you bump into them where you see them.
- "Automatic degrades" now really lowers or raises the detail with your
  frame rate. Before, it hardly ever moved.
- The client sends a keep-alive every 110 seconds, as the original did, and
  ignores stray packets that do not belong to its connection.
- Using a vendor whose window is already open tells plugins the vendor
  opened again, so an auto-vendor run (MossTank) can start again without
  walking away first. Code by Johan Lundberg.
- A few rare server messages are now read correctly: older house guest
  lists, and very long text.
- Launcher: the Settings gear draws again (code by David Smith), the
  "Added" tick on plugins draws, and a rare false "A client update is in
  progress" is fixed.
- Many smaller bug fixes and behavior corrections to match the original
  client.

## OpenAC (Rust) 0.2.15 (2026-11-19)

- The character you just logged off stays highlighted on the character
  list, as in the original client. Before, the list went back to its first
  character. Code by Johan Lundberg.
- Plugin API 1.14, by David Smith:
  - A plugin can paint its own pictures (a name plate, a bar, text in its
    own font, its own images) and hang them over objects or at places in the
    world, at one size or shrinking with distance, hidden behind walls if it
    asks.
  - A plugin can read the screen's size and every registered window, place
    windows, and hold windows out of sight without changing what the player
    saved.
- When the server stops answering your moves, the client log now says where
  the character was over the last moments, to help find out why.
- The plugin engine is updated to wasmtime 48.0.9, which brings two security
  fixes; the launcher's window library is updated too.

## OpenAC (Rust) 0.2.14 (2026-11-17)

- A Yes/No question from the server that times out is now answered "No",
  as the original client did. Before, the server sent no new Yes/No
  question until you logged in again, so a character that missed one (an
  NPC's "would you like to exchange ...?") could not finish that NPC's
  exchange for the rest of the session.

## OpenAC (Rust) 0.2.13 (2026-11-16)

- A new diagnostic, off unless you set `OPENAC_PROBE_OBJECTS=1`: the client
  log gets a line whenever an object in the world (a monster, a portal, a
  statue, an item on the ground) is created, sent again, deleted by the
  server, or forgotten by the client after 25 s out of range, with where
  it was, where your character was and how far apart they were. This is
  to find out why a bot sometimes can't find an object right next to it
  until it logs in again.

## OpenAC (Rust) 0.2.12 (2026-11-16)

- When the client shows a combat mode the server never confirmed (it asked
  for magic, say, and no answer came), the client log now says so after
  5 s, with the combat-mode events that led there. Seen on bots right
  after a death: the character stood at the lifestone, waiting for a mode
  the server never sent.
- The client log's combat-mode history keeps an event that repeats only
  once, with how many times and until when. A plugin asking again many
  times a second no longer pushes the events that matter out of it.

## OpenAC (Rust) 0.2.11 (2026-11-14)

- The remote window's relay address and secret are now shared by every
  client of an install: type `/remoteac url` and `/remoteac secret` once,
  on any of them, and `/remoteac enable` on each one that should connect.
  In 0.2.10 every character kept its own, and many clients told the same
  commands at once (several bots at the same time) could lose each other's
  settings or answer "cannot be written". Set the address and the secret
  again once after updating.

## OpenAC (Rust) 0.2.10 (2026-11-14)

- A session can now be shown and played in a web browser, through a relay
  you run: the client's own windows (vitals, chat, inventory, spell bars,
  plugin windows) over the 3D world, with the keyboard and mouse once you
  take control. It is off unless you set it up. Turn it on in the session
  with `/remoteac url "wss://..."`, `/remoteac secret "<token>"` and
  `/remoteac enable`; `/remoteac status` says whether the relay link is up
  and a browser attached, and `/remoteac disable` lets the browser go while
  the game plays on. The token is never shown, written to the chat or
  recalled with the up arrow, and each character keeps its own. See
  `sessions[].remote` in the launch options.
- Plugins can ship their own art as WebP images (lossy, lossless, with
  transparency; an animation shows its first frame): plugin API 1.13. Code
  by David Smith (#313).
- A close request from outside the client (such as `taskkill` without
  `/F`) while no game window is open no longer leaves the client unable to
  exit once its session has ended.

## OpenAC (Rust) 0.2.9 (2026-11-13)

- A spell the server keeps refusing is now written to the client log once,
  then as one count a minute, instead of the same line several times a
  second. A stuck caster used to fill the log so fast that everything
  written before the trouble began was rotated away.
- When the server answers a spell your character casts at itself with
  "target not found" (the server has lost track of the character, which
  then stands still until it logs in again), the client writes the
  positions it sent and received in the last two minutes to its log, at
  most once every ten minutes. This is to find out why it happens.

## OpenAC (Rust) 0.2.8 (2026-11-12)

- A weapon with a Left-hand Tether now goes into the off-hand when you
  double-click it or use its hotkey, instead of replacing the weapon in your
  main hand. Whatever holds the off-hand slot goes to your pack first, as
  when you drop a weapon on that slot.

## OpenAC (Rust) 0.2.7 (2026-11-12)

- A session that stays in portal space for more than 60 seconds is now
  ended and logs in again, instead of sitting there with an empty window
  while the server still holds the character.
- A plugin that uses a weapon or wand the character isn't holding, with no
  target, now wields it, as a double-click does; a held one is put back in
  the pack. This makes MossTank's way out of a stuck combat stance work: it
  wields a wand to reset the stance.

## OpenAC (Rust) 0.2.6 (2026-11-11)

- Navigation lines (auto-walk routes, `/nav route`, `/nav grid`) no longer
  show through terrain, buildings and characters: whatever stands in front
  of them hides them, and route lines follow the ground. *(code by Johan
  Lundberg)*
- When a combat-mode change is stuck, the client log now also lists the
  combat-mode events that led up to it, to help explain a character stuck
  in a combat stance.
- The Intel Mac download is now built on an Apple-silicon Mac. Its release
  checks run it through Rosetta when the build machine has it.

## OpenAC (Rust) 0.2.5 (2026-11-10)

- When a combat-mode change has to wait on the character's body for 5
  seconds or more, the client log now says why: the stance and motion it is
  waiting behind, and which condition isn't met. It helps explain a character
  stuck in a combat stance. Nothing changes in how the game plays.

## OpenAC (Rust) 0.2.4 (2026-11-10)

- The launcher no longer gets stuck on "update is already Staged": pressing
  Update again finishes the update, and an update that fails before
  anything changed opens the launcher as it was and says why. While a client
  is running, the launcher shows that the update waits instead of a pop-up.
- The launcher checks plugins against the plugin API of the client you have
  installed, so a new plugin API version needs only a client update, not a
  launcher update.
- New characters wear the clothing colours you picked. The client sent a
  colour's place in the list where the server expects the colour itself, so
  the dye came out different.
- Creating a character with `/create` console commands no longer hangs: like
  the creation window, it starts from a random character, so no part is left
  unchosen. *(code by fartwhif)*
- The client no longer crashes when its window is squeezed to one pixel.
  *(code by fartwhif)*
- Walking routes name a point indoors only when it stands on a room's floor
  or its stairs, so a route over a cellar is no longer taken for the cellar.
  *(code by David Smith)*
- Plugin route lines follow dips in the ground, and floors and stairs
  indoors. *(code by David Smith)*
- Plugin API 1.12: a bow or crossbow aiming check can use the launcher's
  real arrow speed, plugins can draw canvases inside their own windows, and
  a canvas can be resized. *(code by David Smith)*

## OpenAC (Rust) 0.2.3 (2026-11-09)

- A corpse or chest that disappeared just as it was opened stayed open for
  the rest of the session, and a looting plugin waiting for it to close
  stood still (seen for hours). The client now closes it when its object is
  gone.
- The cursor no longer turns busy while plugins appraise items in the
  background; as in retail, only your own appraisals show it.
- Plugins see the items your packs list as soon as you log in, before the
  server has described each of them.
- "Update now" in the launcher no longer fails with "The handle is invalid"
  after the launcher has started a client.
- A search pattern typed into a plugin can no longer stall it.
- Plugin API 1.10: every enchantment on the character, and right-aligned
  list columns in plugin markup.
- Plugin API 1.11: the selection event says who changed the selection (the
  client, a key, the mouse or a plugin).

## OpenAC (Rust) 0.2.2 (2026-11-08)

- Sir Bellas, the Neftet golems and other long fights no longer turn
  invisible and unselectable after about 30 seconds. MossTank was removing
  them as "ghost monsters" because the client never told it the monster's
  health was still being reported.
- The barber window opens, and the look you choose is applied when you
  press Accept.
- Objects that spin or turn see-through in their animations now do so.
- Some textures draw at the right detail.
- Objects the server deletes or changes in quick succession no longer go
  missing or linger.
- The client handles more kinds of server updates to item and character
  properties, and applies them in the right order.
- Being booted or banned from the server ends the session right away.
- The slopes you can walk on match retail exactly.
- The high-res dat file is optional.
- Plugin API 1.9: a creature's appraisal profile (health, attributes,
  stamina and mana, and which of them are enchanted) in its item
  properties. *(code by David Smith)*

## OpenAC (Rust) 0.2.1 (2026-11-06)

- Monsters, players and the tall rock pillars in Neftet no longer vanish
  from some camera angles, which made the Burning Sands and Dust Golems
  look like invisible attackers that could not be selected.
  *(reported by Kolossos)*
- On a bad connection, a lost chat line or action now comes back within a
  few seconds instead of waiting for your next action.
  *(reported by Chuck Dudley)*
- Teleporting right after entering the world no longer sends your old
  position to the server, which logged it as a speed warning.
  *(reported by Chuck Dudley)*

## OpenAC (Rust) 0.2.0 (2026-11-05)

The Rust client is now released from this repository, the
[OpenAC repository](https://github.com/eriknihlen/OpenAC), and is simply
OpenAC from here on.

- **The C# client is retired.** Its last release is
  [v0.1.33](https://github.com/eriknihlen/OpenAC/releases/tag/v0.1.33), and its
  code is kept on the
  [`deprecated` branch](https://github.com/eriknihlen/OpenAC/tree/deprecated).
- **Intel Macs:** a new `OpenAC-0.2.0-osx-x64.zip` download for Macs with an
  Intel processor (macOS 14 or later), beside the Apple silicon one.
- **Launchers move over by themselves.** A launcher from 0.1.12 on finds this
  release in its new home and updates from there. An older launcher updates
  to 0.1.12 first, then moves over the same way.
- **New players:** download the launcher for your platform; it fetches the
  client. It can import your Thwarg launcher setup, and your VirindiTank and
  UtilityBelt settings once MossTank is installed.
- **Issues:** this repository's
  [issues](https://github.com/eriknihlen/OpenAC/issues) now track the Rust
  client.
- **The site** covers the Rust client only. Plugins write against the
  `openac-plugin` SDK at this repository; the old address keeps working for
  pinned revisions.

## OpenAC (C#) 0.1.33 (2026-11-05)

The last release of the C# client. **OpenAC (C#) is retired**: the Rust
client, OpenAC for Rust, replaces it. Get it from the
[Rust client page](@/docs/rust-client.md).

- The launcher shows the retirement notice at all times, with a **Get the
  Rust client** button that opens
  <https://eriknihlen.github.io/OpenAC/docs/rust-client.html>.
- The launcher gets no more updates. A launcher updating from 0.1.32 still
  installs the 0.1.33 client, and a new install gets it too; after that,
  **Check for updates** says "This client is retired; it gets no more
  updates."
- Plugins keep working: they still install and update from the plugin list.

## openac-rust 0.1.12 (2026-11-05)

Logon commands now belong to characters. The first start moves each
account's commands to the character it launches (the first character when it
starts at the character screen) and says where each went; commands left on an
account no longer run. The old profile file is kept as it was.

**New**

- **Keep checked clients running:** checked accounts with a character chosen
  start when the launcher opens, and a client that crashes or exits starts
  again after 30 seconds (was 3 minutes). The setting and the delay are
  saved. A Stop keeps a client down until you press Play.
- **Stop all** stops every running client at once.
- **Search** the account list by account or character name.
- **Import from the Thwarg launcher:** servers, accounts, characters, profiles
  and each character's logon commands.
- **Profiles for characters:** put a character in a profile from its options;
  choosing the profile switches each account to its character. Create and
  delete profiles with **Profiles…**.
- **Logon commands per character** (`###character` in the logon commands
  editor).
- **A quieter console:** a headless client's console shows chat, the status
  box and your own commands; tick **Verbose** for everything.
- **Plugins:** a new release of an installed plugin shows within 30 seconds,
  without Refresh list; installing a plugin turns it on for every account and
  character.

**Fixed**

- The launcher no longer updates itself for a release that only changes the
  client.
- A plugin's fellowship roster now lists fellows out of sight (in another
  area, still loading after a portal, hidden) too. *(bug by Johan Lundberg)*
- MossTank 0.6.7: `vitae[]` and `/ub vitae` read the real vitae, and a death
  no longer recasts every bane and item spell. *(Johan Lundberg)*

This launcher also follows the client to its next home: when releases move to
the OpenAC repository, it updates from there by itself.

## openac-rust 0.1.11 (2026-11-04)

**New**

- **Plugins that work together** (plugin API 1.7 and 1.8): a plugin can offer
  a named service that other plugins call and get an answer from, and can
  follow another plugin's status values as they change. Limits on size and
  time keep one plugin from holding up the game. *(David Smith)*
- **Several plugins from one GitHub repository:** each plugin tags its own
  releases, and an optional index lists them; Discover, Add from URL and the
  update check find plugins by their id, and Add from URL asks which one to
  add. *(David Smith)*
- **Position log** for debugging (`OPENAC_POSITION_LOG=1`): shows when a
  creature and the server's place for it drift apart; plugins can read the
  server's last position too. *(David Smith)*
- **More for plugins:** canvases hear the mouse hover and leave (1.6), and
  plugins can put items into an open chest and read the landscape's terrain
  and its map colours.
- **New plugins in Discover:** MudSort (inventory sorting), GoArrow (routes
  over walks, portals and recalls, with a Dereth map) and MossTank 0.6.5 with
  a Comps HUD, LootOwnDeathCorpse, material names in `/ub` commands and a
  Monster Weapon cell that cycles the Items page *(Johan Lundberg)*, and a
  route of one point that holds still instead of turning in circles.

**Fixed**

- A plugin's `/ub use` on a portal or object no longer fails at some
  distances and then never works for that object again: the server walks the
  character there.
- A plugin's walk that was stopped at the wrong moment no longer left the
  character running on. *(David Smith)*
- Walks through large areas plan much faster (one took 19.6 s, now 2.0 s).
- MudSort 0.1.0 did not load on 0.1.10; MudSort 0.1.1 needs 0.1.11.

Plugins built for API 1.0 to 1.7 keep loading unchanged.

## openac-rust 0.1.10 (2026-11-03)

Close every client before updating: the first start moves your files into a
new folder layout (logs by server, character and start time; each plugin's
data inside its own folder) and deletes logs older than 7 days.

**New**

- **Plugin dock** in place of the plugin shelf: on any screen edge, across or
  down, in three sizes; it closes to an icon, can peek open on hover, and its
  end is dragged to set how many plugins it shows. *(David Smith)*
- **Five more plugin themes:** Lavender Dusk, Ember, Bloodmoon, Glacier and
  Parchment (the first light one), with rounded, shadowed windows and new
  controls. *(David Smith)*
- **Landscape Detail Textures** (Options, off by default): the fine ground
  grit older clients repeated over the terrain.
- **Launcher:** says why a client ended, with the server's own message; shows
  a frozen client as "Not responding"; after a crash counts down 30 s until
  the character can log in again; keeps relaunching while the server
  answers; closes over running clients with progress.
- Every session keeps its own folder with the client's full output and each
  plugin's log.
- Using something says "Using the …" or "Approaching …", and a locked chest
  says it is locked.
- **Plugin API 1.5:** plugin fonts, light and dark colours and image files in
  markup, dock icons (1.4); every reachable cell of a dungeon with its walking
  distance, faster path previews, and cells' doorways, bounds and floor
  height (1.5). *(David Smith)*

**Fixed**

- Long farming sessions no longer grow by hundreds of MB of recoloured
  textures. *(reported by LiamWestray)*
- An examined spell shows foci and infusions among its components and marks
  the ones you don't carry; special chests show their contents once
  unlocked; the chase camera stops at rising ground instead of bouncing over
  it. *(reported by Rumpadump)*
- Dropping your main pack on a vendor sells what's in it and never your spell
  foci.
- Changing an option no longer puts back other settings, such as the plugin
  dock's place, after a restart.

## OpenAC 0.1.32 (2026-10-31)

Brings OpenAC level with openac-rust 0.1.9, except texture detail applying at
once and plugins drawing in the world.

**New**

- **UI Scale:** the interface at 50% to 300%, under Display beside Potato
  Mode; it applies when you let go of the slider. *(mightbemyname)*
- **Modern mouse turning** and **both mouse buttons run forward**: opt-in
  camera options; off by default. *(mightbemyname)*
- The window title names your character and shows readable statistics, and a
  window opened onto a running session comes to the front.
  *(reported by Rumpadump)*

**Fixed**

- Decorations that should not be selectable can't be clicked, cycled to with
  the selection keys or seen on the radar. *(David Smith, reported by
  Rumpadump)*
- Allegiance members show as squares on the radar. *(reported by Rumpadump)*
- Dragging out of the salvage window, a vendor's sell list or the house
  window no longer drops the item on the ground. *(David Smith, reported by
  Rumpadump)*
- Items on the ground drag into the inventory or onto the hotbar.
  *(reported by David Smith)*
- A newly identified Aetheria moves to the top-left slot of its pack.
  *(reported by Rumpadump)*
- A vendor keeps its tab and its row's scroll when the shop refreshes after a
  purchase. *(reported by Rumpadump)*
- Character creation: the face and clothes choices zoom the preview, and
  Gearknight and Olthoi colours stay picked. *(David Smith, reported by
  Rumpadump)*
- Long text in the game's own windows wraps and starts at its first line
  (the profession help in character creation, for one).
  *(reported by Rumpadump)*
- The default camera sits as far back as in the original game; clicking the
  chat window no longer stops a run. *(reported by Rumpadump)*
- Buffs and debuffs add up in the attribute, vital and skill panels as in the
  original game, including spells the client doesn't know.
  *(reported by evantaylor)*
- Maximum health counts Enlightenment.
- A chest you unlock stops reading as locked.

## openac-rust 0.1.9 (2026-10-31)

**New**

- **UI Scale:** Options → Display, 50–300 %. *(mightbemyname)*
- **Modern mouse turning:** Options → Camera. Your character turns with the
  camera, and both mouse buttons run forward. *(mightbemyname)*
- **Plugins can draw in the world:** markers, lines, triangles, icons and
  ground shapes (plugin API 1.3). *(David Smith)*
- Ctrl+drag works on plugin canvases. *(David Smith)*
- The window title shows your character's name and labelled stats, and
  `/window` brings it to the front. *(reported by Rumpadump)*

**Fixed**

- Buying from a vendor keeps the shop list's scroll position and tab;
  allegiance members show as boxes on the radar; texture detail and Potato
  Mode apply at once; long text in character creation wraps and starts at the
  top; the camera resets to its default after relogging.
  *(reported by Rumpadump)*
- Health no longer shows above its maximum on enlightened characters.

## openac-rust 0.1.8 (2026-10-30)

**New**

- **macOS downloads (Apple silicon, macOS 14 or later):** `OpenAC.app`,
  sized right and sharp on Retina screens. The first time, allow it under
  System Settings → Privacy & Security → Open Anyway. *(David Smith)*

**Fixed**

- Decorations that should not be selectable can't be clicked, cycled to or
  seen on the radar. *(David Smith, reported by Rumpadump)*
- Dragging out of the salvage window or a vendor's sell list no longer drops
  the item on the ground. *(David Smith, reported by Rumpadump)*
- Items on the ground drag into the inventory or onto the hotbar.
  *(reported by David Smith)*
- Character creation: the face and clothes choices zoom the preview, and
  Gearknight and Olthoi colours stay picked. *(David Smith, reported by
  Rumpadump)*
- Picking up an item into a stack shows the stack's count; the examination
  window fits large creatures; the default camera sits as far back as in the
  original game; clicking the chat window no longer stops a run; a newly
  identified Aetheria moves to the top-left slot of its pack.
  *(reported by Rumpadump)*
- Buffs and debuffs add up in the attribute and skill panels as in the
  original game. *(reported by evantaylor)*

## openac-rust 0.1.7 (2026-10-29)

- **macOS (Apple silicon):** the client builds and plays on Macs with Apple
  silicon, drawing natively through Metal. There are no Mac downloads yet;
  build it from source. *(David Smith)*

## OpenAC 0.1.31 (2026-10-29)

**New**

- **Chess:** use a chess board in the world to play in the Game Center,
  against players or the server's AI; also from headless sessions and
  plugins. *(David Smith)*
- **Plugin icons from files:** plugin windows can show their own PNG and JPEG
  images. *(David Smith)*
- **Plugins** can read what a house hook accepts. *(David Smith)*

**Fixed**

- No more getting stuck in portal space after a portal into another area.
  *(David Smith, reported by Rumpadump)*
- House hooks open with a single item slot; container windows size to their
  capacity. *(David Smith)*
- Players you teleport to are shown holding their weapon or tool.
  *(David Smith)*
- Screenshots work on Retina and other high-DPI screens. *(David Smith)*
- Inventory: the main pack on the toolbar shows how full it is, packs drag
  with one press, items stack when dropped on a pack, the window refreshes
  when you switch characters, and drops find room in the pack you have open.
  *(reported by Rumpadump)*
- Character info shows correct grades; choosing a face takes off headgear;
  locked sliders fill correctly. *(reported by Rumpadump)*
- The standing long jump is sent correctly, and the stop key stops a run.
  *(reported by Rumpadump)*
- The examination window's stat rows stretch with the window.
  *(reported by Rumpadump)*
- Fullscreen works on Wayland. *(reported by Rumpadump)*
- Items lying on the ground stay put instead of hovering.
  *(reported by jhendy717)*
- Ethereal and static objects collide correctly.

## openac-rust 0.1.6 (2026-10-29)

**New**

- **Chess** in the Game Center, also from headless sessions and plugins.
  *(from OpenAC, David Smith)*
- **Plugin icons from files** (PNG and JPEG). *(from OpenAC, David Smith)*
- **Plugin API 1.2:** plugins can read what a house hook accepts. Existing
  plugins keep working without a rebuild.

**Fixed** *(reported by Rumpadump unless noted)*

- Fullscreen works on Wayland, and the screen stays awake in fullscreen on
  Linux.
- No more blur when moving: the player and camera move smoothly.
- Jumping: the charge stays ready, and the stop key keeps it.
- Doors and stairs no longer disappear.
- The map view isn't hidden by fog.
- Character creation sliders and face choice work; character info grades are
  correct.
- Inventory: pack fill on the toolbar, one-press pack drags, stacks join on
  drop, the inventory refreshes on relog, and drops find room in the open
  pack.
- Non-humanoid corpses and large treasure piles can be looted.
- Corpse and salvage items show their material name; salvage clicks work.
- The examination window updates, follows your selection, rewraps its text
  and stretches its stat rows.
- Spell and spell-component lists fill their window. *(spell components:
  reported by jhendy717)*
- Tells go to the selected player, not local chat.
- Respawned tokens fall instead of hovering. *(reported by jhendy717)*
- House hooks show a single slot; container windows size to their capacity.
- Ctrl+V no longer types a "v"; Escape keeps held keys; the combat power
  slider follows the mouse.
- Indoor objects without collision data collide correctly; objects and
  buildings draw out to the full near distance.

## Thanks

To David Smith for the code, and to Rumpadump and jhendy717 for the bug
reports.
