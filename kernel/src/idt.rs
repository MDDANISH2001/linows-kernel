//! Kernel-owned Interrupt Descriptor Table (IDT) + CPU exception handling,
//! per `docs/decisions/0002-gdt-idt-design.md`.
//!
//! M1 had no IDT at all: any CPU exception fell through to firmware's own
//! (by then possibly stale, post-`ExitBootServices`) handler, with nothing
//! diagnosable over serial. This module gives the kernel all 256 IDT
//! entries:
//!
//! - Vectors 0-31 (the CPU-defined exceptions) each get their own tiny
//!   `#[unsafe(naked)]` stub that normalizes the hardware stack frame (CPU
//!   pushes a real error code for only ~10 of the 32 vectors; every other
//!   vector's stub pushes a dummy 0 so every vector leaves an identical
//!   frame shape), pushes its own vector number, and jumps to one shared
//!   assembly trampoline that saves all general-purpose registers and calls
//!   one `extern "C"` Rust dispatcher with a pointer to an `ExceptionFrame`.
//! - Vectors 32-255 (anything else — this kernel does no device-interrupt
//!   remapping this milestone) get their own tiny stub too (none of them
//!   ever carry a real hardware error code, so each just pushes a dummy 0
//!   and its vector number), jumping to a second, simpler shared trampoline
//!   that reports "unexpected interrupt N" the same way.
//!
//! Every one of the 32 exception handlers is unconditionally fatal this
//! milestone: there is no paging, no heap, nothing sensible to resume into
//! for any of them (ADR-0002, "IDT structure", option B). None attempt to
//! resume; all funnel into a serial diagnostic + a controlled QEMU exit.
#![allow(dead_code)]

use crate::gdt::{DOUBLE_FAULT_IST_INDEX, KERNEL_CODE_SELECTOR};
use crate::{qemu_exit, serial_write_hex, serial_write_str, serial_write_u64, EXIT_EXCEPTION};
use core::arch::naked_asm;
use core::mem::size_of;
use core::ptr::{addr_of, addr_of_mut};

const IDT_ENTRIES: usize = 256;
const DOUBLE_FAULT_VECTOR: u64 = 8;
const PAGE_FAULT_VECTOR: u64 = 14;

/// Vector-number -> mnemonic lookup, hand-written per the x86-64 exception
/// list (Intel SDM Vol. 3A, Table 6-1, plus the AMD64-only vectors 28-30).
/// "reserved" marks vectors Intel/AMD have not assigned a meaning to.
const EXCEPTION_MNEMONICS: [&str; 32] = [
    "#DE", "#DB", "NMI", "#BP", "#OF", "#BR", "#UD", "#NM", "#DF", "reserved", "#TS", "#NP", "#SS",
    "#GP", "#PF", "reserved", "#MF", "#AC", "#MC", "#XM", "#VE", "#CP", "reserved", "reserved",
    "reserved", "reserved", "reserved", "reserved", "#HV", "#VC", "#SX", "reserved",
];

/// Whether the CPU itself pushes a real error code for a given exception
/// vector (Intel SDM Vol. 3A, Table 6-1 "Error Code" column, plus AMD64's
/// #VC/#SX). Every other vector's stub pushes a dummy 0 in its place so all
/// 32 vectors leave an identical stack shape for the shared trampoline.
const HAS_ERROR_CODE: [bool; 32] = {
    let mut table = [false; 32];
    table[8] = true;
    table[10] = true;
    table[11] = true;
    table[12] = true;
    table[13] = true;
    table[14] = true;
    table[17] = true;
    table[21] = true;
    table[29] = true;
    table[30] = true;
    table
};

