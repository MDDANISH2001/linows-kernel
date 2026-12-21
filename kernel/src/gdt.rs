//! Kernel-owned Global Descriptor Table (GDT) + Task State Segment (TSS), per
//! `docs/decisions/0002-gdt-idt-design.md`.
//!
//! M1 ran under whatever GDT UEFI firmware had active. This module gives the
//! kernel its own minimal flat GDT (null + 64-bit code + data descriptors)
//! plus a TSS with exactly one populated field this milestone needs:
//! `ist1`, pointed at a dedicated static stack reserved for the #DF (double
//! fault) handler. Without a TSS there is no IST, and without IST1 for #DF
//! specifically, a #DF handler entered on a stack that is itself the reason
//! something already went wrong could double-fault again — reopening the
//! exact undiagnosed triple-fault/reset path this milestone exists to
//! eliminate (see the ADR's "IST / separate interrupt stack" section).
//!
//! No ring-3 segments, no per-task `RSP0`/privilege-stack entries: this
//! kernel has no usermode this milestone (GDT option C in the ADR, rejected
//! as speculative).
#![allow(dead_code)]

use core::arch::asm;
use core::mem::size_of;
use core::ptr::{addr_of, addr_of_mut};

/// Size of the dedicated #DF stack. Deliberately generous (far more than the
/// dispatcher's own small, non-recursive stack use actually needs): with no
/// paging yet, there is no guard page to turn overrunning it into a
/// diagnosable fault instead of silent adjacent-memory corruption.
const DOUBLE_FAULT_STACK_SIZE: usize = 16 * 1024;

#[repr(align(16))]
struct DoubleFaultStack([u8; DOUBLE_FAULT_STACK_SIZE]);

static mut DOUBLE_FAULT_STACK: DoubleFaultStack = DoubleFaultStack([0; DOUBLE_FAULT_STACK_SIZE]);

/// GDT selector values. Fixed by `GDT`'s layout below; RPL (bottom 2 bits) is
/// 0 for both — ring 0 only, this milestone.
pub const KERNEL_CODE_SELECTOR: u16 = 8; // GDT index 1
pub const KERNEL_DATA_SELECTOR: u16 = 16; // GDT index 2
const TSS_SELECTOR: u16 = 24; // GDT index 3

/// IST index (1-based; 0 means "don't switch stacks") the #DF IDT gate in
/// `idt.rs` is configured to use unconditionally on entry.
pub const DOUBLE_FAULT_IST_INDEX: u8 = 1;

// Descriptor access-byte / flags bits, hand-assembled directly from the
// Intel SDM Vol. 3A ("Segment Descriptors" / "Segment Descriptor Tables") —
// no crate, per this project's standing decision (ADR-0001) to hand-roll
// small, stable, well-documented binary layouts rather than add a dependency.
const PRESENT: u64 = 1 << 47;
const DESCRIPTOR_TYPE_CODE_DATA: u64 = 1 << 44; // S=1: code/data, not a system segment
const READ_WRITE: u64 = 1 << 41; // writable (data) / readable (code)
const EXECUTABLE: u64 = 1 << 43;
const LONG_MODE: u64 = 1 << 53; // L bit: this is a 64-bit code segment

const KERNEL_CODE_ACCESS: u64 =
    PRESENT | DESCRIPTOR_TYPE_CODE_DATA | EXECUTABLE | READ_WRITE | LONG_MODE;
const KERNEL_DATA_ACCESS: u64 = PRESENT | DESCRIPTOR_TYPE_CODE_DATA | READ_WRITE;

/// TSS descriptor type in a system-segment descriptor's type field: "available
/// 64-bit TSS" (Intel SDM Vol. 3A, Table 3-2).
const TSS_TYPE_AVAILABLE: u64 = 0x9 << 40;

#[repr(C)]
struct Gdt {
    /// [null, kernel code, kernel data, TSS low, TSS high] — a TSS descriptor
    /// occupies two 8-byte slots in long mode (it carries a full 64-bit base
    /// address, unlike a normal code/data descriptor).
    entries: [u64; 5],
}

static mut GDT: Gdt = Gdt {
    entries: [0, 0, 0, 0, 0],
};

#[repr(C, packed)]
struct DescriptorTableRegister {
    limit: u16,
    base: u64,
}

