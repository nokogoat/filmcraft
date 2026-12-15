# Live collaboration (prototype)

Several people edit one project at the same time, each in their own FilmCraft. This is a prototype
on a branch, not a FilmCraft feature: it has been tried between instances on one machine, and its
limits are listed [below](#limits). Do not use it for work you cannot lose.

## What it does

- **One project, several people.** Every change to the project reaches everyone, undo included.
  Undo takes back your own last change and leaves the others' alone.
- **Who is doing what.** In the Timeline you see the others' pointer, the clips they have selected
  and their playhead (hidden while they play).
- **A clip someone works on is theirs.** Selecting a clip holds it: for the others it is dimmed,
  framed in that person's colour, and cannot be selected or changed until they let go.
  An edit of yours that would change it (a clip dropped onto it, a ripple that would shift it) is
  refused at once, before it shows: the Timeline says who is working on the clip, for a few
  seconds, and frames it. Their clip stays held while they work: three seconds after their last
  click or key press it is free again, still selected at theirs, and theirs once more when they go
  on, unless someone took it up meanwhile.
- **A drag you can watch.** While someone drags or trims a clip, the others see where it would
  land. The project changes when they drop it.
- **The same media for everyone.** Whoever adds a file sends it to the room; the others fetch what
  they lack.
- **A lost connection comes back by itself.** FilmCraft notices within a few seconds, says so over
  the Timeline, and tries again for two minutes. Meanwhile you go on editing; your changes are
  sent when the connection is back, on top of what the others did.

## Try it

```bash
cargo build --release -p filmcraft -p filmcraft-relay
```

`filmcraft-relay` is the room. It must be beside `filmcraft` (it is, in `target/release/`); the
Linux packages do not carry it yet.

**Whoever has the project** opens it and chooses **File ▸ Share Project…**. FilmCraft proposes this
computer's address and a new key, opens the room there, and shows an **invitation**, also copied
to the clipboard:

```
filmcraft://192.168.1.20:9900#3f9c…
```

**Everyone else** chooses **File ▸ Join a Project…** and pastes the invitation. FilmCraft asks first
what to do with unsaved changes of the project open there. From a terminal, `filmcraft
'filmcraft://192.168.1.20:9900#3f9c…'` does the same.

The invitation is the address of the room and its key: anyone who has it can change the project.
The room opened this way closes a minute and a half after everyone has left: until then it keeps
the project for whoever lost the connection. The others must be able to reach the address in it,
which is the case on the same network.

**Everyone needs the same version of FilmCraft** as whoever shared the project. The room refuses
anyone else and says which version the project is shared from: two versions do not read a project
the same way, and their copies would drift apart without anyone seeing it.

### Without the forms

```bash
# the room, kept open until it is stopped
FILMCRAFT_COLLAB_KEY=choose-a-key filmcraft-relay --port 9900

FILMCRAFT_COLLAB_KEY=choose-a-key filmcraft --collab-host 127.0.0.1:9900 --collab-name Ada project.fcproj
FILMCRAFT_COLLAB_KEY=choose-a-key filmcraft --collab-join 127.0.0.1:9900 --collab-name Lin --empty
```

The commands are `file.shareProject` and `file.joinProject`; `collab.status` says whether the
session is in a room.

## How it works

Commands are unchanged. After each one the engine compares the project with the last shared
document and sends the difference, addressed by the id of each clip, track or marker. The room
(`filmcraft-relay`) puts every change in one order, refuses one that would break the project or
touch a clip someone else holds, and sends it to everyone. Each person sees the confirmed document
with their own unconfirmed changes on top.

Each program sends the room a line every two seconds, whatever else it sends, and the room
answers: a connection that says nothing for eight seconds is lost, whether or not it closed.
The room lets go of a connection that is silent for twenty. On a new connection the program says
which room it was in and the last change it applied; the room it was in sends what it missed, and
the program then sends again the changes the room never ordered.

The room writes each change to a journal on its disk before it tells anyone the change is in; a
change it cannot write is refused. A relay that ends without warning and is started again reads the
journal and is the same room: nobody loses a change that was confirmed, whoever comes back first.
For a room opened from Share Project the journal is `collab-room-<port>.journal` in FilmCraft's data
folder, and for `filmcraft-relay` started by hand `filmcraft-relay/room-<port>.journal` in the
account's state folder (`--journal FILE` says otherwise). It holds the project, readable by that
account only, and is removed when the room closes.

A room opened from Share Project writes what it does and when (who joins, each change it orders,
each one it refuses and why) to `collab-room.log` in FilmCraft's `Logs` folder, on the computer that shared
the project. A change that was not applied is also in FilmCraft's own log there.

| Where | What |
|---|---|
| `crates/collab` | patches, replica, room, messages, the invitation (no I/O) |
| `crates/engine/src/collab.rs` | sending and receiving, ids in a range per person, undo, holds, media |
| `apps/filmcraft-relay` | the room and its media store |
| `apps/filmcraft/src/collab_net.rs` | the connection, the file transfers, opening a room on this computer |
| `crates/ui-egui/src/panels/collab_share.rs` | File ▸ Share Project… and File ▸ Join a Project… |
| `crates/ui-egui/src/panels/timeline/presence.rs` | what the Timeline draws of the others |

## Limits

Use it with people you trust, on a network you trust.

- The connection to the room is plain TCP: anyone on the path can read and change the project, the
  media files and the room key. Do not put a room on the open internet.
- An invitation is the room's address and its key in one line: send it the way you would send a
  password. Given to the program as an argument, it shows in the machine's process list to the
  other accounts of that machine.
- A room opened from File ▸ Share Project… with an address other than this machine's own loopback
  listens on every network interface of the machine, and so always has a key.
- Everyone who has the room key can change the whole project, fetch its media files and put a
  file in the room's store. A media file is checked by its size and both of its ends, not by its
  whole content.
- The room has no limit on how much a person sends (changes, connections, media files up to
  16 GiB each) and none on how many times a key is tried: someone in it, or anyone who reaches the
  port before giving the key, can slow it down or fill its disk. `filmcraft-relay` refuses to
  listen beyond this machine without a room key (`FILMCRAFT_COLLAB_KEY`).
- A change that arrives from the room is checked less than a project file opened from disk.
- A minute and a half after the last person leaves, the shared document and its journal are gone
  unless someone saved the project. Sharing a project at the same address starts a new room: a
  journal left there is not read.
- Nothing says who saves the project: people who save to the same file replace each other's, and
  an older copy can replace a newer one.
- Whether someone still works on what they have selected is seen from the Timeline panel: while
  that panel is not shown at theirs, their clips stay held or free as they were when it was last
  shown.
- Someone who comes back after a lost connection is someone new to the room: the others see them
  leave and join, and what they held was free meanwhile. A change made without a connection is
  sent later, so it can find the clip changed by someone else: the room refuses it then, as it
  refuses any change, and the Timeline says so.
- The room remembers the latest 4096 changes. Someone who missed more is sent the whole project:
  their unsent changes go on top of it and their undo history is emptied. A room that is gone is
  opened again only by the program that opened it. If its journal is gone too, it starts from the
  project of whoever comes back first, and a change only the others had is lost.
- After two minutes without a connection, collaboration stops for that person; the project stays
  open as it is there.
- A list of effects, of keyframes or of a bin's children is sent whole: when two people change the
  same list at once, the later change replaces the earlier one.
- Sharing media files has been tried with small files, on one machine.

What it does hold to: a participant's files are sent to the room only for media that participant
brought into the project; a file fetched from the room is written only inside FilmCraft's own
`collab-media` folder; nothing of the room is sent anywhere but to the relay you named.
