# Security audit

Severity: critical, high, medium, low, info. Status: fixed, not fixed, not confirmed, not proven
by a test (a fact confirms it).

## Audit 1 (2026-12-03)

A first audit of race conditions, then of 8 domains. Each fix has a test that failed before
it, or facts for the settings.

| Domain | Fixes |
|---|---|
| Race conditions | 2dd8769 (a download wrote over a truncated file), 7249d2f (eviction of a file open for writing), f63fc76 (the full resync applied an old listing), 80d152a (downloads of deleted or freed files), ced3ea6 (the deletion confirmation covered more than the user saw) |
| Data from Drive | 0ec970b (a folder moved into its subfolder froze the mount), eb8a621 (markup in notifications), ac9e450 (control characters in the terminal) |
| D-Bus | 692ece2 ("Delete for good" out of the trash) |
| Secrets | 2de6c55 (the `upload_id` in error messages) |
| FUSE and files | 8289ecf (cache and state open to other users) |
| Network | 7f265f5 (transfers stopped after 2 minutes), bc86f7b (a byte range that the server ignored) |
| Local files and install | none |
| Build and CI | cf5392a (git commands of the agent), 9bd439f (actions pinned by SHA), 8d34554 (the `signing` environment), 3b88a70 (one agent, GAW, read only); rulesets on `main` and on the `v*` tags (GitHub settings) |
| Robustness | 15905f1 (a config key that is not a table), 71ddfc7 (token lifetime) |

## Audit 2 (2026-12-04)

Only what is new since audit 1: the checks learned from the audits of Podkast and lite-lsp,
and the leads that stayed open. The code of IPC, local secrets, files and commands did not
change since audit 1: it is not audited again.

Threat model: the assets are the Google token, the contents of the files and their integrity,
the Drive account, the users of the signed dnf and apt repositories, and the machine. The
attackers, the most probable first: a compromised dependency (crate, action, downloaded tool),
a person who shares files with the user, a program of the user's session, another user of the
machine, the network.

### Domain 1: CI and supply chain

#### Checked and safe

- **Caches of the dependency agent**: the agent job of the GAW lock file has `cache-mode: read`:
  GitHub refuses any cache save from it. Also, `jdx/mise-action` at the pinned SHA (v5.5.0)
  saves its cache right after the install of the tools (`cache_save_post` is `false`), before
  the later steps run. The code of the crates cannot get into a cache that the CI or the
  `sign` job restores.
- **`GH_AW_CI_TRIGGER_TOKEN`**: only the step "Process Safe Outputs" of the separate job gets
  it, never the agent job (lock file, line 2451).
- **Secrets in the history**: 102 commits, all branches, searched for the formats of GitHub,
  Google, Anthropic, AWS and Slack tokens, private keys, and values given to
  `client_secret`, `refresh_token` and `password`. No secret. The 3 matches are code
  (`client_secret.trim()`, `refresh_token.clone()`).
- **Downloads of the build**: `cargo-deb` has a pinned version and a SHA-256 check; `rustup`
  comes over TLS and checks the components against its signed manifest; mise checks the
  signatures of the tools when the registry gives them (`aqua.cosign`, `aqua.slsa`).
- **Signed repositories**: the published RPMs are signed (RSA/SHA512, key
  `B5464AE1D501C2CD`), and `lokaldrive.repo` sets `gpgcheck=1` and `repo_gpgcheck=1`. The apt
  source holds the key (`Signed-By`), and apt checks the signed `Release` file, which holds the
  checksums of the packages.

#### Findings

1. **`ci.yml` depends on the setting of the repository for its token** (low, fixed in f257fc4).
   `ci.yml` has no `permissions:` key. Its token is read only because the default of the
   repository is `read`. If this setting changes, the CI jobs, which run the build scripts of
   the crates, get a write token. Proof: a fact (`audit.yml` and `pages.yml` set
   `permissions:`, `ci.yml` does not). Fix: `permissions: contents: read` at the top of
   `ci.yml`.
