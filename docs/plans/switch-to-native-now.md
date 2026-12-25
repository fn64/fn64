# Proposal: switch to the native version now

Status: proposal only. Nothing here is built. Card #1077 stops at this page.

**Problem.** A game is compiled before it starts, unless the player chooses
Play on Dynamic While Building. Then the build finishes while they are in the
game, which still runs on the dynamic engine. Today the drawer offers "Restart in Native".
That boots the game from its title screen and loses unsaved progress.

**Proposal.** When the running game's build is ready, the drawer offers "Switch
to native version". One press does this:

1. Save the session to a new one-use file, `states/<rom>/handoff.fn64state`.
   The four slots and the Undo history stay as they are.
2. Read the file back and check it. On any failure, say why and keep playing.
3. Flush the player's saves and relaunch, as the restart path does now, with a
   flag naming the handoff file.
4. The native process boots, loads the file before the first frame is shown,
   and deletes it once the load has succeeded.

**Why it should work.** A saved session is the state of the machine, not of the
engine, and both engines boot through the same catalog lane
([save states](../DESIGN.md)). Relaunching into a finished build already works.

**What must be proven first.** No test loads a state saved by the dynamic engine
in a native process. That test comes before any UI: save, load natively, then
compare RDRAM and guest time field by field, as the existing 120-field replay
test does. A mismatch ends this proposal.

**If it goes wrong.** If the native process cannot load the file, it relaunches
once with `--no-native` and the same file. If that also fails, the file is kept
and the player is told where it is.

**Not offered** in a match, or where save states are unavailable. There the
drawer keeps "Restart in Native".

**Decisions needed.** Whether the switch is only ever a button (recommended) or
can also happen by itself, for example when the player opens the menu. How long
a pause is acceptable: the relaunch time has not been measured.
