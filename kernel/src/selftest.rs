//! `exception-selftest` feature: a self-contained matrix that deliberately
//! triggers one instance of each of six exception vectors and verifies the
//! kernel's own IDT dispatcher (`idt.rs`) actually fires the vector it is
//! supposed to, rather than trusting "it compiled" as proof the handlers
//! work. Compiled in only when the `exception-selftest` Cargo feature is
//! enabled (default off) — see `kernel/Cargo.toml`. CI runs both the default
//! (feature-off) boot path and this one (`cargo xtask selftest`), per
//! `docs/decisions/0002-gdt-idt-design.md`.
//!
//! This is the one place in this milestone's exception handling that is
//! allowed to resume after a CPU exception rather than exit — a deliberate,
//! narrowly-scoped exception to the "every handler is unconditionally fatal"
//! policy (`idt.rs`'s module doc), made safe by construction:
//! - Every case's trigger function records its own landing-pad address
//!   (`SELFTEST.resume_rip`, via `lea`/`mov` immediately before the
//!   faulting/trapping instruction) *before* that instruction runs.
//!   `idt::exception_dispatch` overwrites the saved frame's `rip` with that
//!   address unconditionally — not by decoding or skipping the faulting
//!   instruction, which would need per-instruction-length bookkeeping that is
//!   unnecessary here since every trigger already knows exactly where it
//!   wants control to resume.
//! - The CPU state otherwise resumes exactly as it was at the fault (same
//!   `cs`/`rflags`/`rsp`/`ss`, same interrupt-disabled state already set by
//!   `kernel_main`'s `cli`): no handler here does anything a real kernel
//!   couldn't, it just chooses to keep going rather than exit.
//! - The #GP case's trigger never actually completes its (deliberately
//!   invalid) segment load — the CPU detects the fault before writing the
//!   register — so there is no corrupted segment state to clean up.
//! - The #DF case is the only one that mutates shared kernel state (the #GP
//!   IDT gate's present bit, to force the double fault — see
//!   `idt::set_gp_entry_present`), and it always restores that state
//!   immediately afterward, regardless of whether the case passed.
#![cfg(feature = "exception-selftest")]

use crate::{qemu_exit, serial_write_str, serial_write_u64, EXIT_FAILURE, EXIT_SUCCESS};
use core::arch::asm;
use core::ptr::addr_of_mut;

struct SelfTestState {
    resume_rip: u64,
    actual_vector: Option<u64>,
}

static mut SELFTEST: SelfTestState = SelfTestState {
    resume_rip: 0,
    actual_vector: None,
};

/// Called by `idt::exception_dispatch` for every exception while this
/// feature is enabled: records which vector actually fired, then points the
/// frame's `rip` at the current case's pre-recorded resume address so
/// `exception_trampoline`'s selftest epilogue resumes there instead of
/// exiting.
///
/// # Safety
/// Must only be called from `exception_dispatch`, with `frame` pointing at a
/// live `ExceptionFrame` on the stack the trampoline is about to resume via
/// `iretq`.
pub(crate) unsafe fn handle_exception(frame: *mut crate::idt::ExceptionFrame) {
    unsafe {
        SELFTEST.actual_vector = Some((*frame).vector);
        (*frame).rip = SELFTEST.resume_rip;
    }
}

unsafe fn case_breakpoint() {
    unsafe {
        asm!(
            "lea {resume}, [2f + rip]",
            "mov [{slot}], {resume}",
            "int3",
            "2:",
            resume = out(reg) _,
            slot = in(reg) addr_of_mut!(SELFTEST.resume_rip),
            options(nostack),
        );
    }
}

unsafe fn case_invalid_opcode() {
    unsafe {
        asm!(
            "lea {resume}, [2f + rip]",
            "mov [{slot}], {resume}",
            "ud2",
            "2:",
            resume = out(reg) _,
            slot = in(reg) addr_of_mut!(SELFTEST.resume_rip),
            options(nostack),
        );
    }
}

unsafe fn case_divide_by_zero() {
    unsafe {
        asm!(
            "lea {resume}, [2f + rip]",
            "mov [{slot}], {resume}",
            "xor edx, edx",
            "mov eax, 1",
            "xor ecx, ecx",
            "div ecx",
            "2:",
            resume = out(reg) _,
            slot = in(reg) addr_of_mut!(SELFTEST.resume_rip),
            out("eax") _,
            out("edx") _,
            out("ecx") _,
            options(nostack),
        );
    }
}

