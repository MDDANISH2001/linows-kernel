//! Linows OS kernel — M1 "first real kernel entry" milestone.
//!
//! This is the actual kernel image, as opposed to `toolchain-smoketest` (a bare
//! UEFI application, M0) or `boot` (the UEFI loader that loads *this* binary).
//! `kernel_main` is reached only after: the `boot` loader has located this ELF on
//! the ESP, parsed its program headers, copied its segments to the physical
//! addresses this linker script requested, built a `BootInfo`, called
//! `ExitBootServices`, and jumped here with that `BootInfo` pointer in the first
//! argument register.
//!
//! Scope deliberately stops at "prove the handoff worked" (M1) plus, as of M2,
//! a kernel-owned GDT/IDT with real CPU exception handling — no paging of our
//! own, no heap, no scheduler, no drivers beyond the same raw serial port I/O
//! `toolchain-smoketest` used, and no device-interrupt (PIC/APIC) routing.
//! M1's "any exception will triple-fault and reset the VM" limitation no
//! longer holds: `gdt::init`/`idt::init` give the kernel its own GDT, TSS
//! (with a dedicated IST1 stack for #DF), and IDT, so a CPU exception now
//! produces a diagnosable serial report and a controlled QEMU exit instead —
//! see `docs/decisions/0002-gdt-idt-design.md` and `gdt.rs`/`idt.rs`.
#![no_std]
#![no_main]

mod gdt;
mod idt;
#[cfg(feature = "exception-selftest")]
mod selftest;

use boot_info::BootInfo;
#[cfg(not(feature = "exception-selftest"))]
use boot_info::BOOT_INFO_MAGIC;
use core::arch::asm;
use core::panic::PanicInfo;

const COM1: u16 = 0x3F8;
const DEBUG_EXIT_PORT: u16 = 0xF4;
// Distinct from toolchain-smoketest's 0x10/0x11 codes so a QEMU run's exit code
// alone says which binary actually produced it.
const EXIT_SUCCESS: u32 = 0x20;
const EXIT_FAILURE: u32 = 0x21;
// M2: "kernel exited due to an unhandled CPU exception" — distinct from
// EXIT_FAILURE (M1's "reached kernel_main but failed its own BootInfo
// checks") so a QEMU run's exit code alone still says which of the two
// actually happened.
const EXIT_EXCEPTION: u32 = 0x23;

unsafe fn outb(port: u16, val: u8) {
    asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

/// Same standard 8250/16450 UART init sequence as `toolchain-smoketest` —
/// duplicated rather than shared, deliberately: this kernel doesn't depend on
/// that crate, and ten lines of port-I/O setup isn't worth a shared crate.
unsafe fn serial_init() {
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x80);
    outb(COM1, 0x03);
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03);
    outb(COM1 + 2, 0xC7);
    outb(COM1 + 4, 0x0B);
}

unsafe fn serial_write_str(s: &str) {
    for b in s.bytes() {
        outb(COM1, b);
    }
}