/// x86_64 Task State Segment layout (Intel SDM Vol. 3A, Figure 8-11). Every
/// field except `interrupt_stack_table[0]` (IST1) and `iomap_base` (set so
/// the I/O permission bitmap is treated as absent, past the TSS limit) is
/// unused this milestone — no ring transitions, no I/O bitmap.
#[repr(C, packed)]
pub struct TaskStateSegment {
    _reserved0: u32,
    privilege_stack_table: [u64; 3],
    _reserved1: u64,
    interrupt_stack_table: [u64; 7],
    _reserved2: u64,
    _reserved3: u16,
    iomap_base: u16,
}

impl TaskStateSegment {
    const fn new() -> Self {
        TaskStateSegment {
            _reserved0: 0,
            privilege_stack_table: [0; 3],
            _reserved1: 0,
            interrupt_stack_table: [0; 7],
            _reserved2: 0,
            _reserved3: 0,
            iomap_base: size_of::<TaskStateSegment>() as u16,
        }
    }
}

static mut TSS: TaskStateSegment = TaskStateSegment::new();

fn tss_descriptor_low(base: u64, limit: u32) -> u64 {
    ((limit as u64) & 0xFFFF)
        | ((base & 0xFF_FFFF) << 16)
        | TSS_TYPE_AVAILABLE
        | PRESENT
        | ((((limit as u64) >> 16) & 0xF) << 48)
        | (((base >> 24) & 0xFF) << 56)
}

/// Installs the GDT and TSS: points `TSS.ist1` at the top of the dedicated
/// double-fault stack, fills in the GDT (null/code/data/TSS), loads it via
/// `lgdt`, reloads CS via a far return (the only way to change CS in long
/// mode — there is no `mov cs, ...`) and DS/ES/SS/FS/GS via plain `mov`
/// (their contents are not used for anything in 64-bit mode beyond being
/// non-null, but every segment register still needs a valid selector), then
/// loads the TSS selector via `ltr`.
///
/// # Safety
/// Must be called exactly once, early in `kernel_main`, before `idt::init`
/// (the #DF gate's IST index is meaningless without a TSS already loaded to
/// supply IST1's actual stack address) and before anything else relies on
/// the kernel's own segment setup being active.
pub unsafe fn init() {
    unsafe {
        let stack_top = addr_of_mut!(DOUBLE_FAULT_STACK.0) as u64 + DOUBLE_FAULT_STACK_SIZE as u64;
        let tss_ptr = addr_of_mut!(TSS);
        (*tss_ptr).interrupt_stack_table[(DOUBLE_FAULT_IST_INDEX - 1) as usize] = stack_top;

        let tss_base = addr_of!(TSS) as u64;
        let tss_limit = (size_of::<TaskStateSegment>() - 1) as u32;

        let gdt_ptr = addr_of_mut!(GDT);
        (*gdt_ptr).entries[0] = 0;
        (*gdt_ptr).entries[1] = KERNEL_CODE_ACCESS;
        (*gdt_ptr).entries[2] = KERNEL_DATA_ACCESS;
        (*gdt_ptr).entries[3] = tss_descriptor_low(tss_base, tss_limit);
        (*gdt_ptr).entries[4] = tss_base >> 32;

        let gdtr = DescriptorTableRegister {
            limit: (size_of::<Gdt>() - 1) as u16,
            base: addr_of!(GDT) as u64,
        };
        asm!("lgdt [{}]", in(reg) &gdtr, options(nostack, preserves_flags));

        // CS can only be reloaded via a far jump/call/return in long mode.
        // This is the standard technique (the same one the `x86_64` crate's
        // `set_cs` uses, and countless OS-dev references): push the target
        // selector and a return address, then `retfq` pops both and reloads
        // CS as part of the far return.
        asm!(
            "push {sel}",
            "lea {tmp}, [2f + rip]",
            "push {tmp}",
            "retfq",
            "2:",
            sel = in(reg) u64::from(KERNEL_CODE_SELECTOR),
            tmp = lateout(reg) _,
            options(preserves_flags),
        );

        asm!(
            "mov ds, {0:x}",
            "mov es, {0:x}",
            "mov ss, {0:x}",
            "mov fs, {0:x}",
            "mov gs, {0:x}",
            in(reg) KERNEL_DATA_SELECTOR,
            options(nostack, preserves_flags),
        );

        asm!("ltr {0:x}", in(reg) TSS_SELECTOR, options(nostack, preserves_flags));
    }
}
