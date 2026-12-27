# ADR-015: Memory limits lower what admission sees as free

- **Status:** Accepted (2026-12-27)
- **Builds on:** [ADR-006](./ADR-006-engine-residency.md),
  [ADR-009](./proposals/ADR-009-low-vram-discrete-admission.md) (proposed)

## Context

`[resources]` offered five limits that nothing read. A user who sets a limit and sees no error believes it holds. On a
machine shared with a desktop, a game or another service, a limit is a real need: without one, LMForge plans with
everything that is free at the moment of the load, and the other program finds the memory taken later.

## Decision

1. **`max_gpu_memory_gb` and `max_system_memory_gb` work; the other three are removed.** They are totals over all loaded
   models.
2. **A limit lowers the free memory that admission works with**, to `limit - what loaded models take`, and never raises
   it. Everything after that is the existing path: evict idle models, offload fewer layers, refuse.
3. **What a model takes is its planned footprint**, split into a GPU and a system memory share by the number of
   offloaded layers. Measured use per process is not available on every platform.
4. **Unified memory counts against both limits**, because it is one memory.
5. **llama.cpp only.** oMLX, vLLM, SGLang and TabbyAPI manage a share of the memory themselves. The daemon logs that the
   limits are not applied.
6. **A limit of zero or less, or one that is not a number, stops the start**, and `POST /lf/config` refuses it. Running
   without the limit the user asked for is worse than not running.

Alternatives considered:

- **Keep `max_gpu_memory_fraction`.** Its default of 0.75 stands in config files saved by the UI. Applying it now would
  shrink those installations without anyone asking. Rejected.
- **Disk limits.** No request for them, and a download can fail for lack of space in any case. Rejected until needed.

## Consequences

- Real use can differ from the plan by the planner's error, so a limit needs some headroom.
- A limit set in v0.3.0 or earlier, where it did nothing, starts to work with the upgrade.
