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
3. **The engine keeps the limit too.** For a chat model on a GPU, llama-server chooses the context, and it takes the
   whole trained context when that fits: Qwen3 4B needs 3.6 GB with 4,096 tokens and takes 8.4 GB with its 40,960. A
   limit that only LMForge's plan respects would not hold. So the pool passes `--fit-target`, the memory to leave free,
   and llama-server shortens the context until it fits. It does not count a draft model for speculative decoding, which
   took another 4.6 GB, so no draft model is used while a limit on GPU memory is set.
4. **What a loaded model takes is what the load took from the GPU**, or the planned footprint when that is more. The part
   in system memory is the plan. Sizes measured in earlier loads are ignored for such models while GPU memory is
   limited, because without the limit they were larger.
5. **Unified memory counts against both limits**, because it is one memory.
6. **llama.cpp only.** oMLX, vLLM, SGLang and TabbyAPI manage a share of the memory themselves. The daemon logs that the
   limits are not applied.
7. **A limit of zero or less, or one that is not a number, stops the start**, and `POST /lf/config` refuses it. Running
   without the limit the user asked for is worse than not running.

Alternatives considered:

- **Keep `max_gpu_memory_fraction`.** Its default of 0.75 stands in config files saved by the UI. Applying it now would
  shrink those installations without anyone asking. Rejected.
- **A second setting for memory to keep free.** "Keep 4 GB for other programs" on a card of 16 GB is the limit of 12 GB: in
  both cases LMForge gets the smaller of what is free and 12 GB less its own models. The settings page says what a limit
  leaves instead. Rejected.
- **A setting for the context length**, as a default or per model. The context is the only part of a loaded model whose
  size can be chosen, but a wrong value makes a model fail in ways that do not point to the setting. The engine keeps
  choosing it. Rejected.
- **Disk limits.** No request for them, and a download can fail for lack of space in any case. Rejected until needed.

## Consequences

- A limit works like a smaller graphics card. A chat model that is alone takes as much of it as it can use, so the next
  model usually evicts it, and long conversations get less context.
- Models that are not on a GPU, and vision models, are kept by the plan alone, whose error is a few hundred MB.
- A limit set in v0.3.0 or earlier, where it did nothing, starts to work with the upgrade.
