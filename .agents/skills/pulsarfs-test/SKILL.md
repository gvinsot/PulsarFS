---
name: pulsarfs-test
description: Select and run PulsarFS Rust regression tests, verify a release build, or diagnose failures in the cluster, failover, FUSE and Docker suites.
---

# Verify a PulsarFS change

Work from the repository root. Check temporary space first. The large
volume test needs about 1 GiB. Keep Unix socket paths short.

1. Choose a [suite](../../../docs/testing.md#select-a-test-suite).
   List exact names with `cargo test --locked -- --list`. Use
   `--bin pulsarfs` for in-crate tests, `--test cluster` for fixed-role
   processes and `--test failover` for elections. Keep the debug profile
   for tests that suspend or interrupt a process.
2. Run the closest regression first. For example, use
   `cargo test --locked --test failover degraded_mode_continues`.
   Confirm the filter selected tests. To investigate a failure, rerun
   its full name with `-- --exact --nocapture` and inspect the first
   assertion alongside the service output.
3. For full verification, run the [local checks](../../../docs/testing.md#local-checks).
   Raw FUSE requests and Docker driver tests work without privileged access.
   Real mounts require a usable `/dev/fuse`. Run Swarm tests only in an
   isolated test cluster designated for the task. The outage hook stops services.
   To reproduce [PulsarCD checks](../../../docs/testing.md#build-and-test-with-pulsarcd),
   build both targets, then run the test service. Check the commit and
   the test exit status before reporting a pipeline result.
4. Report passing suites, remaining failures and any environment-dependent
   tests skipped. Keep the original failure visible if a rerun passes.