/// The frame a dispatcher sees, built bottom-up on the stack by (in this
/// order) the CPU itself, the per-vector stub, and the shared trampoline.
/// Field order here matches ascending stack address starting at `RSP` when
/// the trampoline hands off to the dispatcher (lowest address first): the
/// trampoline's GPR pushes (in reverse push order), then the stub's
/// vector/error_code pushes, then the hardware-pushed `rip`/`cs`/`rflags`/
/// `rsp`/`ss`.
#[repr(C)]
pub struct ExceptionFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        IdtEntry {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    /// `type_attr = 0x8E`: present (bit 7), DPL 0 (bits 5-6), a 64-bit
    /// interrupt gate (bits 0-3 = 0xE; "interrupt" rather than "trap" so the
    /// CPU clears IF on entry — these handlers never expect to be
    /// re-interrupted, there is no nested-interrupt support this milestone).
    fn new(handler: u64, ist: u8) -> Self {
        IdtEntry {
            offset_low: handler as u16,
            selector: KERNEL_CODE_SELECTOR,
            ist,
            type_attr: 0x8E,
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

#[repr(C, packed)]
struct DescriptorTableRegister {
    limit: u16,
    base: u64,
}

static mut IDT: [IdtEntry; IDT_ENTRIES] = [IdtEntry::missing(); IDT_ENTRIES];

// ---------------------------------------------------------------------
// Shared trampolines
// ---------------------------------------------------------------------

/// Shared path for exception vectors 0-31: saves all GPRs (in reverse of
/// this push order, so `r15` ends up at the lowest address, immediately
/// below the stub-pushed `vector`/`error_code` fields — see
/// `ExceptionFrame`'s field order), points RDI at the resulting frame
/// (System V AMD64's first integer-argument register), and calls the
/// dispatcher.
///
/// In a normal (non-`exception-selftest`) build, `exception_dispatch` never
/// returns (every exception is unconditionally fatal, per this module's doc
/// comment), so this trampoline has no epilogue — there is nothing to
/// resume. The `exception-selftest` build is the one documented exception:
/// its dispatcher deliberately resumes execution after each expected,
/// self-triggered exception so the next case in the matrix can run in the
/// same boot — see `selftest.rs`. That build's trampoline pops the saved
/// GPRs back (in exact reverse of the push order above) and `iretq`s,
/// resuming at whatever `rip` the dispatcher left in the frame.
#[cfg(not(feature = "exception-selftest"))]
#[unsafe(naked)]
unsafe extern "C" fn exception_trampoline() {
    naked_asm!(
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "call {dispatch}",
        dispatch = sym exception_dispatch,
    );
}

#[cfg(feature = "exception-selftest")]
#[unsafe(naked)]
unsafe extern "C" fn exception_trampoline() {
    naked_asm!(
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "call {dispatch}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",
        "add rsp, 16", // discard the vector/error_code slots before iretq
        "iretq",
        dispatch = sym exception_dispatch,
    );
}

/// Shared path for vectors 32-255: identical GPR-saving mechanics to
/// `exception_trampoline`, but hands off to `unexpected_interrupt_dispatch`
/// instead — these vectors are not CPU exceptions, so there is no mnemonic
/// table or CR2 special-case for them, just "which vector fired".
#[unsafe(naked)]
unsafe extern "C" fn generic_interrupt_trampoline() {
    naked_asm!(
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "call {dispatch}",
        dispatch = sym unexpected_interrupt_dispatch,
    );
}

// ---------------------------------------------------------------------
// Per-vector stubs
// ---------------------------------------------------------------------

macro_rules! exception_stub {
    ($name:ident, $vector:expr, has_error_code) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            naked_asm!(
                "push {v}",
                "jmp {trampoline}",
                v = const $vector,
                trampoline = sym exception_trampoline,
            );
        }
    };
    ($name:ident, $vector:expr, no_error_code) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            naked_asm!(
                "push 0",
                "push {v}",
                "jmp {trampoline}",
                v = const $vector,
                trampoline = sym exception_trampoline,
            );
        }
    };
}

macro_rules! generic_stub {
    ($name:ident, $vector:expr) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            naked_asm!(
                "push 0",
                "push {v}",
                "jmp {trampoline}",
                v = const $vector,
                trampoline = sym generic_interrupt_trampoline,
            );
        }
    };
}

exception_stub!(stub_0, 0, no_error_code);
exception_stub!(stub_1, 1, no_error_code);
exception_stub!(stub_2, 2, no_error_code);
exception_stub!(stub_3, 3, no_error_code);
exception_stub!(stub_4, 4, no_error_code);
exception_stub!(stub_5, 5, no_error_code);
exception_stub!(stub_6, 6, no_error_code);
exception_stub!(stub_7, 7, no_error_code);
exception_stub!(stub_8, 8, has_error_code);
exception_stub!(stub_9, 9, no_error_code);
exception_stub!(stub_10, 10, has_error_code);
exception_stub!(stub_11, 11, has_error_code);
exception_stub!(stub_12, 12, has_error_code);
exception_stub!(stub_13, 13, has_error_code);
exception_stub!(stub_14, 14, has_error_code);
exception_stub!(stub_15, 15, no_error_code);
exception_stub!(stub_16, 16, no_error_code);
exception_stub!(stub_17, 17, has_error_code);
exception_stub!(stub_18, 18, no_error_code);
exception_stub!(stub_19, 19, no_error_code);
exception_stub!(stub_20, 20, no_error_code);
exception_stub!(stub_21, 21, has_error_code);
exception_stub!(stub_22, 22, no_error_code);
exception_stub!(stub_23, 23, no_error_code);
exception_stub!(stub_24, 24, no_error_code);
exception_stub!(stub_25, 25, no_error_code);
exception_stub!(stub_26, 26, no_error_code);
exception_stub!(stub_27, 27, no_error_code);
exception_stub!(stub_28, 28, no_error_code);
exception_stub!(stub_29, 29, has_error_code);
exception_stub!(stub_30, 30, has_error_code);
exception_stub!(stub_31, 31, no_error_code);