/// Loads DS with a selector index (0xFFF8) far beyond this kernel's 5-entry
/// GDT (limit 0x27) — guaranteed `#GP`. The CPU detects the limit violation
/// before writing DS, so DS is left exactly as it was (the kernel's own
/// data selector from `gdt::init`); nothing here needs to be restored on the
/// #GP path. Shared by `case_general_protection` and `case_double_fault`
/// (which first makes the #GP IDT entry not-present, so this exact trigger
/// produces #DF instead — see `idt::set_gp_entry_present`).
unsafe fn trigger_bad_segment_load() {
    unsafe {
        asm!(
            "lea {resume}, [2f + rip]",
            "mov [{slot}], {resume}",
            "mov {sel:x}, 0xFFF8",
            "mov ds, {sel:x}",
            "2:",
            resume = out(reg) _,
            slot = in(reg) addr_of_mut!(SELFTEST.resume_rip),
            sel = out(reg) _,
            options(nostack),
        );
    }
}

unsafe fn case_general_protection() {
    unsafe {
        trigger_bad_segment_load();
    }
}

unsafe fn case_double_fault() {
    unsafe {
        crate::idt::set_gp_entry_present(false);
        trigger_bad_segment_load();
        crate::idt::set_gp_entry_present(true);
    }
}

/// Reads a byte from a high canonical address nothing in this kernel's
/// current (firmware-provided, identity-mapped) page tables claims.
///
/// Found live, not assumed: an earlier version of this probe used 16 GiB
/// (`0x4_0000_0000`), reasoning that QEMU is configured with only 256 MiB of
/// RAM (`xtask`'s `-m 256M`). That address did *not* fault — OVMF's DXE core
/// builds its long-mode identity-map page tables using large (1 GiB) pages
/// covering a sizable span of the 64-bit address space regardless of how
/// much RAM is actually installed, not just the installed-RAM range, so
/// 16 GiB was still "mapped" (readable, just not backed by anything
/// meaningful). 127 TiB (`0x7f00_0000_0000`) — comfortably within the
/// canonical lower half (which ends at `0x7FFF_FFFF_FFFF`), but far beyond
/// any span firmware would plausibly pre-map for a 256 MiB guest — reliably
/// faults instead.
unsafe fn case_page_fault() {
    unsafe {
        asm!(
            "lea {resume}, [2f + rip]",
            "mov [{slot}], {resume}",
            "mov {addr}, 0x7f0000000000",
            "mov al, [{addr}]",
            "2:",
            resume = out(reg) _,
            slot = in(reg) addr_of_mut!(SELFTEST.resume_rip),
            addr = out(reg) _,
            out("al") _,
            options(nostack),
        );
    }
}

unsafe fn run_case(name: &str, expected_vector: u64, trigger: unsafe fn()) -> bool {
    unsafe {
        SELFTEST.actual_vector = None;
        trigger();

        serial_write_str("Linows OS kernel: selftest case ");
        serial_write_str(name);
        serial_write_str(" expected=");
        serial_write_u64(expected_vector);
        serial_write_str(" received=");
        match SELFTEST.actual_vector {
            Some(actual) => {
                serial_write_u64(actual);
                if actual == expected_vector {
                    serial_write_str(" PASS\r\n");
                    true
                } else {
                    serial_write_str(" FAIL (vector mismatch)\r\n");
                    false
                }
            }
            None => {
                serial_write_str("none FAIL (dispatcher was never entered)\r\n");
                false
            }
        }
    }
}

/// Runs the full exception matrix and exits: `EXIT_SUCCESS` (0x20) if every
/// case fired the vector it expected, `EXIT_FAILURE` (0x21) otherwise — the
/// same two codes the normal (non-selftest) boot path already uses, since
/// `cargo xtask selftest` is always invoked as its own, separate run with
/// its own log context (never alongside a normal-path boot in the same
/// process), so there is no ambiguity in practice between what a given 0x20
/// or 0x21 from a given run means.
pub unsafe fn run() -> ! {
    unsafe {
        serial_write_str("Linows OS kernel: exception self-test matrix starting\r\n");

        let mut all_passed = true;
        all_passed &= run_case("#BP", 3, case_breakpoint);
        all_passed &= run_case("#UD", 6, case_invalid_opcode);
        all_passed &= run_case("#DE", 0, case_divide_by_zero);
        all_passed &= run_case("#GP", 13, case_general_protection);
        all_passed &= run_case("#PF", 14, case_page_fault);
        all_passed &= run_case("#DF", 8, case_double_fault);

        if all_passed {
            serial_write_str("Linows OS kernel: exception self-test matrix: ALL PASS\r\n");
            qemu_exit(EXIT_SUCCESS);
        } else {
            serial_write_str("Linows OS kernel: exception self-test matrix: FAILURES\r\n");
            qemu_exit(EXIT_FAILURE);
        }
    }
}