2. **Container images of the CI pinned by tag** (info, fixed in 753fe42). `fedora:44`,
   `fedora:45`, `debian:stable`, `ubuntu:24.04` and `fedora:latest` came from the official
   registries over TLS, by tag. First kept as they were; then pinned by digest with finding 6,
   at the request of the user. `fedora:latest` is now `fedora:45`, the latest today.
3. **No `mise.lock`** (info, fixed in 75a9430). mise checked the signatures of the tools, but
   no file pinned their checksums. `mise.lock` now pins the version, URL and SHA-256 of the 4
   tools of mise.toml for linux-x64 (Rust: rustup checks its own manifest), and the dependency
   agent refreshes it.
4. **`GH_AW_CI_TRIGGER_TOKEN`, before you make it** (info). A personal token of the admin can
   bypass the rulesets of `main`. GAW uses it only to push an empty commit to the branch of its
   pull request, and the agent never sees it. Make it fine-grained: this repository only, with
   *Contents: Read and write* only. Without it, start the CI of the agent's pull requests by
   hand.

5. **The signing key goes into a container pinned by tag** (low, fixed in 21cf6ed). `mise-tasks/repo`
   signs the repositories in a container built `FROM docker.io/library/debian:stable`, and
   gives it `REPO_SIGNING_KEY` (`--env`). The packages of that image come from the Debian
   archive, which apt checks; the tag of Docker Hub is one more party to trust. A compromised
   image would get the key. Proof: a fact (`mise-tasks/repo`, the recipe and `--env
   REPO_SIGNING_KEY`). zizmor does not see it: the image is in a script. Fix: pin the image by
   its digest in `mise-tasks/repo`, and change the digest by hand from time to time.

6. **The packages are built in images pinned by tag** (low, fixed in 753fe42). Found after
   the report of this domain: finding 2 was read only for the CI, but `mise-tasks/package`
   builds the packages that the users install in `fedora:44`, `fedora:45` and `debian:stable`,
   by tag, and rustup compiles the program there. A moved tag would give a changed binary,
   then signed and installed by every user: the same case as finding 5. Proof: a fact
   (`mise-tasks/package`). Fix: all the images pinned by digest, with their date in a comment;
   `mise run package deb` built the packages with them.

#### zizmor 1.33.1

Pinned in `mise.toml`. `zizmor --offline .github/workflows/` gives 71 findings, 60 of them
suppressed by its defaults. The 11 others:

| zizmor | Where | Reading |
|---|---|---|
| `artipacked` (medium, low confidence), 7 times | the checkouts of `ci.yml`, `audit.yml`, `pages.yml` | The token stays in `.git/config`. No artifact holds `.git` (`packaging/out/*.rpm`, `*.deb`, `packaging/repo`), and no job pushes: no leak. Fixed in 92eaeec: `persist-credentials: false` removes the token from the reach of the build scripts of the crates. |
| `cache-poisoning` (high, low confidence) | `pages.yml`, `jdx/mise-action` of the `sign` job | Only the CI runs of `main` write this cache, right after the install; the agent cannot (see above). The job uses `install: false`: the cache is of no use there. Fixed in e9f5e78: `cache: false`. |
| `unpinned-images` (high) | the containers of `ci.yml` | Finding 2. Fixed in 753fe42, with the images that build the packages (finding 6). |
| `adhoc-packages` (low), 2 times | the GAW lock file | `npm install -g @anthropic-ai/claude-code@2.1.317`, written by `gh aw`, with a pinned version. Generated: not ours to change. |

After the fixes: 57 findings, 55 suppressed. Left: `adhoc-packages` (generated by `gh aw`).

#### Fixes

- f257fc4: `permissions: contents: read` in `ci.yml` (finding 1).
- 92eaeec: `persist-credentials: false` on the 7 checkouts (zizmor `artipacked`).
- e9f5e78: `cache: false` on the `jdx/mise-action` of the `sign` job (zizmor `cache-poisoning`).
- 21cf6ed: the signing image pinned by digest, and its update in `docs/maintainer.md`
  (finding 5).
