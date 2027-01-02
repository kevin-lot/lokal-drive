# 0014. One table for each side, and a queue of changes between them

- Date: 2027-01-02
- Status: accepted

This decision replaces the part "One write point in the store" of
[0003](0003-change-signals.md), and its rule on `write_nodes`.

## Context

The table `nodes` had 29 columns. One row held what this device shows and what Drive has. When the two
were different, one of them was lost:

- A move here replaced the folder that the item has on Drive. Thus the deletion of this folder could go
  first. Then the file went to the Drive trash too, and it was lost on this device.
- A deletion removed the row. Nothing knew any more what was below a deleted folder.
- A new item had a false Drive ID. Each reader had to know it.
- Two folders that changed places could go to Drive in the wrong order.
- Flags (`dirty_content`, `local_only`, `ignored`…) could have values with no meaning together.

## Decision

### The tables

| Table | One row for | Owner in the code |
|---|---|---|
| `drive_entry` | the last state that Drive gave of an item | `DriveEntries` |
| `local_entry` | an item that the folder shows | `LocalEntries` |
| `cache_entry` | a content on the disk | `CacheEntries` |
| `pending_change` | an action of the user that Drive does not have yet | `PendingChanges` |
| `excluded_entry` | an item that is not sent: desktop trash, temporary name | `ExcludedEntries` |
| `sync_state` | the account (one row) | `SyncState` |

- Only its owner writes a table. `Tables` has the owners for one transaction.
- `UserActions` does what the user does in the folder. `DriveStates` applies what Drive gives. They
  call the owners.
- `Node` is a view: what a reader sees of an item, from all the tables.
- The database checks the links between the tables (`foreign_keys`), and the columns of each action.

### The changes

- An action and its `pending_change` are in the same transaction.
- The app never compares the two sides to find a change. An absence is not a deletion: only a change
  `delete` sends an item to the Drive trash.
- A change stays until Drive accepts it. A new action on the same item takes the place of the old one.
- The query gives only the changes that are ready:

| Change | It waits for |
|---|---|
| `create` | its folder on Drive |
| `upload` | the end of the writes |
| `move` | the creation or the move of each folder above its new place |
| `delete` | each move of an item that Drive still has below the folder |

- The change of an excluded item is not sent, so no move waits for its move. A deletion does not wait
  for an excluded file, because its content is here. It waits for an excluded folder: what the folder
  has can be only on Drive.
- The deletion of a folder takes what Drive has in it, so an item below has no deletion of its own. This
  is not true below an item that leaves the folder first.
- When a move has an item whose state is in doubt, its folder on Drive is not known. All the deletions
  wait until the next poll reads the item.

### The journal

The owners write with `Journal::write`. It notes the inode of each row for the signals of the daemon.
`CacheEntries::touch` stays out of it: a time of access changes no state. The effective pin is not in a
table, so `UserActions::note_kept` notes the items below a folder whose pin changes.

### The upgrade

The file goes to the schema 11 in one transaction. Before it, the daemon copies the file to
`state.db.schema-<version>`: an older version of Lokal Drive cannot read the new file.

## Other options

| Option | Why we did not choose it |
|---|---|
| More columns in `nodes` | The row still mixes the two sides, and each flag makes more cases. |
| One table for each action | They have the same life, and the order between them needs one queue. |
| A difference of the two sides, in place of a queue | It cannot tell a deletion from an item that is not here yet. |
| The order of arrival | A change that comes first can need a later one. |
| A state "ready" in the table | Each action would have to compute it again for other items. |

## Consequences

- A new column goes to the table of the side that it describes, and its owner writes it.
- New code that changes an item goes in `UserActions` or in `DriveStates`, and into the test of the
  journal.
- A new action is a new value of `action`, with its columns in the `CHECK` and its rule in a query of
  `PendingChanges`.
- The columns `attempts` and `error` are not used yet. They are for the next step: a change that fails
  and does not stop the other ones.
- The copy of the old file stays on the disk. The user can delete it.