generic_stub!(generic_stub_32, 32);
generic_stub!(generic_stub_33, 33);
generic_stub!(generic_stub_34, 34);
generic_stub!(generic_stub_35, 35);
generic_stub!(generic_stub_36, 36);
generic_stub!(generic_stub_37, 37);
generic_stub!(generic_stub_38, 38);
generic_stub!(generic_stub_39, 39);
generic_stub!(generic_stub_40, 40);
generic_stub!(generic_stub_41, 41);
generic_stub!(generic_stub_42, 42);
generic_stub!(generic_stub_43, 43);
generic_stub!(generic_stub_44, 44);
generic_stub!(generic_stub_45, 45);
generic_stub!(generic_stub_46, 46);
generic_stub!(generic_stub_47, 47);
generic_stub!(generic_stub_48, 48);
generic_stub!(generic_stub_49, 49);
generic_stub!(generic_stub_50, 50);
generic_stub!(generic_stub_51, 51);
generic_stub!(generic_stub_52, 52);
generic_stub!(generic_stub_53, 53);
generic_stub!(generic_stub_54, 54);
generic_stub!(generic_stub_55, 55);
generic_stub!(generic_stub_56, 56);
generic_stub!(generic_stub_57, 57);
generic_stub!(generic_stub_58, 58);
generic_stub!(generic_stub_59, 59);
generic_stub!(generic_stub_60, 60);
generic_stub!(generic_stub_61, 61);
generic_stub!(generic_stub_62, 62);
generic_stub!(generic_stub_63, 63);
generic_stub!(generic_stub_64, 64);
generic_stub!(generic_stub_65, 65);
generic_stub!(generic_stub_66, 66);
generic_stub!(generic_stub_67, 67);
generic_stub!(generic_stub_68, 68);
generic_stub!(generic_stub_69, 69);
generic_stub!(generic_stub_70, 70);
generic_stub!(generic_stub_71, 71);
generic_stub!(generic_stub_72, 72);
generic_stub!(generic_stub_73, 73);
generic_stub!(generic_stub_74, 74);
generic_stub!(generic_stub_75, 75);
generic_stub!(generic_stub_76, 76);
generic_stub!(generic_stub_77, 77);
generic_stub!(generic_stub_78, 78);
generic_stub!(generic_stub_79, 79);
generic_stub!(generic_stub_80, 80);
generic_stub!(generic_stub_81, 81);
generic_stub!(generic_stub_82, 82);
generic_stub!(generic_stub_83, 83);
generic_stub!(generic_stub_84, 84);
generic_stub!(generic_stub_85, 85);
generic_stub!(generic_stub_86, 86);
generic_stub!(generic_stub_87, 87);
generic_stub!(generic_stub_88, 88);
generic_stub!(generic_stub_89, 89);
generic_stub!(generic_stub_90, 90);
generic_stub!(generic_stub_91, 91);
generic_stub!(generic_stub_92, 92);
generic_stub!(generic_stub_93, 93);
generic_stub!(generic_stub_94, 94);
generic_stub!(generic_stub_95, 95);
generic_stub!(generic_stub_96, 96);
generic_stub!(generic_stub_97, 97);
generic_stub!(generic_stub_98, 98);
generic_stub!(generic_stub_99, 99);
generic_stub!(generic_stub_100, 100);
generic_stub!(generic_stub_101, 101);
generic_stub!(generic_stub_102, 102);
generic_stub!(generic_stub_103, 103);
generic_stub!(generic_stub_104, 104);
generic_stub!(generic_stub_105, 105);
generic_stub!(generic_stub_106, 106);
generic_stub!(generic_stub_107, 107);
generic_stub!(generic_stub_108, 108);
generic_stub!(generic_stub_109, 109);
generic_stub!(generic_stub_110, 110);
generic_stub!(generic_stub_111, 111);
generic_stub!(generic_stub_112, 112);
generic_stub!(generic_stub_113, 113);
generic_stub!(generic_stub_114, 114);
generic_stub!(generic_stub_115, 115);
generic_stub!(generic_stub_116, 116);
generic_stub!(generic_stub_117, 117);
generic_stub!(generic_stub_118, 118);
generic_stub!(generic_stub_119, 119);
generic_stub!(generic_stub_120, 120);
generic_stub!(generic_stub_121, 121);
generic_stub!(generic_stub_122, 122);
generic_stub!(generic_stub_123, 123);
generic_stub!(generic_stub_124, 124);
generic_stub!(generic_stub_125, 125);
generic_stub!(generic_stub_126, 126);
generic_stub!(generic_stub_127, 127);
generic_stub!(generic_stub_128, 128);
generic_stub!(generic_stub_129, 129);
generic_stub!(generic_stub_130, 130);
generic_stub!(generic_stub_131, 131);
generic_stub!(generic_stub_132, 132);
generic_stub!(generic_stub_133, 133);
generic_stub!(generic_stub_134, 134);
generic_stub!(generic_stub_135, 135);
generic_stub!(generic_stub_136, 136);
generic_stub!(generic_stub_137, 137);
generic_stub!(generic_stub_138, 138);
generic_stub!(generic_stub_139, 139);
generic_stub!(generic_stub_140, 140);
generic_stub!(generic_stub_141, 141);
generic_stub!(generic_stub_142, 142);
generic_stub!(generic_stub_143, 143);
generic_stub!(generic_stub_144, 144);
generic_stub!(generic_stub_145, 145);
generic_stub!(generic_stub_146, 146);
generic_stub!(generic_stub_147, 147);
generic_stub!(generic_stub_148, 148);
generic_stub!(generic_stub_149, 149);
generic_stub!(generic_stub_150, 150);
generic_stub!(generic_stub_151, 151);
generic_stub!(generic_stub_152, 152);
generic_stub!(generic_stub_153, 153);
generic_stub!(generic_stub_154, 154);
generic_stub!(generic_stub_155, 155);
generic_stub!(generic_stub_156, 156);
generic_stub!(generic_stub_157, 157);
generic_stub!(generic_stub_158, 158);
generic_stub!(generic_stub_159, 159);
generic_stub!(generic_stub_160, 160);
generic_stub!(generic_stub_161, 161);
generic_stub!(generic_stub_162, 162);
generic_stub!(generic_stub_163, 163);
generic_stub!(generic_stub_164, 164);
generic_stub!(generic_stub_165, 165);
generic_stub!(generic_stub_166, 166);
generic_stub!(generic_stub_167, 167);
generic_stub!(generic_stub_168, 168);
generic_stub!(generic_stub_169, 169);
generic_stub!(generic_stub_170, 170);
generic_stub!(generic_stub_171, 171);
generic_stub!(generic_stub_172, 172);
generic_stub!(generic_stub_173, 173);
generic_stub!(generic_stub_174, 174);
generic_stub!(generic_stub_175, 175);
generic_stub!(generic_stub_176, 176);
generic_stub!(generic_stub_177, 177);
generic_stub!(generic_stub_178, 178);
generic_stub!(generic_stub_179, 179);
generic_stub!(generic_stub_180, 180);
generic_stub!(generic_stub_181, 181);
generic_stub!(generic_stub_182, 182);
generic_stub!(generic_stub_183, 183);
generic_stub!(generic_stub_184, 184);
generic_stub!(generic_stub_185, 185);
generic_stub!(generic_stub_186, 186);
generic_stub!(generic_stub_187, 187);
generic_stub!(generic_stub_188, 188);
generic_stub!(generic_stub_189, 189);
generic_stub!(generic_stub_190, 190);
generic_stub!(generic_stub_191, 191);
generic_stub!(generic_stub_192, 192);
generic_stub!(generic_stub_193, 193);
generic_stub!(generic_stub_194, 194);
generic_stub!(generic_stub_195, 195);
generic_stub!(generic_stub_196, 196);
generic_stub!(generic_stub_197, 197);
generic_stub!(generic_stub_198, 198);
generic_stub!(generic_stub_199, 199);
generic_stub!(generic_stub_200, 200);
generic_stub!(generic_stub_201, 201);
generic_stub!(generic_stub_202, 202);
generic_stub!(generic_stub_203, 203);
generic_stub!(generic_stub_204, 204);
generic_stub!(generic_stub_205, 205);
generic_stub!(generic_stub_206, 206);
generic_stub!(generic_stub_207, 207);
generic_stub!(generic_stub_208, 208);
generic_stub!(generic_stub_209, 209);
generic_stub!(generic_stub_210, 210);
generic_stub!(generic_stub_211, 211);
generic_stub!(generic_stub_212, 212);
generic_stub!(generic_stub_213, 213);
generic_stub!(generic_stub_214, 214);
generic_stub!(generic_stub_215, 215);
generic_stub!(generic_stub_216, 216);
generic_stub!(generic_stub_217, 217);
generic_stub!(generic_stub_218, 218);
generic_stub!(generic_stub_219, 219);
generic_stub!(generic_stub_220, 220);
generic_stub!(generic_stub_221, 221);
generic_stub!(generic_stub_222, 222);
generic_stub!(generic_stub_223, 223);
generic_stub!(generic_stub_224, 224);
generic_stub!(generic_stub_225, 225);
generic_stub!(generic_stub_226, 226);
generic_stub!(generic_stub_227, 227);
generic_stub!(generic_stub_228, 228);
generic_stub!(generic_stub_229, 229);
generic_stub!(generic_stub_230, 230);
generic_stub!(generic_stub_231, 231);
generic_stub!(generic_stub_232, 232);
generic_stub!(generic_stub_233, 233);
generic_stub!(generic_stub_234, 234);
generic_stub!(generic_stub_235, 235);
generic_stub!(generic_stub_236, 236);
generic_stub!(generic_stub_237, 237);
generic_stub!(generic_stub_238, 238);
generic_stub!(generic_stub_239, 239);
generic_stub!(generic_stub_240, 240);
generic_stub!(generic_stub_241, 241);
generic_stub!(generic_stub_242, 242);
generic_stub!(generic_stub_243, 243);
generic_stub!(generic_stub_244, 244);
generic_stub!(generic_stub_245, 245);
generic_stub!(generic_stub_246, 246);
generic_stub!(generic_stub_247, 247);
generic_stub!(generic_stub_248, 248);
generic_stub!(generic_stub_249, 249);
generic_stub!(generic_stub_250, 250);
generic_stub!(generic_stub_251, 251);
generic_stub!(generic_stub_252, 252);
generic_stub!(generic_stub_253, 253);
generic_stub!(generic_stub_254, 254);
generic_stub!(generic_stub_255, 255);

