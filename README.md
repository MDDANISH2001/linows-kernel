# customos-kernel

The custom/seL4-derived capability microkernel R&D track ("Track B") for the
[customOS](../customOS) project. Kept as a **separate repository with an independent build
pipeline**, by explicit project decision — see
[customOS ADR-0001](../customOS/docs/architecture/decisions/0001-kernel-track-strategy.md)
(condition 2) and
[ADR-0006](../customOS/docs/architecture/decisions/0006-track-b-repository-separation.md).

## Status

**M1 complete: first real UEFI-to-kernel handoff.** A minimal UEFI loader (`boot`) locates and
loads a separately compiled kernel ELF image (`kernel`) from the boot volume, builds a
boot-information structure, exits UEFI boot services, and transfers control to the kernel's own
entry point. The kernel initializes serial output and reports a successful boot — verified
repeatedly under QEMU + OVMF. See
[`docs/decisions/0001-uefi-bindings-hand-rolled.md`](docs/decisions/0001-uefi-bindings-hand-rolled.md)
for the one engineering decision this milestone locked in.

This is **not yet a usable operating system**: there is no GDT/IDT of its own (an unhandled CPU
exception currently falls through to firmware's own, by-then-stale exception handler), no paging,
no heap allocator, no scheduler, and no drivers beyond raw serial port I/O. The next milestone is a
kernel-owned GDT + IDT with real exception handling.

## Scope right now (per customOS roadmap M5)

- Boot to long mode on QEMU and real hardware.
- GDT/IDT/paging setup, a minimal scheduler, a capability/IPC primitive (sync vs. async IPC design
  to be evaluated and recorded as a decision in `docs/decisions/` once there's enough to compare).
- Serial console only.

## Explicit non-goals right now

- No GPU, no display, no desktop.
- No Windows compatibility of any kind, and **no promise that one is coming** until the criteria
  in [customOS ADR-0005](../customOS/docs/architecture/decisions/0005-kernel-transition-criteria.md)
  are experimentally met — not before.
- No attempt to make drivers/services portable between this kernel and the Linux-based Track A.
  That abstraction is explicitly out of scope by owner decision
  (ADR-0001, condition 8) — don't reintroduce it here informally.

## Relationship to the main repository

This repo does not depend on `customOS`'s build in any way, and `customOS` does not depend on
this repo's build. Shared project-level decisions (kernel strategy, transition criteria, primary
language) are recorded once, in `customOS/docs/architecture/decisions/`, and referenced from here
rather than duplicated. Kernel-internal engineering decisions (ABI details, IPC mechanism, memory
model specifics) get their own ADRs in `docs/decisions/` here once there's a concrete design to
record.
