# 0015. A worker for each queue, and failures with a reason

- Date: 2027-01-02
- Status: accepted

This decision replaces the part "The waits" of [0002](0002-connectivity.md), and its rule on
`wait_for_retry`. It gives the use of the columns `attempts` and `error` of
[0014](0014-one-table-for-each-side.md).

## Context

The uploader worked in passes: all the folders, then all the contents, the moves and the deletions.
The keeper of the kept files had a pass too. Each pass waited for the end of its list:

- A small document waited for the end of the upload of a video, also when a place was free.
- After one failure, all the changes waited for the delay of the pass.
- A change that Drive refuses for good was sent again at each pass, for ever. The user saw the text of
  Google, in English, and could do nothing.

## Decision

### The worker

- `Worker<W>` does the jobs of a queue. A free place takes the oldest job that can start.
- The interface `Work` gives the jobs, does one job, and counts a failure. It has two cases:

| Case | Queue | Places | Where the failures are |
|---|---|---|---|
| `UploadWork` | `pending_change` | 8 | `attempts` and `error` in the table |
| `KeepWork` | the kept files whose content is not here | 4 | in memory: a restart tries again |

- One item has one job at a time.
- The contents above 16 MB take half of the places at most. Thus a small job does not wait for them.
- The worker reads the queue again when its known jobs are done. After a change, the uploader waits for
  2 seconds first, and the keeper does not wait.
- Just before its request, a job is checked again in the store: a deletion must not go when a file left
  its folder since the reading.
- A deletion waits for each request at work that uses the item or something in the folder (`InUse`): the
  store knows a new place only after the answer. Without an answer, it waits for the next request.
- An item of Drive has one request at a time. After an atomic save, the change of the new entry waits for
  the request of the old one: Drive keeps the last content that it gets.
- The deletions wait for 2 seconds with no new deletion. Thus the safety limit counts them all.

### The changes

Each action is a type with one method, `Change::send`: `Creation`, `ContentUpload`, `Move`, `Deletion`.
A change that becomes another one only records it: the copy of a conflict, or a file that Drive does not
have any more, is then a creation that takes its turn.

### The failures

A `RemoteCause` becomes a `FailureReason`. Its `Scope` tells what stops:

| Reason | What stops | Next try |
|---|---|---|
| no network | all the jobs | the return of the network, or 10 seconds if it is already back |
| the login, a rate limit, the database | all the jobs | 30 seconds, then two times longer, up to 15 minutes |
| Drive is full | the contents. The folders, the moves and the deletions go. | one content every 15 minutes |
| no right, a limit of the folder | the item | none: the user must act |
| a local file, another device at the same time | the item | 30 seconds, then two times longer. At the 8th failure, none. |
| any other error of Drive | see below | see below |

An error such as 500 does not tell if the problem is the item or Drive. The other jobs tell it:

- Another job passes: the failure counts for the item.
- Another job fails too: Drive has the problem. All the jobs stop for some time, and nothing counts.
- No other job goes: the item tries again later and later, and nothing counts.

### What the user sees

- The name of the item, the reason in their language, and the number of the changes that wait for it.
- The button *Try again* of the window, and `lokaldrive retry`, set all the failures to zero.
- A new action on an item starts it again without its failures.

`Status` has two new fields, `send_failures` and `download_failures`. The fields before them had another
format: with a new name, a window and a daemon of two versions still read each other.

## Other options

| Option | Why we did not choose it |
|---|---|
| Passes with a shorter list | A large file still holds the end of its pass. |
| A queue for each kind of change | The order between the kinds would need a rule in each queue. |
| Count each failure for the item | A problem of Drive of some hours would give up all the changes. |
| Stop all after one error 500 | One bad file would stop all the others. |
| The failures of the kept files in the database | Nothing is lost when they go again after a restart. |

## Consequences

- A new thing to do in a queue is a new `Work`. It has no loop and no delay of its own.
- A new action is a new type of `Change`. The worker does not change.
- A new error of Drive with its own meaning is a new `RemoteCause`: the compiler then asks for its
  reason, its scope and its text.
- A change that Drive refuses for good stays in the list. The user can try again, but not abandon it.
- `Connectivity::wait_for_retry` stays for a request that is alone, such as the quota.