// Plain functions, not `const`/`static` arrays: a function item's address is
// only known at link/load time, not at compile time, so casting one to an
// integer is rejected by rustc's const evaluator ("pointers cannot be cast
// to integers during const eval") wherever it would have to happen as part
// of a const-context initializer — found live, not assumed, the first time
// this module was built. An ordinary function computes the same array at
// runtime instead, where every address is already concrete.
fn exception_stub_addrs() -> [u64; 32] {
    [
        stub_0 as *const () as u64,
        stub_1 as *const () as u64,
        stub_2 as *const () as u64,
        stub_3 as *const () as u64,
        stub_4 as *const () as u64,
        stub_5 as *const () as u64,
        stub_6 as *const () as u64,
        stub_7 as *const () as u64,
        stub_8 as *const () as u64,
        stub_9 as *const () as u64,
        stub_10 as *const () as u64,
        stub_11 as *const () as u64,
        stub_12 as *const () as u64,
        stub_13 as *const () as u64,
        stub_14 as *const () as u64,
        stub_15 as *const () as u64,
        stub_16 as *const () as u64,
        stub_17 as *const () as u64,
        stub_18 as *const () as u64,
        stub_19 as *const () as u64,
        stub_20 as *const () as u64,
        stub_21 as *const () as u64,
        stub_22 as *const () as u64,
        stub_23 as *const () as u64,
        stub_24 as *const () as u64,
        stub_25 as *const () as u64,
        stub_26 as *const () as u64,
        stub_27 as *const () as u64,
        stub_28 as *const () as u64,
        stub_29 as *const () as u64,
        stub_30 as *const () as u64,
        stub_31 as *const () as u64,
    ]
}

