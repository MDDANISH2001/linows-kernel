# ADR-0001: Hand-Written UEFI Bindings Instead of the `uefi` Crate

**Status:** Accepted (2026-12-14)

## Context

The M1 milestone ("first real kernel entry") required the `boot` loader to make real UEFI boot
services calls for the first time in this repository — file I/O (`Open`/`Read`/`GetInfo`),
memory allocation (`AllocatePages`), and `ExitBootServices`. The prior milestone
(`toolchain-smoketest`, M0) never called any real boot service; it ignored the system table
entirely and did raw serial port I/O before exiting. This meant M1 was the first point at which
Track B needed *some* source of UEFI structure layouts and function signatures — either written by
hand, or taken from an existing crate.

This is explicitly a Track-B-internal engineering decision, not a project-level one — it belongs
in this repository's own decision record per
[customOS ADR-0006](../../../customOS/docs/architecture/decisions/0006-track-b-repository-separation.md),
which states that "kernel ABI details, IPC mechanism choice, etc." are recorded here, in
`customos-kernel/docs/decisions/`, separately from the shared project-level ADR sequence in
`customOS/docs/architecture/decisions/`. This is why this file is **ADR-0001**, not a continuation
of that repository's 0001–0007 sequence: the two repositories keep independent decision records by
design, and this is the first Track-B-internal engineering ADR concrete enough to record.

## Options considered

1. **Depend on the `uefi` crate** (rust-osdev/uefi-rs) — a maintained, widely used set of UEFI
   bindings and higher-level wrappers. Would have been Track B's first external dependency of any
   kind.
2. **Hand-write minimal UEFI bindings**, covering only the structures and functions this loader
   actually calls, kept in their own module (`boot/src/efi.rs`) separate from loader orchestration
   logic (`boot/src/main.rs`).

Trade-offs considered:

- *Correctness risk*: a maintained crate is written and tested by people with deep UEFI experience
  and used by many projects, which lowers the risk of a subtle struct-layout or calling-convention
  bug relative to a one-off hand-written binding. Hand-written bindings carry real risk if done
  carelessly.
- *Auditability*: hand-written bindings, kept minimal and isolated in one file, are small enough to
  read end-to-end and check against the UEFI specification directly. A crate the size of `uefi-rs`
  is harder to audit in full, though its correctness is instead backed by broader community use.
- *Dependency posture*: Track B had zero external dependencies up to this point (see
  [customOS ADR-0006](../../../customOS/docs/architecture/decisions/0006-track-b-repository-separation.md)
  and this repository's own build pipeline). Adding `uefi` would have been a real, if small,
  change to that posture, and the crate's own transitive dependencies and feature surface are
  larger than what this loader actually needs (it only ever reads a loaded image's device handle,
  opens one file, allocates pages, reads the memory map, and exits boot services).
- *Scope fit*: M1's loader is deliberately described as "a UEFI application, not a general-purpose
  bootloader toolkit" — a handful of structures, not a full binding surface.

## Decision

Use hand-written, minimal UEFI bindings (`boot/src/efi.rs`), not the `uefi` crate, subject to five
correctness requirements given at the time this decision was made and treated as binding
conditions on the implementation, not aspirations:

1. Follow the official UEFI specification.
2. Match the exact structure layout and function signatures.
3. Use `#[repr(C)]` and the correct UEFI calling convention.
4. Verify structure offsets and sizes wherever practical.
5. Test actual file loading, memory allocation and `ExitBootServices()` under QEMU + OVMF.

And one structural condition: keep the raw bindings separate from the loader logic, so the
low-level UEFI interface can be inspected on its own without being mixed into the bootloader's
higher-level responsibilities.

How M1's implementation satisfies each of these (recorded here so this ADR stays checkable against
the actual code, not just the intent):

- Requirement 1 (follow the spec) and 2 (exact layout/signatures): every struct in `efi.rs` mirrors
  the UEFI Specification's own C declarations field-for-field — same order, same integer widths —
  with a doc comment on each one.
- Requirement 3 (`#[repr(C)]` / correct calling convention): every struct is `#[repr(C)]`; every
  UEFI function pointer type is `extern "efiapi"` (Rust's built-in name for the Microsoft x64
  calling convention UEFI actually uses, distinct from `extern "sysv64"`, which the kernel's own
  entry point uses instead).
