# ADR-0002: Kernel-Owned GDT, IDT, and Exception Handling (M2)

**Status:** Accepted (2026-12-21)

## Context

M1 ("first real UEFI-to-kernel handoff") left the kernel running under whatever GDT/page tables
OVMF's firmware had active, with no IDT of its own installed at all. This was an explicit,
documented M1 limitation, not an oversight: any CPU exception (divide-by-zero, page fault, GPF,
...) would fall through to firmware's own exception handler, which by that point is already past
`ExitBootServices` and potentially touching stale state — undiagnosable from the kernel's own
serial output, and a dead end for debugging anything built on top of this milestone.

M2's goal: give the kernel its own GDT and IDT, with handlers for the CPU exception vectors (0–31),
so that an exception occurring in the kernel produces a controlled, diagnosable panic over serial
(vector, error code where applicable, faulting RIP, CR2 for page faults, etc.) and a clean QEMU
exit, instead of silently relying on firmware's handler.

Explicit non-goals carried forward from M1 unless stated otherwise here: no paging/virtual memory
management of our own, no heap allocator, no scheduler, no device driver framework, no handling of
external (device) interrupts via PIC/APIC remapping — this is about CPU-raised exceptions only.
This decision does not ratify Rust as the permanent kernel language; that remains
[customOS ADR-0002](../../../customOS/docs/architecture/decisions/0002-primary-systems-language.md),
still Proposed, and is unrelated to this one.

## Options considered

**GDT layout:**
- *A — minimal flat, no TSS*: null + 64-bit code + data descriptors only. Rejected: without a TSS
  there is no IST, which reopens an undiagnosed double/triple-fault path for #DF specifically (see
  below).
- *B — minimal flat + TSS with one IST slot (chosen)*: adds a TSS descriptor (two GDT slots in long
  mode) and populates IST1 for #DF only.
- *C — future-proofed with unused ring-3 segments today*: rejected as speculative design with no
  current correctness benefit — the same reasoning ADR-0001 used against adding the `uefi` crate.

**IDT structure:**
- *A — sparse, only "likely" vectors populated*: rejected — contradicts this milestone's own scope,
  and an unpopulated IDT slot itself raises #GP on delivery, reintroducing an undiagnosed fault
  path for whatever's left out.
- *B — all 32 exception vectors meaningfully populated, vectors 32–255 → one generic "unexpected
  interrupt" catch-all (chosen)*: 32 tiny per-vector stubs (stack shape must differ: ~10 vectors
  get a hardware-pushed error code, the rest don't and get a dummy 0 pushed to normalize) jump into
  one shared Rust dispatcher. #PF (vector 14) is special-cased to read CR2; every handler is
  unconditionally fatal this milestone — none attempt to resume, since there is no recovery
  infrastructure (no paging, no heap) to resume into.
- *C — bespoke per-vector recovery logic*: rejected as premature; there's nothing sensible to
  recover into yet for any vector.

**IST / separate interrupt stack:**
- *Defer entirely*: rejected. #DF's own precondition is frequently "something about current
  interrupt-delivery state is already broken" — assuming the current stack is safe to push a #DF
  frame onto is circular, and without paging there's no guard page to turn stack exhaustion into a
  diagnosable fault at all (it would silently corrupt adjacent memory instead).
- *IST1 dedicated to #DF only (chosen)*: a static 16 KiB stack, its top in `TSS.ist1`, #DF's IDT
  entry configured to switch to it unconditionally. NMI/#MC stay on the shared path this milestone.

**Stub mechanism:**
- *`global_asm!`*: older, longer real-world track record, keeps stub assembly in a separate block.
- *`#[unsafe(naked)]` + `naked_asm!` (chosen)*: stable since Rust 1.88 — well before this project's
  pinned stable toolchain (`1.100.1`), confirmed via web search, so no nightly/build-std is needed.
  Keeps each stub and its Rust interface in one typed place, matching this project's existing
  single-file style (`boot/src/efi.rs`, `elf.rs`).

**Self-test trigger mechanism:**
- *No automated self-tests*: rejected — this project's standing rule is "never claim unverified
  success," and compiling cleanly doesn't prove a single handler actually fires correctly.
- *Default-off Cargo feature, manual verification only*: a real option, but leaves verification
  dependent on someone remembering to run it by hand.
- *Default-off Cargo feature, wired into CI (chosen)*: a feature-gated self-test matrix (`int3`,
  invalid opcode, divide-by-zero, forced #GP via a non-canonical load, #PF via an unmapped canonical
  address, #DF) that CI also runs as a dedicated step/job, so a regression in exception handling is
  caught automatically going forward, not just at the moment this milestone lands.

## Decision

Implement all of the "chosen" options above, entirely within `kernel/` (new modules `gdt.rs`,
`idt.rs`; no new crate, no new workspace member, no new dependency — `boot-info` and the
loader/kernel boundary are untouched). New QEMU exit code `0x23` for "kernel exited due to an
unhandled CPU exception," distinct from the existing `0x20`/`0x21` (kernel success/fatal-at-entry)
so a QEMU run's exit code alone still says what happened, matching this project's existing
exit-code convention. Serial diagnostics follow the existing hand-written formatting style (no
`core::fmt`), one fact per line, with a vector-number → mnemonic lookup table for readability.

Checked against this project's bright-line owner-approval gates (new dependency / new on-disk-or-ABI
format / ADR-0002-the-language-ADR territory / forecloses a future option): **none fire.** Two
softer judgment calls were still put to the owner explicitly, per this project's "explain before
deciding" norm, and both are now resolved as part of this decision: include TSS+IST1 for #DF, and
use `naked_asm!` over `global_asm!`.

## What would change this decision

- A future paging/demand-paging milestone must make #PF specifically non-fatal and recoverable —
  everything else here (shared frame layout, dispatcher) is built to extend that way without
  disturbing the rest.
- A future usermode milestone adds ring-3 GDT segments and `TSS.RSP0` — not needed now, deliberately
  not added speculatively (see GDT option C, rejected).
- A future preemption/nested-interrupt milestone might justify giving NMI/#MC their own IST slots
  too, if #DF-during-another-fault becomes a real concern beyond the current single-flat-stack
  design.

## Consequences

- The kernel can diagnose its own faults over serial instead of silently relying on firmware's
  (by-then-stale) exception handler — the entire point of this milestone.
- Small fixed cost: one static 16 KiB IST stack, a TSS, 32 stub functions, one dispatcher — no
  runtime or dependency cost, no change to boot/kernel load addresses or the `BootInfo` ABI.
- "All 32 handlers fatal" is an explicit, provisional policy, not a permanent architectural stance —
  it is a load-bearing assumption later milestones (paging, specifically) must revisit on purpose,
  not something to quietly keep forever.
- CI now exercises the exception-handling path directly, which should catch regressions here that
  a plain build/clippy pass would not.

## Migration / rollback path

Dropping TSS/IST later (if ever judged unnecessary) is a contained change: remove the TSS GDT slot
and `ist1` field, leave the rest of the IDT/dispatcher untouched. Swapping `naked_asm!` stubs for
`global_asm!` ones later is a contained, mechanical rewrite — the shared dispatcher's frame layout
doesn't depend on which assembly mechanism produced it, only on the stack shape each stub leaves
behind.