fn generic_stub_addrs() -> [u64; 224] {
    [
        generic_stub_32 as *const () as u64,
        generic_stub_33 as *const () as u64,
        generic_stub_34 as *const () as u64,
        generic_stub_35 as *const () as u64,
        generic_stub_36 as *const () as u64,
        generic_stub_37 as *const () as u64,
        generic_stub_38 as *const () as u64,
        generic_stub_39 as *const () as u64,
        generic_stub_40 as *const () as u64,
        generic_stub_41 as *const () as u64,
        generic_stub_42 as *const () as u64,
        generic_stub_43 as *const () as u64,
        generic_stub_44 as *const () as u64,
        generic_stub_45 as *const () as u64,
        generic_stub_46 as *const () as u64,
        generic_stub_47 as *const () as u64,
        generic_stub_48 as *const () as u64,
        generic_stub_49 as *const () as u64,
        generic_stub_50 as *const () as u64,
        generic_stub_51 as *const () as u64,
        generic_stub_52 as *const () as u64,
        generic_stub_53 as *const () as u64,
        generic_stub_54 as *const () as u64,
        generic_stub_55 as *const () as u64,
        generic_stub_56 as *const () as u64,
        generic_stub_57 as *const () as u64,
        generic_stub_58 as *const () as u64,
        generic_stub_59 as *const () as u64,
        generic_stub_60 as *const () as u64,
        generic_stub_61 as *const () as u64,
        generic_stub_62 as *const () as u64,
        generic_stub_63 as *const () as u64,
        generic_stub_64 as *const () as u64,
        generic_stub_65 as *const () as u64,
        generic_stub_66 as *const () as u64,
        generic_stub_67 as *const () as u64,
        generic_stub_68 as *const () as u64,
        generic_stub_69 as *const () as u64,
        generic_stub_70 as *const () as u64,
        generic_stub_71 as *const () as u64,
        generic_stub_72 as *const () as u64,
        generic_stub_73 as *const () as u64,
        generic_stub_74 as *const () as u64,
        generic_stub_75 as *const () as u64,
        generic_stub_76 as *const () as u64,
        generic_stub_77 as *const () as u64,
        generic_stub_78 as *const () as u64,
        generic_stub_79 as *const () as u64,
        generic_stub_80 as *const () as u64,
        generic_stub_81 as *const () as u64,
        generic_stub_82 as *const () as u64,
        generic_stub_83 as *const () as u64,
        generic_stub_84 as *const () as u64,
        generic_stub_85 as *const () as u64,
        generic_stub_86 as *const () as u64,
        generic_stub_87 as *const () as u64,
        generic_stub_88 as *const () as u64,
        generic_stub_89 as *const () as u64,
        generic_stub_90 as *const () as u64,
        generic_stub_91 as *const () as u64,
        generic_stub_92 as *const () as u64,
        generic_stub_93 as *const () as u64,
        generic_stub_94 as *const () as u64,
        generic_stub_95 as *const () as u64,
        generic_stub_96 as *const () as u64,
        generic_stub_97 as *const () as u64,
        generic_stub_98 as *const () as u64,
        generic_stub_99 as *const () as u64,
        generic_stub_100 as *const () as u64,
        generic_stub_101 as *const () as u64,
        generic_stub_102 as *const () as u64,
        generic_stub_103 as *const () as u64,
        generic_stub_104 as *const () as u64,
        generic_stub_105 as *const () as u64,
        generic_stub_106 as *const () as u64,
        generic_stub_107 as *const () as u64,
        generic_stub_108 as *const () as u64,
        generic_stub_109 as *const () as u64,
        generic_stub_110 as *const () as u64,
        generic_stub_111 as *const () as u64,
        generic_stub_112 as *const () as u64,
        generic_stub_113 as *const () as u64,
        generic_stub_114 as *const () as u64,
        generic_stub_115 as *const () as u64,
        generic_stub_116 as *const () as u64,
        generic_stub_117 as *const () as u64,
        generic_stub_118 as *const () as u64,
        generic_stub_119 as *const () as u64,
        generic_stub_120 as *const () as u64,
        generic_stub_121 as *const () as u64,
        generic_stub_122 as *const () as u64,
        generic_stub_123 as *const () as u64,
        generic_stub_124 as *const () as u64,
        generic_stub_125 as *const () as u64,
        generic_stub_126 as *const () as u64,
        generic_stub_127 as *const () as u64,
        generic_stub_128 as *const () as u64,
        generic_stub_129 as *const () as u64,
        generic_stub_130 as *const () as u64,
        generic_stub_131 as *const () as u64,
        generic_stub_132 as *const () as u64,
        generic_stub_133 as *const () as u64,
        generic_stub_134 as *const () as u64,
        generic_stub_135 as *const () as u64,
        generic_stub_136 as *const () as u64,
        generic_stub_137 as *const () as u64,
        generic_stub_138 as *const () as u64,
        generic_stub_139 as *const () as u64,
        generic_stub_140 as *const () as u64,
        generic_stub_141 as *const () as u64,
        generic_stub_142 as *const () as u64,
        generic_stub_143 as *const () as u64,
        generic_stub_144 as *const () as u64,
        generic_stub_145 as *const () as u64,
        generic_stub_146 as *const () as u64,
        generic_stub_147 as *const () as u64,
        generic_stub_148 as *const () as u64,
        generic_stub_149 as *const () as u64,
        generic_stub_150 as *const () as u64,
        generic_stub_151 as *const () as u64,
        generic_stub_152 as *const () as u64,
        generic_stub_153 as *const () as u64,
        generic_stub_154 as *const () as u64,
        generic_stub_155 as *const () as u64,
        generic_stub_156 as *const () as u64,
        generic_stub_157 as *const () as u64,
        generic_stub_158 as *const () as u64,
        generic_stub_159 as *const () as u64,
        generic_stub_160 as *const () as u64,
        generic_stub_161 as *const () as u64,
        generic_stub_162 as *const () as u64,
        generic_stub_163 as *const () as u64,
        generic_stub_164 as *const () as u64,
        generic_stub_165 as *const () as u64,
        generic_stub_166 as *const () as u64,
        generic_stub_167 as *const () as u64,
        generic_stub_168 as *const () as u64,
        generic_stub_169 as *const () as u64,
        generic_stub_170 as *const () as u64,
        generic_stub_171 as *const () as u64,
        generic_stub_172 as *const () as u64,
        generic_stub_173 as *const () as u64,
        generic_stub_174 as *const () as u64,
        generic_stub_175 as *const () as u64,
        generic_stub_176 as *const () as u64,
        generic_stub_177 as *const () as u64,
        generic_stub_178 as *const () as u64,
        generic_stub_179 as *const () as u64,
        generic_stub_180 as *const () as u64,
        generic_stub_181 as *const () as u64,
        generic_stub_182 as *const () as u64,
        generic_stub_183 as *const () as u64,
        generic_stub_184 as *const () as u64,
        generic_stub_185 as *const () as u64,
        generic_stub_186 as *const () as u64,
        generic_stub_187 as *const () as u64,
        generic_stub_188 as *const () as u64,
        generic_stub_189 as *const () as u64,
        generic_stub_190 as *const () as u64,
        generic_stub_191 as *const () as u64,
        generic_stub_192 as *const () as u64,
        generic_stub_193 as *const () as u64,
        generic_stub_194 as *const () as u64,
        generic_stub_195 as *const () as u64,
        generic_stub_196 as *const () as u64,
        generic_stub_197 as *const () as u64,
        generic_stub_198 as *const () as u64,
        generic_stub_199 as *const () as u64,
        generic_stub_200 as *const () as u64,
        generic_stub_201 as *const () as u64,
        generic_stub_202 as *const () as u64,
        generic_stub_203 as *const () as u64,
        generic_stub_204 as *const () as u64,
        generic_stub_205 as *const () as u64,
        generic_stub_206 as *const () as u64,
        generic_stub_207 as *const () as u64,
        generic_stub_208 as *const () as u64,
        generic_stub_209 as *const () as u64,
        generic_stub_210 as *const () as u64,
        generic_stub_211 as *const () as u64,
        generic_stub_212 as *const () as u64,
        generic_stub_213 as *const () as u64,
        generic_stub_214 as *const () as u64,
        generic_stub_215 as *const () as u64,
        generic_stub_216 as *const () as u64,
        generic_stub_217 as *const () as u64,
        generic_stub_218 as *const () as u64,
        generic_stub_219 as *const () as u64,
        generic_stub_220 as *const () as u64,
        generic_stub_221 as *const () as u64,
        generic_stub_222 as *const () as u64,
        generic_stub_223 as *const () as u64,
        generic_stub_224 as *const () as u64,
        generic_stub_225 as *const () as u64,
        generic_stub_226 as *const () as u64,
        generic_stub_227 as *const () as u64,
        generic_stub_228 as *const () as u64,
        generic_stub_229 as *const () as u64,
        generic_stub_230 as *const () as u64,
        generic_stub_231 as *const () as u64,
        generic_stub_232 as *const () as u64,
        generic_stub_233 as *const () as u64,
        generic_stub_234 as *const () as u64,
        generic_stub_235 as *const () as u64,
        generic_stub_236 as *const () as u64,
        generic_stub_237 as *const () as u64,
        generic_stub_238 as *const () as u64,
        generic_stub_239 as *const () as u64,
        generic_stub_240 as *const () as u64,
        generic_stub_241 as *const () as u64,
        generic_stub_242 as *const () as u64,
        generic_stub_243 as *const () as u64,
        generic_stub_244 as *const () as u64,
        generic_stub_245 as *const () as u64,
        generic_stub_246 as *const () as u64,
        generic_stub_247 as *const () as u64,
        generic_stub_248 as *const () as u64,
        generic_stub_249 as *const () as u64,
        generic_stub_250 as *const () as u64,
        generic_stub_251 as *const () as u64,
        generic_stub_252 as *const () as u64,
        generic_stub_253 as *const () as u64,
        generic_stub_254 as *const () as u64,
        generic_stub_255 as *const () as u64,
    ]
}

