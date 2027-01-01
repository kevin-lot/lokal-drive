# 0012. One status for all the readers

- Date: 2027-01-01
- Status: accepted

## Context

The events task (decision [0003](0003-change-signals.md)) made the `Status` for D-Bus. Then it woke
the tray and the notifications with no data. Each one read the store and the reports again.

- Two readers could show two states.
- When the store could not be read, the tray showed "all sent".
- systemd got its text from the poll. The text stayed old until the next poll.
- Five places had their own rule for the link to Google. Some of them did not know all its states.

## Decision

- Only the events task publishes the `Status`, and only when it is different from the last one.
- It publishes in a `watch` channel. A reader of the state is a `Task` with a receiver. The readers
  are the signal on D-Bus, the tray, the notifications and the text of systemd.
- A reader knows no store, no uploader and no keeper.
- `Status::link()` and `Status::attention()` are in `lokaldrive-api`. The daemon, the command and
  the window use them. Each one has only its own words.
- The `Status` also tells that a restart waits for too long (`restart_waits`).
- When the local state cannot be read, the daemon stops at once (decision
  [0011](0011-restart-of-a-daemon-that-cannot-continue.md)).

## Other options

- **A trait for the readers.** The receiver of tokio is already the interface that they share.
- **The last published `Status` as the answer of the D-Bus method `Status`.** It can be 2 seconds
  old. A command that comes just after a change must see this change.

## Consequences

- A new reader is a new `Task` with a receiver. The events task does not change.
- A slow reader does not delay the others. It gets only the last state.
- What a reader needs must be in the `Status`. A field there is also on D-Bus: an older version
  ignores it, and a field is hard to remove.