- Requirement 4 (verify offsets/sizes wherever practical): `const _: () = assert!(size_of::<T>()
  == N)` compile-time assertions exist for every struct with an independently well-known, stable
  published size (`EfiGuid` = 16 bytes, `EfiTableHeader` = 24 bytes, `EfiMemoryDescriptor` = 40
  bytes, `EfiBootServices` = 376 bytes, `EfiSystemTable` = 120 bytes). For the remaining structs
  (`EfiLoadedImageProtocol`, `EfiSimpleFileSystemProtocol`, `EfiFileProtocol`, `EfiFileInfo`), no
  solid independent size constant was available to assert against from memory alone — this is
  stated explicitly in `efi.rs`'s doc comments rather than silently asserting something unverified,
  and their correctness instead rests on requirement 5.
- Requirement 5 (test under QEMU + OVMF): every one of the bindings above was exercised by a real,
  repeated boot of `boot.efi` under QEMU + OVMF — `HandleProtocol`, `OpenVolume`, `Open`/`Read`/
  `GetInfo` on the kernel ELF file, `AllocatePages` (both `AllocateAddress` and `AllocateAnyPages`),
  `GetMemoryMap`, and `ExitBootServices` all executed and were observed to succeed via serial
  output, not merely compiled.
- Structural condition (bindings separate from logic): `efi.rs` contains only the raw UEFI types
  and function-pointer signatures; all loader orchestration (opening files, allocating pages,
  building `BootInfo`, jumping to the kernel) lives in `boot/src/main.rs` and only ever calls into
  `efi.rs`'s types, never redefines them.

Two bugs were found and fixed empirically during this verification (not merely assumed away):
`GetInfo(EFI_FILE_INFO_GUID, ...)` initially used a buffer sized to the hand-rolled (incomplete)
`EfiFileInfo` struct and was rejected by firmware with `EFI_BUFFER_TOO_SMALL`; and per-`PT_LOAD`-
segment `AllocatePages(AllocateAddress, ...)` calls initially failed on the second segment with
`EFI_NOT_FOUND` because the linker packs segments into overlapping pages. Both are now fixed in
`boot/src/main.rs`, documented inline at the point of the fix. These are implementation bugs the
loader logic, not evidence against the bindings themselves — but they are exactly the class of
problem requirement 5 was meant to catch before trusting this interface.

## What would change this decision

- If Track B's UEFI-facing surface grows materially beyond "load one file, allocate a few pages,
  exit boot services" — e.g. graphics output protocol, networking, or multiple boot-time
  filesystems — the audit-cost argument for hand-written bindings weakens relative to a maintained
  crate's broader coverage and test suite.
- If a real bug is ever traced to a hand-written binding's structure layout or calling convention
  (as opposed to loader-logic bugs like the two found above), that is direct evidence this
  approach's risk was underestimated and should trigger re-evaluating the `uefi` crate.
- If Track B's no-external-dependencies posture changes for other reasons (e.g. a future milestone
  needs a crate `uefi` itself would pull in anyway), the marginal cost of also depending on `uefi`
  drops, weakening the dependency-posture argument above.

## Consequences

- No new external dependency; Track B's dependency graph remains empty (`cargo tree --workspace`
  shows zero third-party crates as of this milestone).
- `efi.rs` is small enough to review in full against the UEFI specification, and is kept isolated
  from loader logic so it can be inspected and re-verified on its own.
- Any UEFI surface this loader needs beyond what's in `efi.rs` today must be hand-added, with the
  same five requirements applied again — this is ongoing maintenance cost, not a one-time cost.
- This decision concerns only the UEFI *loader's* bindings. It does not ratify Rust as the
  permanent kernel language — that remains
  [customOS ADR-0002](../../../customOS/docs/architecture/decisions/0002-primary-systems-language.md),
  still **Proposed**, and is entirely independent of this one: ADR-0002 is about what language the
  kernel itself is written in long-term, while this ADR is about where one small, already-Rust
  loader binary gets its UEFI type definitions from.

## Migration / rollback path

If this decision is reversed, `efi.rs`'s contents would be replaced by the equivalent `uefi` crate
types, and call sites in `boot/src/main.rs` updated to match that crate's API — contained to the
`boot` crate alone, since `kernel` and `boot-info` have no UEFI dependency of their own (the kernel
only ever sees the already-UEFI-independent `BootInfo` structure).
