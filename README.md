# Lokal Drive

Lokal Drive shows all of your Google Drive as a folder on Linux. It downloads a file only
when you open it. You select the files that stay on this computer.

Lokal Drive is not affiliated with Google.

- The folder shows all of My Drive immediately, also without a network.
- A video starts to play before its download is complete.
- **Pinned** folders stay on this computer. They get the remote changes and work offline.
- Lokal Drive sends your changes to Drive. If a file changes on the two sides, Lokal Drive
  keeps the two versions: `name (conflict device date).ext` is your version.
- Nautilus and Nemo show the state of each file, and have menu items to pin or free files.

## Install and use

See the [docs](doc/DOC.md): the manual (install, also from source, start, use and
configuration) and the setup of your Google OAuth client.

## Development

The docs for the developers are in the folder `design/` of the sources. `design/INDEX.md` lists
them: the architecture, the tasks, the packages and the decisions.

## License

Copyright (C) Lokal Drive contributors. Lokal Drive is free software under the GNU General
Public License, version 3 or later: see the file `LICENSE`. A modified version must use a
different name: see the file `TRADEMARKS.md`.