/// Installs all 256 IDT entries and loads the IDT via `lidt`.
///
/// # Safety
/// Must be called exactly once, early in `kernel_main`, and only after
/// `gdt::init` — the #DF gate's IST index (`DOUBLE_FAULT_IST_INDEX`) is only
/// meaningful once the TSS supplying that IST slot's actual stack address is
/// already loaded.
pub unsafe fn init() {
    unsafe {
        let idt_ptr = addr_of_mut!(IDT);
        let exception_stub_addrs = exception_stub_addrs();
        let generic_stub_addrs = generic_stub_addrs();
        for (vector, &addr) in exception_stub_addrs.iter().enumerate() {
            let ist = if vector as u64 == DOUBLE_FAULT_VECTOR {
                DOUBLE_FAULT_IST_INDEX
            } else {
                0
            };
            (*idt_ptr)[vector] = IdtEntry::new(addr, ist);
        }
        for (offset, &addr) in generic_stub_addrs.iter().enumerate() {
            (*idt_ptr)[32 + offset] = IdtEntry::new(addr, 0);
        }

        let idtr = DescriptorTableRegister {
            limit: (size_of::<[IdtEntry; IDT_ENTRIES]>() - 1) as u16,
            base: addr_of!(IDT) as u64,
        };
        core::arch::asm!("lidt [{}]", in(reg) &idtr, options(nostack, preserves_flags));
    }
}

