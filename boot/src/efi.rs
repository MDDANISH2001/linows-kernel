//! Hand-rolled minimal UEFI bindings — deliberately separate from `main.rs`'s
//! loader logic (per the owner's explicit request), so the raw spec-level
//! interface can be inspected on its own.
//!
//! These types mirror the UEFI Specification's own C structure declarations
//! field-for-field: same field order, same underlying integer widths, `#[repr(C)]`
//! throughout. `#[repr(C)]` is what makes this safe to do in Rust at all — it
//! tells rustc to lay the struct out exactly as a C compiler would for the same
//! field list (System V AMD64 alignment rules), which is the only way a struct
//! Rust defines can be read directly out of memory firmware itself wrote.
//! `extern "efiapi"` on every function-pointer type is the matching piece for
//! *calls*: it's the calling-convention UEFI actually uses (Microsoft x64 ABI,
//! not System V, even on non-Windows hosts) — Rust has this exact ABI name
//! built in specifically for UEFI code.
//!
//! Where a field's own size is a stable, independently-known constant (cited
//! inline), a `const _: () = assert!(...)` checks it at compile time. Where it
//! isn't (no solid independent cross-check from memory alone), that's said
//! explicitly instead of silently asserting something unverified — those
//! structs are verified empirically instead, by the real QEMU+OVMF boot test
//! this milestone's acceptance criteria require.
#![allow(dead_code)]

use core::ffi::c_void;

pub type EfiStatus = usize;
pub const EFI_SUCCESS: EfiStatus = 0;

pub type EfiHandle = *mut c_void;

/// `EFI_GUID`: 128-bit identifier, same layout UEFI uses everywhere (protocol
/// IDs, file-info-type IDs, ...).
#[repr(C)]
pub struct EfiGuid(pub u32, pub u16, pub u16, pub [u8; 8]);

const _: () = assert!(core::mem::size_of::<EfiGuid>() == 16); // UEFI Spec, "GUID and Time Formats"