- 753fe42: the images that build the packages and the images of the CI pinned by digest
  (findings 6 and 2).
- 75a9430: `mise.lock` (finding 3).

### Domain 2: isolation of errors

Can one bad item, or one failure, stop the work on the others?

#### Checked and safe

- **Upload** (`upload.rs`): each folder, file, rename and deletion is sent on its own. An
  error is recorded for its item (`record`, `report.failures`), and the pass goes on.
- **Pinned files** (`pins.rs`): one task for each download (`JoinSet`), with a failure
  recorded for each file.
- **Extreme items from Drive**: a probe applied 7 items to the store. A version of
  `i64::MAX`, a time thousands of years ahead, a folder that is its own parent, an empty ID, a
  name of 4 KB and the same ID twice in one batch all apply. Only a size above `i64::MAX`
  fails (finding 2).

#### Findings

1. **A full resync that fails stops the polling of changes** (medium, not proven by a test,
   fixed in fda5bcb). In `mount.rs`, `due` depends only on `last_full_sync`, which changes only after a
   success (lines 616-621), and `fetch_changes` gives back the result of `full_resync` with no
   other try (lines 352-357). While the full resync fails (offline, an error on one item, a
   store error), each cycle (15 s by default) lists the whole Drive again, and the change log is
   never read: the local folder stops getting the changes made on Drive. Proof: a fact (the
   code). A test needs the loop of the daemon. Fix: when the full resync fails, poll the
   changes in the same cycle, and try the full resync again only after a delay (one hour).
2. **One item that fails stops the whole batch of changes** (low, fixed in 716692a). `apply_changes`
   applies the items with `?` in one transaction: the first error cancels the batch, and the
   change token does not move. The change log then gives the same batch at each poll: the
   sync stops for good. The only item that fails today has a size above `i64::MAX`, and Drive
   gives the sizes itself: no attacker can send it. Proof: the test
   `a_bad_item_does_not_stop_the_other_changes` fails (`ToSqlConversionFailure`). Fix: a
   savepoint for each item; an item that fails is undone, written in the log, and left out. The
   next full resync tries it again.

#### Fixes

- fda5bcb: after a full resync that fails, the changes are polled in the same cycle, and the
  next full resync waits one hour (`full_resync_due`, with a test of the rule).
- 716692a: each remote change in its own savepoint; a change that fails is undone alone,
  written in the log and left out. Cost measured on 20 000 changes (release build): 2.00 s
  instead of 1.94 s.

#### Not covered

- The loop of the daemon (`sync_loop`) has no test of its own: finding 1 rests on the code,
  and its fix on the test of `full_resync_due` and the daemon test.

### Domain 3: data from Drive, the new checks

#### Checked and safe

- **URLs from the data**: the client builds all its URLs from Drive IDs, which `check_id`
  checks. No link of the data (`webViewLink`, `thumbnailLink`, `exportLinks`) is used, and no
  address of the data is opened: no SSRF, no scheme to check.
- **Endpoints**: fixed `https://` addresses. `LOKALDRIVE_TEST_GOOGLE` is in debug builds only.
- **Numbers**: the probe of domain 2 (version, dates, a folder that is its own parent, empty
  ID, long name). A bad date gives the epoch (`parse_time`).
- **Sizes**: a download goes to its part file and is checked against the md5 of Drive; a part
  that does not match is deleted. A read far ahead uses only the bytes it asked for (audit 1,
  bc86f7b). A page of the listing holds at most 1 000 items.
- **Token on a redirect**: `reqwest` 0.13.5 removes `Authorization` when a redirect changes the
  host, the port or the scheme (`remove_sensitive_headers`).

#### Findings

