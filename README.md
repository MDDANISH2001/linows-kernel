# customos-kernel

The custom/seL4-derived capability microkernel R&D track ("Track B") for the
[customOS](../customOS) project. Kept as a **separate repository with an independent build
pipeline**, by explicit project decision — see
[customOS ADR-0001](../customOS/docs/architecture/decisions/0001-kernel-track-strategy.md)
(condition 2) and
[ADR-0006](../customOS/docs/architecture/decisions/0006-track-b-repository-separation.md).

## Status

**M2 complete: kernel-owned GDT/IDT with CPU exception handling.** Building on M1's UEFI-to-kernel
handoff (a minimal UEFI loader, `boot`, locates and loads a separately compiled kernel ELF image,
`kernel`, from the boot volume, builds a boot-information structure, exits UEFI boot services, and
transfers control to the kernel's own entry point), the kernel now installs its own Global
Descriptor Table, a Task State Segment with a dedicated interrupt-stack for double faults (#DF),
and an Interrupt Descriptor Table covering all 256 vectors. Every one of the 32 CPU exception
vectors is handled: an exception produces a full diagnostic over serial (vector, mnemonic, error
code, faulting `rip`/`cs`/`rflags`/`rsp`/`ss`, CR2 for page faults, and every general-purpose
register) followed by a controlled QEMU exit, instead of falling through to firmware's own
exception handler. A default-off `exception-selftest` Cargo feature deliberately triggers a matrix
of exceptions (`#BP`, `#UD`, `#DE`, `#GP`, `#PF`, `#DF`) and verifies the dispatcher fires the
vector each case expects; CI runs both this and the normal boot path. See
[`docs/decisions/0001-uefi-bindings-hand-rolled.md`](docs/decisions/0001-uefi-bindings-hand-rolled.md)
and
[`docs/decisions/0002-gdt-idt-design.md`](docs/decisions/0002-gdt-idt-design.md)
for the engineering decisions these two milestones locked in.

This is **not yet a usable operating system**: every exception handler is unconditionally fatal
this milestone (there is nothing yet to resume into), and there is still no paging/page tables of
its own, no heap allocator, no scheduler, no device-interrupt (PIC/APIC) routing, and no drivers
beyond raw serial port I/O. The next milestone is paging and/or a minimal scheduler per the roadmap
below.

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
