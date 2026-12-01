# Idea - E2E Automation Follow-Up

CI already runs the harness in native and Docker modes: a smoke dataset on every change and the full scan weekly.

- Capture the selected example filenames in CI artifacts so failures are easier to reproduce when the pinned example archive is bumped.
- Extend the E2E harness with negative-path auth checks and resource-specific search assertions.
- Split the exhaustive example scan into per-resource-type CI shards if the full run becomes too slow.