1. **The upload session can send the token to another server** (low, fixed in a270485). For a large
   file, the client sends the content to the address in the `Location` header of Google's
   answer (`remote.rs:104`), and adds the token itself (`bearer_auth`). It is not a redirect:
   `reqwest` removes nothing. A `Location` on another host gets the token and the content. The
   answer comes from Google over TLS: only a fault of Google could do it. Proof: the test
   `an_upload_session_on_another_server_gets_no_token` fails (the other server gets the
   `PUT`). Fix: send to the session only when it has the origin (scheme, host, port) of the
   upload request.
2. **A redirect can go from `https` to `http`** (info, fixed in 162bd48). The client uses the default
   policy of `reqwest` (`Policy::limited(10)`), which follows any scheme. The token is removed,
   but the content would then come in clear text. Only Google can send such a redirect. Proof:
   a fact (`redirect.rs` of `reqwest` 0.13.5); a test needs an `https` server. Fix: a policy
   that refuses a redirect from `https` to `http`.
3. **One bad field stops a whole page** (info, fixed in 731e467). A size that is not a number
   (`de_opt_u64`) makes the parsing of the whole page of changes fail, and the poll gives the
   same page again. The sizes come from Google. The savepoints of domain 2 do not help here:
   the page fails before the store. Fix: the changes of a page are read one at a time
   (`read_change`); one that cannot be read is written in the log and left out. Proof: the test
   `a_change_that_cannot_be_read_does_not_stop_the_page` failed before the fix.

#### Fixes

- a270485: the upload session must have the origin of its request; the error shows only the
  host.
- 162bd48: a redirect policy refuses a step from `https` to `http` (`redirect_refusal`, with
  a test), and keeps the limit of 10 redirects.
- 731e467: the changes of a page are read one at a time (finding 3).

### Domain 4: regression check

Are the fixes of audit 1 still in place?

#### Checked and safe

- **Tests**: the 17 tests that proved the findings of audit 1 are all there, once each.
  `mise run check` passes 200 tests, 0 fail; `mise run test-fuse` passes 21 (the FUSE tests and
  the daemon test).
- **Rulesets**: `main` (`deletion`, `non_fast_forward`, `pull_request`) and `release tags`
  (`creation`, `deletion`, `update` on `refs/tags/v*`) are active. Only the admin role can
  bypass them.
- **Token and secrets**: the default token is `read`, and Actions cannot approve pull
  requests. The repository has no secret. `REPO_SIGNING_KEY` is only in `signing`. `signing`
  and `github-pages` accept `main` and the `v*` tags only.
- **Actions**: all are pinned by commit SHA, the GAW lock file too.
- **Tools**: `cargo audit` finds no vulnerability in 379 crates, and 3 warnings
  (unmaintained: `zvariant`, `zvariant_derive`, `zbus_names`); the warning for `humantime` is
  gone. zizmor gives only `adhoc-packages`, in the generated file. `actionlint` passes.
  The release binary holds no test hook.

#### Findings

None.

## Results of audit 2

| Domain | Fixes | Notes |
|---|---|---|
| 1. CI and supply chain | f257fc4, 92eaeec, e9f5e78, 21cf6ed, 753fe42, 75a9430 | `GH_AW_CI_TRIGGER_TOKEN` (info) |
| 2. Isolation of errors | fda5bcb, 716692a | `sync_loop` has no test of its own |
| 3. Data from Drive | a270485, 162bd48, 731e467 | none |
| 4. Regression check | none | none |

## Left

- **For the user**: the `ANTHROPIC_API_KEY` secret and, if wanted, `GH_AW_CI_TRIGGER_TOKEN`
  (`docs/maintainer.md`). Make the token fine-grained: this repository only, *Contents: Read
  and write* only.
- **Waiting for others**: `cargo audit` warns that `zvariant`, `zvariant_derive` and
  `zbus_names` (zbus 5) are unmaintained. `ksni` 0.3.8, its latest version, still needs zbus 5,
  and so does `zbus-secret-service-keyring-store` 1.0.1 (through `secret-service` 5; version 6
  uses zbus 6). The warning for `humantime` is gone: jiff took its place (8dd4a88).
- **From time to time**: the digests of the container images, and the tools of `mise.lock`
  (`docs/maintainer.md`).
