# 2. One connectivity state, and waits that follow it

- Date: 2026-12-06
- Status: accepted
- Pull request: [#10](https://github.com/kevin-lot/lokal-drive/pull/10)

## Context

Lokal Drive sends local changes to Drive (the uploader) and downloads the kept files (the
keeper). It also reads the change log of Drive (the poll). Before this decision:

- An upload that failed started again from the first byte, also for a large file.
- Four parts tried again on their own schedule: the client of Drive (2 or 6 tries), the
  poll (its interval), the uploader (every 60 seconds) and the keeper (every 60 seconds).
- These parts did not share what they knew about the network. When the network came back,
  the uploads waited up to one minute.

Small fixes did not solve these problems. Each fix added a new delay or a new special case.

## Decision

### One state of the network

- `Connectivity` (`lokaldrive-core`) holds one state for the daemon: online or offline.
- Each request to Drive goes through `DriveClient::send_once`. The token request and the
  upload requests go through it too. Thus each request sets the state.
- `Error::reach` reads the result of a request:
  - an answer from Google, also an error answer: online;
  - no answer, or a connection cut during the answer: offline;
  - an error of a local file (`LocalRead`) or of the login: no change.

### The waits

After a pass, the uploader and the keeper call `Connectivity::wait_for_retry`. The pass
gives the kind of its failures (`PassFailures`):

| Failures of the pass | Wait before the next pass |
| --- | --- |
| None | A wake-up (a local change, a pin, a remote change). |
| Offline now | The return of the network, or a wake-up. |
| A request without answer, online again | 10 seconds, or a wake-up. |
| Each failure had an answer | 30 seconds, then twice as long after each failed pass, up to 15 minutes. |

A loss and a return of the network during a wait also end the wait.

- While offline, the poll comes every 10 seconds. It is the probe that sets online again.
- When a request elsewhere sets offline, the poll stops its wait and probes at once.
- A local error of a pass (the database, a task that stops) is a failure with an answer.

### The client of Drive

- `send_with` tries again a rate limit (429, or 403 with a rate-limit reason) and a server
  error (5xx), up to 6 tries. It does not try again a request without answer: the loops
  above wait for the network.
- It does not send a 501 or a 505 again: the server gives the same answer to a new try.
  These errors stay transient, so the uploader tries again later.

### The resumable uploads

- A file larger than 5 MB uses a resumable session of Drive.
- After a failure that is worth a new try, the session stays in memory. The next try asks
  Drive how many bytes it has, and sends only the rest.
- The key of a session is the method, the URL, the metadata and the path of the file.
- A session is used again only if the file has the same length and the same time of change,
  and if the session is younger than 6 days. Drive keeps a session for one week.
- The sessions are not written to disk. The address of a session is enough to write the
  file, so it is a credential. Thus a restart of Lokal Drive starts the upload again.

### The reads of the applications

- An application can read a file that is not on this device. If Drive does not answer before
  the first data, the read tries again every 2 seconds, for 15 seconds at most.
- A loss of the network during the download stops the read at once. A new try would start
  again from the first byte.

## Other options

- **Tries in the client for each request.** They make each call slow while offline, and
  each part still waits on its own. Rejected.
- **A fixed retry delay of 30 or 60 seconds.** The network can come back at any time. A
  fixed delay is too long after a short loss, and too short for a failure that stays.
  Rejected.
- **The sessions on disk, to continue after a restart.** The address of a session is a
  credential, and the disk of the cache is not a store for secrets. Rejected for now.

## Consequences

- One place tells whether Drive can be reached: the status, the uploader, the keeper and
  the poll use it.
- A new request to Drive must go through `send_once` or `send_with`. Else it does not set
  the state of the network.
- A new loop that tries again after failures must call `wait_for_retry` with the kind of
  its failures.
- A new error type must tell `Error::reach` whether Google answered.
