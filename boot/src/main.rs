//! Linows OS Track B UEFI loader — M1 "first real kernel entry" milestone.
//!
//! What this replaces: `toolchain-smoketest` (M0) never called any real UEFI
//! boot service — it ignored the system table entirely and just did raw serial
//! port I/O before exiting. This binary is the first thing in Track B that
//! actually uses UEFI as a loader is meant to: it reads a *separate* ELF file
//! (`kernel`) off the same volume it was itself loaded from, places its
//! `PT_LOAD` segments at the physical addresses that file's own linker script
//! asked for, builds a `BootInfo`, exits UEFI boot services, and jumps to the
//! kernel's entry point.
//!
//! Sequence (see `efi_main` below for where each step happens):
//! 1. `HandleProtocol(image_handle, EFI_LOADED_IMAGE_PROTOCOL_GUID)` — learn
//!    which device/volume this loader itself was loaded from.
//! 2. `HandleProtocol(device_handle, EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID)` +
//!    `OpenVolume` — get a handle to that volume's root directory.
//! 3. `Open("\\EFI\\BOOT\\KERNEL.ELF")`, `GetInfo` (file size), `AllocatePages`
//!    + `Read` — load the whole kernel ELF file into memory.
//! 4. Parse the ELF header and `PT_LOAD` program headers (`elf.rs`).
//! 5. For each `PT_LOAD` segment: `AllocatePages(AllocateAddress, ...)` at the
//!    segment's own physical address, copy `p_filesz` bytes from the file
//!    buffer, zero the rest (`p_memsz - p_filesz`, i.e. `.bss`).
//! 6. `AllocatePages(AllocateAnyPages, ...)` for the kernel's stack.
//! 7. `GetMemoryMap` + `AllocatePages` for the map buffer + `ExitBootServices`
//!    (with the UEFI-mandated map-key retry loop — see `exit_boot_services`).
//! 8. Jump to the kernel's entry point on its new stack, passing `BootInfo` in
//!    RDI (`jump_to_kernel`).
#![no_std]
#![no_main]

mod efi;
mod elf;

use boot_info::{BootInfo, BOOT_INFO_MAGIC};
use core::arch::asm;
use core::ffi::c_void;
use core::panic::PanicInfo;
use efi::{
    EfiFileProtocol, EfiHandle, EfiLoadedImageProtocol, EfiMemoryDescriptor,
    EfiSimpleFileSystemProtocol, EfiStatus, EfiSystemTable, EFI_ALLOCATE_ADDRESS,
    EFI_FILE_INFO_GUID, EFI_FILE_MODE_READ, EFI_LOADED_IMAGE_PROTOCOL_GUID, EFI_LOADER_DATA,
    EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID, EFI_SUCCESS,
};

const COM1: u16 = 0x3F8;
const DEBUG_EXIT_PORT: u16 = 0xF4;
const LOADER_EXIT_FAILURE: u32 = 0x22; // distinct from kernel's own 0x20/0x21 and smoketest's 0x10/0x11

const PAGE_SIZE: u64 = 4096;
const STACK_PAGES: usize = 16; // 64 KiB kernel stack