// ---------------------------------------------------------------------
// Dispatchers (Rust side)
// ---------------------------------------------------------------------

unsafe fn read_cr2() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

unsafe fn print_registers(frame: &ExceptionFrame) {
    unsafe {
        serial_write_str("Linows OS kernel: registers rax=");
        serial_write_hex(frame.rax);
        serial_write_str(" rbx=");
        serial_write_hex(frame.rbx);
        serial_write_str(" rcx=");
        serial_write_hex(frame.rcx);
        serial_write_str(" rdx=");
        serial_write_hex(frame.rdx);
        serial_write_str(" rsi=");
        serial_write_hex(frame.rsi);
        serial_write_str(" rdi=");
        serial_write_hex(frame.rdi);
        serial_write_str(" rbp=");
        serial_write_hex(frame.rbp);
        serial_write_str(" r8=");
        serial_write_hex(frame.r8);
        serial_write_str(" r9=");
        serial_write_hex(frame.r9);
        serial_write_str(" r10=");
        serial_write_hex(frame.r10);
        serial_write_str(" r11=");
        serial_write_hex(frame.r11);
        serial_write_str(" r12=");
        serial_write_hex(frame.r12);
        serial_write_str(" r13=");
        serial_write_hex(frame.r13);
        serial_write_str(" r14=");
        serial_write_hex(frame.r14);
        serial_write_str(" r15=");
        serial_write_hex(frame.r15);
        serial_write_str("\r\n");
    }
}

