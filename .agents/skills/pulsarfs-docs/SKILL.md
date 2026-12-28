---
name: pulsarfs-docs
description: Maintain PulsarFS documentation when CLI syntax, operating procedures, test commands, storage formats or failure behavior change.
---

# Maintain the PulsarFS guides

1. Use the [index](../../../docs/README.md) to locate the guide that owns
   the procedure. Keep the root README short. Add new guides to the index
   and link to them from related tasks. Write examples in English from
   the repository root and introduce shell variables before use.
2. Check CLI syntax with `cargo run --locked -- --help` and the dispatch
   in `src/service.rs`. Distinguish fixed roles from elected roles, and
   state which host or socket a command uses. Document the risk before
   any destructive step or change to durability.
3. Run safe examples with disposable data. Verify expected output and
   cleanup. A shell syntax check alone cannot validate a cluster procedure.
4. Run `python3 scripts/check-docs.py` from the repository root. Fix broken
   relative paths and heading fragments. Check the rendered context of
   changed examples, tables and any external links separately.