unsafe fn outb(port: u16, val: u8) {
    asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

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

/// Print a diagnostic and exit with the loader's own failure code. Every
/// fallible step below calls this on error instead of continuing — "never
/// hide failures" applies just as much to a 20-line loader as to anything else.
unsafe fn die(msg: &str, status: EfiStatus) -> ! {
    serial_write_str("boot: FATAL - ");
    serial_write_str(msg);
    serial_write_str(" (status ");
    serial_write_hex(status as u64);
    serial_write_str(")\r\n");
    qemu_exit(LOADER_EXIT_FAILURE)
}

#[no_mangle]
extern "efiapi" fn efi_main(
    image_handle: EfiHandle,
    system_table: *mut EfiSystemTable,
) -> EfiStatus {
    unsafe {
        serial_init();
        serial_write_str("boot: Linows OS UEFI loader starting\r\n");

        let bs = &*(*system_table).boot_services;

        // Step 1: who loaded us, and from which device/volume.
        let mut loaded_image: *mut c_void = core::ptr::null_mut();
        check(
            (bs.handle_protocol)(
                image_handle,
                &EFI_LOADED_IMAGE_PROTOCOL_GUID,
                &mut loaded_image,
            ),
            "HandleProtocol(LoadedImage) failed",
        );
        let loaded_image = &*(loaded_image as *const EfiLoadedImageProtocol);

        // Step 2: the filesystem on that same device, then its root directory.
        let mut sfs: *mut c_void = core::ptr::null_mut();
        check(
            (bs.handle_protocol)(
                loaded_image.device_handle,
                &EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID,
                &mut sfs,
            ),
            "HandleProtocol(SimpleFileSystem) failed",
        );
        let sfs = &*(sfs as *const EfiSimpleFileSystemProtocol);

        let mut root: *mut EfiFileProtocol = core::ptr::null_mut();
        check(
            (sfs.open_volume)(sfs as *const _ as *mut _, &mut root),
            "OpenVolume failed",
        );

        // Step 3: open and read the kernel ELF file. UEFI file paths are
        // CHAR16 (UTF-16), not UTF-8 — built as a local NUL-terminated array
        // rather than a const, since a plain ASCII-to-u16 widen is all a fixed
        // internal path needs and doing it at runtime avoids fiddly
        // const-generic length bookkeeping for one 21-character string.
        let kernel_path: [u16; 22] = {
            let ascii = b"\\EFI\\BOOT\\KERNEL.ELF\0";
            let mut buf = [0u16; 22];
            let mut i = 0;
            while i < ascii.len() {
                buf[i] = ascii[i] as u16;
                i += 1;
            }
            buf
        };
        let mut kernel_file: *mut EfiFileProtocol = core::ptr::null_mut();
        check(
            ((*root).open)(
                root,
                &mut kernel_file,
                kernel_path.as_ptr(),
                EFI_FILE_MODE_READ,
                0,
            ),
            "Open(KERNEL.ELF) failed — is it on the ESP at \\EFI\\BOOT\\KERNEL.ELF?",
        );

        let file_size = file_size(kernel_file);
        serial_write_str("boot: kernel image is ");
        serial_write_hex(file_size);
        serial_write_str(" bytes\r\n");

        let file_pages = pages_for(file_size);
        let mut file_buf_addr: u64 = 0;
        check(
            (bs.allocate_pages)(
                efi::EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                file_pages,
                &mut file_buf_addr,
            ),
            "AllocatePages(kernel file buffer) failed",
        );
        let file_buf =
            core::slice::from_raw_parts_mut(file_buf_addr as *mut u8, file_size as usize);

        let mut read_size = file_size as usize;
        check(
            ((*kernel_file).read)(
                kernel_file,
                &mut read_size,
                file_buf.as_mut_ptr() as *mut c_void,
            ),
            "Read(KERNEL.ELF) failed",
        );
        ((*kernel_file).close)(kernel_file);

        // Step 4+5: parse the ELF and place each PT_LOAD segment at its own
        // physical address.
        let elf = elf::ElfHeader::parse(&file_buf[..read_size]).unwrap_or_else(|e| {
            serial_write_str("boot: kernel image is not a valid ELF64/x86_64 file: ");
            serial_write_str(match e {
                elf::ElfError::TooShort => "too short",
                elf::ElfError::BadMagic => "bad magic",
                elf::ElfError::NotClass64 => "not ELFCLASS64",
                elf::ElfError::NotLittleEndian => "not little-endian",
                elf::ElfError::NotX86_64 => "not EM_X86_64",
            });
            serial_write_str("\r\n");
            qemu_exit(LOADER_EXIT_FAILURE)
        });

        let entry_point = elf.entry_point();
        serial_write_str("boot: kernel entry point ");
        serial_write_hex(entry_point);
        serial_write_str("\r\n");

        // Allocate ONE contiguous physical region spanning every PT_LOAD
        // segment, rather than one AllocatePages call per segment.
        //
        // Found live, not assumed: the first version of this loop allocated
        // each segment separately at its own `p_paddr`, and the second
        // segment's `AllocatePages(AllocateAddress)` failed with
        // `EFI_NOT_FOUND` — because the linker packs segments tightly and a
        // later segment routinely starts in the middle of the same 4 KiB page
        // the previous segment's own (independently page-rounded) allocation
        // already claimed. Allocating the whole image's address span once,
        // up front, sidesteps that entirely: every byte in range is already
        // ours by the time any segment is copied in.
        let mut min_addr = u64::MAX;
        let mut max_addr = 0u64;
        for seg in elf.load_segments() {
            // kernel/linker.ld links the kernel at a fixed physical=virtual
            // address (no paging of our own is set up this milestone — see
            // that file's header comment). If a segment's vaddr and paddr
            // ever diverge, that assumption is broken and continuing would
            // silently run the kernel at the wrong address relative to its
            // own symbols — fail loudly here instead.
            if seg.p_vaddr != seg.p_paddr {
                die(
                    "kernel segment vaddr != paddr (identity-mapping assumption broken)",
                    0,
                );
            }
            min_addr = min_addr.min(seg.p_paddr);
            max_addr = max_addr.max(seg.p_paddr + seg.p_memsz);
        }
        let region_start = min_addr & !(PAGE_SIZE - 1);
        let mut region_addr = region_start;
        check(
            (bs.allocate_pages)(
                EFI_ALLOCATE_ADDRESS,
                EFI_LOADER_DATA,
                pages_for(max_addr - region_start),
                &mut region_addr,
            ),
            "AllocatePages(kernel image region) failed — does the linker address overlap reserved memory?",
        );

        for seg in elf.load_segments() {
            let dest =
                core::slice::from_raw_parts_mut(seg.p_paddr as *mut u8, seg.p_memsz as usize);
            let src = &file_buf[seg.p_offset as usize..(seg.p_offset + seg.p_filesz) as usize];
            dest[..src.len()].copy_from_slice(src);
            for b in &mut dest[src.len()..] {
                *b = 0; // .bss: memsz - filesz bytes firmware didn't give us file content for
            }
            serial_write_str("boot: loaded segment at ");
            serial_write_hex(seg.p_paddr);
            serial_write_str(" (");
            serial_write_hex(seg.p_memsz);
            serial_write_str(" bytes)\r\n");
        }

        // Step 6: the kernel's own stack. AllocateAnyPages — unlike the kernel
        // image itself, nothing needs this at a fixed address; the loader
        // hands the resulting address straight to the kernel in BootInfo/RDI,
        // it's never looked up independently.
        let mut stack_addr: u64 = 0;
        check(
            (bs.allocate_pages)(
                efi::EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                STACK_PAGES,
                &mut stack_addr,
            ),
            "AllocatePages(kernel stack) failed",
        );
        let stack_top = stack_addr + (STACK_PAGES as u64) * PAGE_SIZE;

        // Step 7: snapshot the memory map and exit boot services.
        let (map_addr, map_size, descriptor_size, descriptor_version, boot_info_addr) =
            build_memory_map_and_exit(bs, image_handle);

        let boot_info_ptr = boot_info_addr as *mut BootInfo;
        boot_info_ptr.write(BootInfo {
            magic: BOOT_INFO_MAGIC,
            memory_map_addr: map_addr,
            memory_map_size: map_size,
            memory_map_descriptor_size: descriptor_size,
            memory_map_descriptor_version: descriptor_version,
            _reserved: 0,
        });

        // Step 8: no more serial/UEFI calls past this point are meaningful to
        // reason about from the loader's side — control is about to leave for
        // good. (The jump itself still uses raw asm, not a Rust call, exactly
        // because a Rust `fn` call assumes the *current* stack and calling
        // convention, neither of which should be assumed once we're
        // deliberately switching both.)
        jump_to_kernel(entry_point, stack_top, boot_info_ptr as *const BootInfo);
    }
}

unsafe fn check(status: EfiStatus, msg: &str) {
    if status != EFI_SUCCESS {
        die(msg, status);
    }
}

/// Real `EFI_FILE_INFO` is variable-length (fixed 80-byte header + a UTF-16
/// `FileName`) — bigger than the fixed 3-field `EfiFileInfo` struct in `efi.rs`
/// declares. Found live, not assumed: an earlier version of this function
/// passed `size_of::<EfiFileInfo>()` (24 bytes) as the buffer size and
/// firmware correctly rejected it with `EFI_BUFFER_TOO_SMALL`, since the real
/// structure it needs to write is far larger. Fix: hand it a buffer
/// generously larger than any real `EFI_FILE_INFO` for a short fixed filename
/// like `KERNEL.ELF` could need, and read the one field we want
/// (`FileSize`, a fixed `u64` at byte offset 8 per the UEFI spec's
/// `EFI_FILE_INFO` layout) directly out of the raw bytes — sidestepping the
/// question of the full struct's exact size entirely.
unsafe fn file_size(file: *mut EfiFileProtocol) -> u64 {
    let mut buf = [0u8; 256];
    let mut buf_size = buf.len();
    let status = ((*file).get_info)(
        file,
        &EFI_FILE_INFO_GUID,
        &mut buf_size,
        buf.as_mut_ptr() as *mut c_void,
    );
    check(status, "GetInfo(EFI_FILE_INFO) failed");
    u64::from_le_bytes(buf[8..16].try_into().unwrap())
}

fn pages_for(bytes: u64) -> usize {
    bytes.div_ceil(PAGE_SIZE) as usize
}

/// `GetMemoryMap` + `ExitBootServices`, including the UEFI-mandated retry: the
/// map's `MapKey` is only valid against the *exact* memory map state at the
/// moment it was read, and allocating the buffer to hold the map is itself a
/// boot-service call that can change the map — so the first `GetMemoryMap` call
/// is just to learn the required size, the buffer for the real map is
/// allocated *after* that, and if `ExitBootServices` rejects a stale key, the
/// whole get-map step is repeated before retrying. This is the single most
/// commonly mis-implemented step in minimal UEFI loaders; it's called out
/// explicitly here rather than folded silently into one call for that reason.
/// Returns `(map_addr, map_size, descriptor_size, descriptor_version, boot_info_addr)`.
///
/// `boot_info_addr` is a *separate*, dedicated page, not packed into the tail
/// of the map buffer. Found live, not assumed: the first version of this
/// function sized the map buffer as `map_size (first-call estimate) + a
/// small fixed slack + size_of::<BootInfo>()`, then placed `BootInfo` at
/// `map_addr + real_map_size` — and the kernel immediately page-faulted
/// reading it. Root cause: `real_map_size` (what the *second*, real
/// `GetMemoryMap` call reports) can legitimately grow to use up all of that
/// slack and more — `EFI_SUCCESS` on that call only guarantees
/// `real_map_size <= buf_size`, not that it leaves `size_of::<BootInfo>()`
/// bytes spare at the end, so `BootInfo` could land partly or wholly past the
/// pages actually allocated. Giving it its own page removes the shared-budget
/// arithmetic entirely rather than trying to size the slack more carefully.
unsafe fn build_memory_map_and_exit(
    bs: &efi::EfiBootServices,
    image_handle: EfiHandle,
) -> (u64, u64, u64, u32, u64) {
    const MAX_ATTEMPTS: u32 = 4;
    for attempt in 0..MAX_ATTEMPTS {
        let mut map_size: usize = 0;
        let mut map_key: usize = 0;
        let mut descriptor_size: usize = 0;
        let mut descriptor_version: u32 = 0;

        // First call: buffer too small on purpose, just to learn `map_size`.
        (bs.get_memory_map)(
            &mut map_size,
            core::ptr::null_mut(),
            &mut map_key,
            &mut descriptor_size,
            &mut descriptor_version,
        );

        // Slack for the handful of extra descriptors these two AllocatePages
        // calls (map buffer + BootInfo page) can themselves add to the map.
        let slack = descriptor_size * 8;
        let map_buf_size = map_size + slack;
        let mut map_buf_addr: u64 = 0;
        check(
            (bs.allocate_pages)(
                efi::EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                pages_for(map_buf_size as u64),
                &mut map_buf_addr,
            ),
            "AllocatePages(memory map buffer) failed",
        );

        let mut boot_info_addr: u64 = 0;
        check(
            (bs.allocate_pages)(
                efi::EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                1,
                &mut boot_info_addr,
            ),
            "AllocatePages(BootInfo page) failed",
        );

        let mut real_map_size = map_buf_size;
        let status = (bs.get_memory_map)(
            &mut real_map_size,
            map_buf_addr as *mut EfiMemoryDescriptor,
            &mut map_key,
            &mut descriptor_size,
            &mut descriptor_version,
        );
        check(status, "GetMemoryMap (real) failed");

        let exit_status = (bs.exit_boot_services)(image_handle, map_key);
        if exit_status == EFI_SUCCESS {
            return (
                map_buf_addr,
                real_map_size as u64,
                descriptor_size as u64,
                descriptor_version,
                boot_info_addr,
            );
        }
        // Stale map key (firmware's memory map changed between our GetMemoryMap
        // and this call, e.g. from the AllocatePages calls above) — the UEFI
        // spec's documented recovery is simply: get a fresh map/key and retry.
        serial_write_str("boot: ExitBootServices rejected stale map key, retrying\r\n");
        let _ = attempt;
    }
    die("ExitBootServices failed after retries", 1)
}

/// Sets up the kernel's own stack and jumps to its entry point with `BootInfo`
/// in RDI (System V AMD64's first integer-argument register — what the
/// kernel's `extern "sysv64" fn kernel_main` expects).
///
/// Raw `asm!`, not a Rust function call, because a normal call assumes it's
/// running on the *current* stack with the *current* calling convention;
/// here we are deliberately replacing both at once. The `push 0` before the
/// jump simulates the return-address push an ordinary `call` instruction
/// would have done, so `kernel_main` sees the same RSP-mod-16 alignment
/// relationship (System V ABI: 16-byte aligned immediately before a `call`,
/// hence 8-mod-16 at the callee's entry) it would if it had been called
/// normally — `kernel_main` doesn't currently use SSE, but getting this right
/// now avoids a landmine the moment it does.
unsafe fn jump_to_kernel(entry: u64, stack_top: u64, boot_info_ptr: *const BootInfo) -> ! {
    asm!(
        // Disable interrupts for this whole post-ExitBootServices window, not
        // just once inside the kernel: nothing has installed our own IDT yet.
        // (A page fault seen during this milestone's bring-up was originally,
        // and wrongly, attributed to a missing `cli` here/in kernel_main —
        // the real cause was the kernel ELF being a PIE needing relocations
        // this loader never applies; see .cargo/config.toml. `cli` is kept
        // regardless, on its own merits: a maskable interrupt landing in
        // firmware's possibly-stale, post-ExitBootServices IDT is a real risk
        // this milestone has no way to handle, even though it isn't what
        // actually went wrong here.)
        "cli",
        "mov rsp, {stack_top}",
        "push 0",
        "jmp {entry}",
        stack_top = in(reg) stack_top,
        entry = in(reg) entry,
        in("rdi") boot_info_ptr as u64,
        options(noreturn),
    );
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    unsafe {
        serial_write_str("boot: PANIC\r\n");
        qemu_exit(LOADER_EXIT_FAILURE);
    }
}
