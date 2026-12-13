# Roadmap

## Restart the service after an upgrade

`dnf upgrade` and `apt upgrade` do not restart the service. The old version runs until the
next start of the service or of the session.

- The RPM has no `%post` or `%postun` section.
- The deb has no `postinst` script.
- Only `mise run local:install` restarts the service.

A restart unmounts the FUSE folder. The files that an application has open there then fail.

To do:

1. Write a decision in `design/decision`: an automatic restart, or a manual restart with a
   notice. Compare the risk for the open files.
2. If the decision is an automatic restart:
   - RPM: `%systemd_user_postun_with_restart lokaldrive.service`.
   - deb: a `postinst` script that restarts the service of each user.
3. Write the result in the manual, in the part about the upgrades.