/// No `core::fmt` machinery pulled in for one decimal number — written by hand.
unsafe fn serial_write_u64(mut n: u64) {
    if n == 0 {
        outb(COM1, b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    for &b in &buf[i..] {
        outb(COM1, b);
    }
}

/// Mirrors `boot/src/main.rs`'s `serial_write_hex` — that one doesn't exist
/// here yet, only the decimal writer above did, and the exception dispatcher
/// (`idt.rs`) needs hex for register/address dumps.
unsafe fn serial_write_hex(mut n: u64) {
    serial_write_str("0x");
    if n == 0 {
        outb(COM1, b'0');
        return;
    }
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        let digit = (n & 0xF) as u8;
        buf[i] = if digit < 10 {
            b'0' + digit
        } else {
            b'a' + (digit - 10)
        };
        n >>= 4;
    }
    for &b in &buf[i..] {
        outb(COM1, b);
    }
}

unsafe fn qemu_exit(code: u32) -> ! {
    outb(DEBUG_EXIT_PORT, code as u8);
    loop {
        asm!("hlt", options(nomem, nostack));
    }
}

/// Entry point the `boot` loader jumps to. `extern "sysv64"` matches the System V
/// AMD64 calling convention the loader's handoff trampoline uses (first integer
/// argument in RDI) — deliberately *not* `extern "efiapi"`, because by this
/// point we are no longer UEFI code calling/being called by firmware; we're a
/// freestanding kernel using the native x86_64 Linux/SysV-style convention real
/// kernels use for their own internal calls.
///
/// Takes a raw pointer, not a `&BootInfo` reference, on purpose: a reference
/// implies the compiler-checked invariants of a valid Rust reference already
/// hold, which nothing can actually guarantee at a raw asm handoff boundary.
/// Validating it (non-null, correct magic) is this function's first job.
///
/// `unsafe fn`, not plain `fn`: clippy's `not_unsafe_ptr_arg_deref` is right to
/// insist on this — a public function that takes a raw pointer and derefs it
/// has a real safety precondition on its argument (clippy would otherwise read
/// this as "looks like a safe fn, isn't one"), even though the only actual
/// caller is the `boot` loader's raw `jmp`, which doesn't check Rust's
/// `unsafe` keyword at all — the annotation is for human/tooling honesty about
/// the contract, not an enforcement mechanism at this call site.
///
/// # Safety
/// `boot_info_ptr` must be either null, or a valid pointer to a fully
/// initialized `BootInfo` that will remain readable for the rest of this
/// function's (non-returning) execution — true for exactly one caller: the
/// `boot` loader's `jump_to_kernel` trampoline, immediately after
/// `ExitBootServices` has succeeded. This function must also be entered on a
/// stack at least large enough for its own (small, non-recursive) local
/// variables, with interrupts not yet expected to fire (no IDT exists yet).
#[no_mangle]
pub unsafe extern "sysv64" fn kernel_main(boot_info_ptr: *const BootInfo) -> ! {
    unsafe {
        // Correction: an earlier version of this comment blamed a page fault
        // (now fixed, see .cargo/config.toml's relocation-model=static note)
        // on a still-ticking firmware timer interrupt and claimed `cli` fixed
        // it. That was wrong and left uncorrected for one iteration: adding
        // this `cli` did NOT change the fault's behavior at all, which in
        // hindsight is obvious — #PF is a synchronous CPU exception raised by
        // the faulting instruction itself, not a maskable interrupt, so IF
        // has no bearing on it. `cli` is kept anyway, on its own real
        // justification: this function has no IDT of its own yet, so letting
        // any hardware interrupt arrive before a later milestone installs one
        // would be relying on firmware's own (possibly already-stale,
        // post-ExitBootServices) handlers, which is not a chance worth
        // taking even though it wasn't the cause of the bug actually seen.
        asm!("cli", options(nomem, nostack));

        serial_init();

        // M2: the kernel now owns its GDT/IDT instead of running under
        // whatever firmware left active. GDT first — the IDT's gate
        // descriptors reference a code selector from it, and the #DF gate's
        // IST index is only meaningful once the TSS supplying that stack
        // address is loaded. Still no `sti`: CPU exceptions are synchronous
        // and fire regardless of IF, so interrupts stay masked exactly as
        // M1 left them — there is still no device-interrupt handling.
        gdt::init();
        idt::init();
        serial_write_str("Linows OS kernel: GDT/IDT installed\r\n");

        // Deliberately trigger a matrix of exceptions and verify the
        // dispatcher above actually fires the vector each one expects,
        // instead of (not in addition to) the normal BootInfo-driven success
        // path below — see `selftest.rs`. The two paths are mutually
        // exclusive `#[cfg]` blocks, not an ordinary `if`/`else`, specifically
        // so the BootInfo path isn't compiled as unreachable dead code behind
        // `selftest::run()` (which never returns) when this feature is on —
        // `boot_info_ptr` is otherwise unused in that build too.
        #[cfg(feature = "exception-selftest")]
        {
            let _ = boot_info_ptr;
            selftest::run();
        }

        #[cfg(not(feature = "exception-selftest"))]
        {
            if boot_info_ptr.is_null() {
                serial_write_str("Linows OS kernel: FATAL - null BootInfo pointer from loader\r\n");
                qemu_exit(EXIT_FAILURE);
            }

            let boot_info = &*boot_info_ptr;
            if boot_info.magic != BOOT_INFO_MAGIC {
                serial_write_str(
                    "Linows OS kernel: FATAL - BootInfo magic mismatch (loader/kernel ABI drift?)\r\n",
                );
                qemu_exit(EXIT_FAILURE);
            }

            serial_write_str("Linows OS kernel: entry reached, BootInfo verified\r\n");
            serial_write_str("Linows OS kernel: memory map has ");
            serial_write_u64(boot_info.memory_map_len() as u64);
            serial_write_str(" entries (descriptor size ");
            serial_write_u64(boot_info.memory_map_descriptor_size);
            serial_write_str(" bytes)\r\n");
            serial_write_str("Linows OS kernel: boot OK\r\n");

            qemu_exit(EXIT_SUCCESS);
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    unsafe {
        serial_write_str("Linows OS kernel: PANIC\r\n");
        qemu_exit(EXIT_FAILURE);
    }
}
