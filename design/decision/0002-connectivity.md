# 0002. One connectivity state, and waits that follow it

- Date: 2026-12-06
- Status: accepted
- Pull request: [#10](https://github.com/kevin-lot/lokal-drive/pull/10)

## Context

Lokal Drive has three parts that send requests to Drive:

- The uploader sends the local changes.
- The keeper downloads the kept files.
- The poll reads the change log of Drive.

Before this decision:

- A failed upload started again from the first byte. This was also true for a large file.
- Four parts tried again, each with its own schedule:
  - the client of Drive: 2 or 6 tries;
  - the poll: its interval;
  - the uploader: every 60 seconds;
  - the keeper: every 60 seconds.
- These parts did not share the state of the network.
- When the network came back, the uploads waited for one minute at most.

Small corrections did not solve these problems. Each correction added a new delay or a new
special case.

## Decision

### One state of the network

- `Connectivity` (`lokaldrive-core`) holds one state for the daemon: online or offline.
- Each request to Drive goes through `DriveClient::send_once`. The token request and the upload
  requests also go through it.
- Thus each request sets the state.

`Error::reach` reads the result of a request:

| Result of the request | State |
| --- | --- |
| An answer from Google. An error answer is also an answer. | Online |
| No answer | Offline |
| A connection that stops during the answer | Offline |
| An error of a local file (`LocalRead`) | No change |
| An error of the login | No change |

### The waits

After a pass, the uploader and the keeper call `Connectivity::wait_for_retry`. The pass gives
the type of its failures (`PassFailures`).

| Failures of the pass | Wait before the next pass |
| --- | --- |
| None | A wake-up: a local change, a pin, or a remote change. |
| The state is offline now. | The return of the network, or a wake-up. |
| A request got no answer. The state is online again. | 10 seconds, or a wake-up. |
| Each failure got an answer. | 30 seconds. After each failed pass, two times longer, up to 15 minutes. |

- A loss of the network, then its return, during a wait also stops the wait.
- A local error of a pass is a failure with an answer. Examples: the database, a task that
  stops.
- When the state is offline, the poll comes every 10 seconds. It is the probe that sets the
  state to online again.
- When a different request sets the state to offline, the poll stops its wait. It probes
  immediately.

### The client of Drive

- `send_with` tries again after these errors, 6 tries at most:
  - a rate limit: 429, or 403 with a rate-limit reason;
  - a server error: 5xx.
- `send_with` does not try again a request without an answer. The loops above wait for the
  network.
- `send_with` does not send again after 501 or 505. The server gives the same answer to a new
  try.
- 501 and 505 stay transient errors. Thus the uploader tries again later.

### The resumable uploads

- A file larger than 5 MB uses a resumable session of Drive.
- After a failure that permits a new try, the session stays in memory.
- The next try asks Drive for the number of bytes that it has. Then it sends only the
  remaining bytes.
- The key of a session is the method, the URL, the metadata and the path of the file.
- A session is used again only when these conditions are true:
  - the file has the same length;
  - the file has the same time of change;
  - the session is younger than 6 days. Drive keeps a session for one week.
- The sessions are not on the disk. The address of a session is sufficient to write the file.
  Thus the address is a credential.
- After a restart of Lokal Drive, an upload starts again from the first byte.

### The reads of the applications

- An application can read a file that is not on this device.
- Drive can fail to answer before the first data. Then the read tries again every 2 seconds,
  for 15 seconds at most.
- A loss of the network during the download stops the read immediately. A new try starts again
  from the first byte.

## Other options

| Option | Why we did not choose it |
| --- | --- |
| A fixed delay of 30 or 60 seconds | The network can come back at any time. The delay is too long after a short loss. It is too short for a failure that stays. |
| The sessions on the disk, to continue after a restart | The address of a session is a credential. The disk of the cache is not a store for secrets. |
| Tries in the client for each request | Each call is slow when the state is offline. Each part still waits on its own. |

## Consequences

- One component tells if Drive is available. The status, the uploader, the keeper and the poll
  use it.
- A new request to Drive must go through `send_once` or `send_with`. If not, it does not set
  the state of the network.
- A new loop that tries again after failures must call `wait_for_retry` with the type of its
  failures.
- A new error type must tell `Error::reach` if Google answered.
