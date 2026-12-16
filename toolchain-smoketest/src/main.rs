//! M0 toolchain smoke test — see Cargo.toml description. Boots as a UEFI application
//! under QEMU+OVMF, writes a fixed string to the ISA serial port (COM1), then signals
//! success via QEMU's isa-debug-exit device and halts. Zero kernel functionality.
//!
//! Verified booting under QEMU+OVMF on real toolchain (rustc 1.100.1, QEMU 10.2.1) during
//! M0 — see docs/architecture/m0-verification-report.md in the customOS repo.
#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;

const COM1: u16 = 0x3F8;
const DEBUG_EXIT_PORT: u16 = 0xF4;
const EXIT_SUCCESS: u32 = 0x10;

unsafe fn outb(port: u16, val: u8) {
    asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

/// Standard 8250/16450 UART init: 38400 baud, 8N1, no interrupts, FIFO off.
/// Done unconditionally — OVMF's own serial init state can't be relied on.
unsafe fn serial_init() {
    outb(COM1 + 1, 0x00); // disable interrupts
    outb(COM1 + 3, 0x80); // enable DLAB (set baud rate divisor)
    outb(COM1, 0x03); // divisor low byte (38400 baud)
    outb(COM1 + 1, 0x00); // divisor high byte
    outb(COM1 + 3, 0x03); // 8 bits, no parity, one stop bit
    outb(COM1 + 2, 0xC7); // enable FIFO, clear, 14-byte threshold
    outb(COM1 + 4, 0x0B); // IRQs enabled, RTS/DSR set
}

unsafe fn serial_write_str(s: &str) {
    for b in s.bytes() {
        outb(COM1, b);
    }
}

unsafe fn qemu_exit(code: u32) -> ! {
    outb(DEBUG_EXIT_PORT, code as u8);
    loop {
        asm!("hlt", options(nomem, nostack));
    }
}

#[no_mangle]
extern "efiapi" fn efi_main(
    _image_handle: *mut core::ffi::c_void,
    _system_table: *mut core::ffi::c_void,
) -> usize {
    unsafe {
        serial_init();
        serial_write_str("customOS toolchain smoketest: OK\r\n");
        qemu_exit(EXIT_SUCCESS);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    unsafe {
        serial_write_str("customOS toolchain smoketest: PANIC\r\n");
        qemu_exit(0x11); // distinct failure code from a clean run
    }
}
