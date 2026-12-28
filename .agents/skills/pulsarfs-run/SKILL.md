---
name: pulsarfs-run
description: Build and run PulsarFS locally to reproduce a CLI request, try a disposable two-copy setup, or start a local election with a witness.
---

# Run PulsarFS locally

From the repository root, choose the smallest lab for the requested behavior.

- For a quick round trip run `sh scripts/smoke.sh`. It builds with Cargo,
  waits for both private sockets, synchronizes a write, checks the read and
  cleans up. To exercise a particular build, pass its executable path.
- For custom commands follow [the fixed-role lab](../../../docs/getting-started.md).
  Keep the shell variables and child PIDs together. Wait for each service
  socket before sending requests. Use the primary's `api.sock` for file I/O.
- For elections follow [the HA lab](../../../docs/high-availability.md#start-a-local-pair-and-witness).
  Inspect both API sockets with `pulsarfs status`. Wait for a single writable
  primary with `copies=2` before testing normal writes. Use `submit.sock`
  to send file operations through either copy.

Use a short private temporary path for Unix sockets. If a change returns
`EIO`, check the confirmed contents after recovery before repeating it.
Capture the failing command and service diagnostics. When finished, unmount
any lab mounts, stop only the children started for the lab and wait for them.
Report any lab the user asked to keep running and how to stop it.