/// Dispatcher for exception vectors 0-31. Prints a full diagnostic — vector,
/// mnemonic, error code, `rip`/`cs`/`rflags`/`rsp`/`ss`, CR2 for #PF
/// specifically, and every saved GPR — in both builds.
///
/// In a normal build this is unconditionally fatal (see this module's doc
/// comment): no handler attempts to resume, there is nothing sensible to
/// resume into yet (no paging, no heap). In an `exception-selftest` build,
/// control instead passes to `selftest::handle_exception`, which records the
/// fired vector and overwrites the frame's `rip` with the test case's own
/// pre-recorded resume address — `exception_trampoline`'s selftest variant
/// then pops the saved GPRs and `iretq`s back into `selftest::run`'s next
/// test case, instead of exiting. This is the one place this milestone's
/// "every exception handler is unconditionally fatal" policy is
/// deliberately not followed, scoped entirely to test-only code gated behind
/// a default-off feature — see `selftest.rs`'s module doc for why that is
/// still a safe, bounded exception to the policy rather than a reopening of
/// it.
extern "C" fn exception_dispatch(frame: *mut ExceptionFrame) {
    unsafe {
        let vector;
        {
            let frame = &*frame;
            vector = frame.vector;
            let mnemonic = if (vector as usize) < EXCEPTION_MNEMONICS.len() {
                EXCEPTION_MNEMONICS[vector as usize]
            } else {
                "?"
            };

            serial_write_str("Linows OS kernel: EXCEPTION vector=");
            serial_write_u64(vector);
            serial_write_str(" (");
            serial_write_str(mnemonic);
            serial_write_str(") error_code=");
            serial_write_hex(frame.error_code);
            serial_write_str(" rip=");
            serial_write_hex(frame.rip);
            serial_write_str(" cs=");
            serial_write_hex(frame.cs);
            serial_write_str(" rflags=");
            serial_write_hex(frame.rflags);
            serial_write_str(" rsp=");
            serial_write_hex(frame.rsp);
            serial_write_str(" ss=");
            serial_write_hex(frame.ss);
            if vector == PAGE_FAULT_VECTOR {
                serial_write_str(" cr2=");
                serial_write_hex(read_cr2());
            }
            serial_write_str("\r\n");
            print_registers(frame);
        }

        #[cfg(feature = "exception-selftest")]
        {
            crate::selftest::handle_exception(frame);
        }

        #[cfg(not(feature = "exception-selftest"))]
        {
            let _ = vector;
            serial_write_str(
                "Linows OS kernel: halting (unhandled exception, controlled exit)\r\n",
            );
            qemu_exit(EXIT_EXCEPTION);
        }
    }
}

/// Dispatcher for vectors 32-255: these are not CPU exceptions (no device
/// interrupt routing is configured this milestone — PIC/APIC remapping is
/// explicitly out of scope, see ADR-0002), so any delivery here is
/// unexpected. Same "print and exit" policy as `exception_dispatch`.
extern "C" fn unexpected_interrupt_dispatch(frame: *mut ExceptionFrame) -> ! {
    unsafe {
        let frame = &*frame;
        serial_write_str("Linows OS kernel: unexpected interrupt vector=");
        serial_write_u64(frame.vector);
        serial_write_str(" rip=");
        serial_write_hex(frame.rip);
        serial_write_str("\r\n");
        serial_write_str("Linows OS kernel: halting (unhandled exception, controlled exit)\r\n");
        qemu_exit(EXIT_EXCEPTION);
    }
}

/// Test-support only: flips the present bit of the #GP (vector 13) IDT gate.
/// `selftest.rs`'s #DF case uses this to force a double fault: with #GP's own
/// IDT entry marked not-present, a deliberately-triggered #GP cannot be
/// delivered (the CPU faults again just trying to look up the handler for
/// it), and #GP-while-delivering-#GP is one of the combinations the Intel
/// SDM's double-fault matrix (#GP is a "contributory" exception; contributory
/// followed by contributory escalates to #DF) turns into a #DF instead of a
/// plain second #GP. The #DF case always restores this immediately after
/// triggering, regardless of pass/fail, so a real #GP elsewhere in the same
/// test run is still handled normally.
#[cfg(feature = "exception-selftest")]
pub(crate) unsafe fn set_gp_entry_present(present: bool) {
    const GP_VECTOR: usize = 13;
    unsafe {
        let idt_ptr = addr_of_mut!(IDT);
        let mut entry = (*idt_ptr)[GP_VECTOR];
        if present {
            entry.type_attr |= 0x80;
        } else {
            entry.type_attr &= !0x80;
        }
        (*idt_ptr)[GP_VECTOR] = entry;
    }
}