pub const EFI_LOADED_IMAGE_PROTOCOL_GUID: EfiGuid = EfiGuid(
    0x5B1B31A1,
    0x9562,
    0x11D2,
    [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

pub const EFI_SIMPLE_FILE_SYSTEM_PROTOCOL_GUID: EfiGuid = EfiGuid(
    0x964E5B22,
    0x6459,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

pub const EFI_FILE_INFO_GUID: EfiGuid = EfiGuid(
    0x09576E92,
    0x6D3F,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

/// `EFI_TABLE_HEADER` — common header at the start of every UEFI table.
#[repr(C)]
pub struct EfiTableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub reserved: u32,
}

const _: () = assert!(core::mem::size_of::<EfiTableHeader>() == 24); // UEFI Spec §4.2

/// `EFI_MEMORY_DESCRIPTOR`. Re-declared here (rather than imported from
/// `boot-info`) because this one needs to match what `GetMemoryMap` writes into
/// raw memory *before* we've even built a `BootInfo` to put it in — keeping the
/// EFI-facing type local to this module is the point of the module split.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiMemoryDescriptor {
    pub ty: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub number_of_pages: u64,
    pub attribute: u64,
}

const _: () = assert!(core::mem::size_of::<EfiMemoryDescriptor>() == 40); // UEFI Spec §7.2

pub const EFI_ALLOCATE_ANY_PAGES: u32 = 0; // EFI_ALLOCATE_TYPE: AllocateAnyPages
pub const EFI_ALLOCATE_ADDRESS: u32 = 2; // EFI_ALLOCATE_TYPE: AllocateAddress
pub const EFI_LOADER_DATA: u32 = 2; // EFI_MEMORY_TYPE: EfiLoaderData

type AllocatePagesFn = unsafe extern "efiapi" fn(
    alloc_type: u32,
    memory_type: u32,
    pages: usize,
    memory: *mut u64,
) -> EfiStatus;
type GetMemoryMapFn = unsafe extern "efiapi" fn(
    memory_map_size: *mut usize,
    memory_map: *mut EfiMemoryDescriptor,
    map_key: *mut usize,
    descriptor_size: *mut usize,
    descriptor_version: *mut u32,
) -> EfiStatus;
type ExitBootServicesFn =
    unsafe extern "efiapi" fn(image_handle: EfiHandle, map_key: usize) -> EfiStatus;
type HandleProtocolFn = unsafe extern "efiapi" fn(
    handle: EfiHandle,
    protocol: *const EfiGuid,
    interface: *mut *mut c_void,
) -> EfiStatus;

/// `EFI_BOOT_SERVICES`. Every field below is exactly one 8-byte slot (every real
/// field in this table is either a pointer or a function pointer, both 8 bytes on
/// x86_64), in the exact order the UEFI Specification's "Services — Boot
/// Services" chapter declares them. Only the four we actually call are given a
/// real function-pointer type; the rest are typed as opaque `usize` slots purely
/// to hold their place in the layout — `#[repr(C)]` only needs the right *count,
/// order and size* per slot to get the offsets of AllocatePages/GetMemoryMap/
/// ExitBootServices/HandleProtocol right, not a real type for slots we never
/// touch.
#[repr(C)]
pub struct EfiBootServices {
    pub hdr: EfiTableHeader,

    _raise_tpl: usize,
    _restore_tpl: usize,

    pub allocate_pages: AllocatePagesFn,
    _free_pages: usize,
    pub get_memory_map: GetMemoryMapFn,
    _allocate_pool: usize,
    _free_pool: usize,

    _create_event: usize,
    _set_timer: usize,
    _wait_for_event: usize,
    _signal_event: usize,
    _close_event: usize,
    _check_event: usize,

    _install_protocol_interface: usize,
    _reinstall_protocol_interface: usize,
    _uninstall_protocol_interface: usize,
    pub handle_protocol: HandleProtocolFn,
    _reserved: usize,
    _register_protocol_notify: usize,
    _locate_handle: usize,
    _locate_device_path: usize,
    _install_configuration_table: usize,

    _load_image: usize,
    _start_image: usize,
    _exit: usize,
    _unload_image: usize,
    pub exit_boot_services: ExitBootServicesFn,

    _get_next_monotonic_count: usize,
    _stall: usize,
    _set_watchdog_timer: usize,

    _connect_controller: usize,
    _disconnect_controller: usize,

    _open_protocol: usize,
    _close_protocol: usize,
    _open_protocol_information: usize,

    _protocols_per_handle: usize,
    _locate_handle_buffer: usize,
    _locate_protocol: usize,
    _install_multiple_protocol_interfaces: usize,
    _uninstall_multiple_protocol_interfaces: usize,

    _calculate_crc32: usize,

    _copy_mem: usize,
    _set_mem: usize,
    _create_event_ex: usize,
}

// Practical verification: EFI_BOOT_SERVICES' total size on x86_64 is a widely
// published, stable constant (0x178 = 376 bytes — cited across the UEFI spec,
// edk2's MdePkg headers, and gnu-efi). 24 (header) + 44 slots * 8 bytes = 376.
// If a slot was miscounted or misordered above, this is the first thing that
// catches it, at compile time, before anything boots.
const _: () = assert!(core::mem::size_of::<EfiBootServices>() == 376);

/// `EFI_SYSTEM_TABLE`. We only ever read `boot_services` out of this; every
/// other field is an opaque placeholder slot for the same reason as above.
#[repr(C)]
pub struct EfiSystemTable {
    pub hdr: EfiTableHeader,
    _firmware_vendor: usize,
    _firmware_revision: u32,
    _console_in_handle: usize,
    _con_in: usize,
    _console_out_handle: usize,
    _con_out: usize,
    _standard_error_handle: usize,
    _std_err: usize,
    _runtime_services: usize,
    pub boot_services: *mut EfiBootServices,
    _number_of_table_entries: usize,
    _configuration_table: usize,
}

// Practical verification: 0x78 = 120 bytes is the widely published size of
// EFI_SYSTEM_TABLE on x86_64.
const _: () = assert!(core::mem::size_of::<EfiSystemTable>() == 120);

/// `EFI_LOADED_IMAGE_PROTOCOL`. Only `device_handle` is actually used (to open
/// the same volume this loader was itself loaded from); the rest are placeholder
/// slots. **Not independently size-cross-checked against a published constant**
/// the way the structs above are — its correctness here rests on the field
/// order/types matching the UEFI Specification's declaration, verified
/// empirically by this milestone's QEMU+OVMF boot test actually reading a live
/// `DeviceHandle` successfully, not by a compile-time size assertion.
#[repr(C)]
pub struct EfiLoadedImageProtocol {
    pub revision: u32,
    _parent_handle: usize,
    _system_table: usize,
    pub device_handle: EfiHandle,
    _file_path: usize,
    _reserved: usize,
    _load_options_size: u32,
    _load_options: usize,
    _image_base: usize,
    _image_size: u64,
    _image_code_type: u32,
    _image_data_type: u32,
    _unload: usize,
}

type OpenVolumeFn = unsafe extern "efiapi" fn(
    this: *mut EfiSimpleFileSystemProtocol,
    root: *mut *mut EfiFileProtocol,
) -> EfiStatus;

/// `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL`. Same empirical-verification note as
/// `EfiLoadedImageProtocol` above applies here.
#[repr(C)]
pub struct EfiSimpleFileSystemProtocol {
    pub revision: u64,
    pub open_volume: OpenVolumeFn,
}

type FileOpenFn = unsafe extern "efiapi" fn(
    this: *mut EfiFileProtocol,
    new_handle: *mut *mut EfiFileProtocol,
    file_name: *const u16,
    open_mode: u64,
    attributes: u64,
) -> EfiStatus;
type FileCloseFn = unsafe extern "efiapi" fn(this: *mut EfiFileProtocol) -> EfiStatus;
type FileReadFn = unsafe extern "efiapi" fn(
    this: *mut EfiFileProtocol,
    buffer_size: *mut usize,
    buffer: *mut c_void,
) -> EfiStatus;
type FileGetInfoFn = unsafe extern "efiapi" fn(
    this: *mut EfiFileProtocol,
    information_type: *const EfiGuid,
    buffer_size: *mut usize,
    buffer: *mut c_void,
) -> EfiStatus;

pub const EFI_FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;

/// `EFI_FILE_PROTOCOL`. Only the first five function slots after `Revision`
/// (Open, Close, Delete, Read, Write) plus GetPosition/SetPosition/GetInfo are
/// declared — `Delete`/`Write`/`GetPosition`/`SetPosition` as opaque placeholders
/// since this loader only ever reads. Trailing fields past `GetInfo`
/// (`SetInfo`/`Flush`/rev-2 extensions) are omitted entirely: since this struct
/// is only ever read through a firmware-owned pointer, never instantiated or
/// sized by us, omitting unused trailing fields is harmless — there is no
/// `size_of::<EfiFileProtocol>()` call anywhere in this codebase relying on it
/// matching firmware's real (larger) struct.
#[repr(C)]
pub struct EfiFileProtocol {
    pub revision: u64,
    pub open: FileOpenFn,
    pub close: FileCloseFn,
    _delete: usize,
    pub read: FileReadFn,
    _write: usize,
    _get_position: usize,
    _set_position: usize,
    pub get_info: FileGetInfoFn,
}

/// `EFI_FILE_INFO`, as returned by `GetInfo(EFI_FILE_INFO_GUID, ...)`. Only
/// `file_size` is used; `create_time`/`last_access_time`/`modification_time`
/// (each a 16-byte `EFI_TIME`) and the variable-length `FileName` are left out
/// since nothing here reads them — harmless for the same reason as
/// `EfiFileProtocol` above (read-only, firmware-owned memory, never sized by us).
#[repr(C)]
pub struct EfiFileInfo {
    pub size: u64,
    pub file_size: u64,
    pub physical_size: u64,
}
