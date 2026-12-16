//! Shared ABI between `boot` (the UEFI loader) and `kernel`. See Cargo.toml for why
//! this is its own crate instead of being duplicated in both.
#![no_std]

/// Magic value the kernel checks immediately on entry, so a loader/kernel ABI
/// mismatch (wrong struct version, corrupted handoff) fails loudly instead of the
/// kernel silently trusting whatever bytes happen to be in its entry register.
pub const BOOT_INFO_MAGIC: u64 = 0x4C49_4E4F_5753_4249; // ASCII "LINOWSBI", read as little-endian bytes

/// One entry of the raw UEFI memory map, laid out to match `EFI_MEMORY_DESCRIPTOR`
/// field-for-field (UEFI Spec, "Memory Allocation Services"): `Type` is UINT32,
/// then natural alignment pads 4 bytes before the UINT64 fields that follow.
/// `#[repr(C)]` + matching field types makes the Rust compiler compute that padding
/// itself, identically to how a C compiler would for the same declaration order.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiMemoryDescriptor {
    pub ty: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub number_of_pages: u64,
    pub attribute: u64,
}

// Practical verification (per the owner's requirement to check offsets/sizes where
// possible): EFI_MEMORY_DESCRIPTOR's size is a widely published, stable constant
// across the UEFI spec and every major implementation (edk2, gnu-efi) — 40 bytes.
// If this assertion ever fails, the field list above has drifted from the spec.
const _: () = assert!(core::mem::size_of::<EfiMemoryDescriptor>() == 40);

/// What the loader hands the kernel in RDI (the first integer argument register
/// under the System V AMD64 calling convention the kernel entry point uses),
/// immediately after `ExitBootServices` succeeds.
///
/// Every pointer this struct contains was allocated by the loader as
/// `EfiLoaderData` before `ExitBootServices` — that class of memory is explicitly
/// *not* reclaimed by firmware, so it stays valid for the kernel to read after boot
/// services have exited and the firmware is no longer in control.
#[repr(C)]
pub struct BootInfo {
    pub magic: u64,

    /// Physical address of the raw EFI memory map array the loader captured right
    /// before `ExitBootServices`.
    pub memory_map_addr: u64,
    /// Total size in bytes of that array.
    pub memory_map_size: u64,
    /// Size in bytes of *each* entry, as reported by `GetMemoryMap` — the UEFI
    /// spec explicitly allows this to be larger than
    /// `size_of::<EfiMemoryDescriptor>()` in future firmware revisions, so
    /// callers must stride by this reported value, never by `sizeof`.
    pub memory_map_descriptor_size: u64,
    pub memory_map_descriptor_version: u32,
    pub _reserved: u32,
}

impl BootInfo {
    /// Number of memory-map entries, computed from the firmware-reported stride,
    /// not from `sizeof::<EfiMemoryDescriptor>()` (see field doc above).
    pub fn memory_map_len(&self) -> usize {
        if self.memory_map_descriptor_size == 0 {
            return 0;
        }
        (self.memory_map_size / self.memory_map_descriptor_size) as usize
    }

    /// # Safety
    /// The caller must ensure `memory_map_addr` still points at
    /// `memory_map_size` valid, readable bytes — true for a `BootInfo` that just
    /// arrived from a correct `boot` handoff.
    pub unsafe fn memory_map(&self) -> impl Iterator<Item = &EfiMemoryDescriptor> {
        let base = self.memory_map_addr as *const u8;
        let stride = self.memory_map_descriptor_size as usize;
        let len = self.memory_map_len();
        (0..len).map(move |i| &*(base.add(i * stride).cast::<EfiMemoryDescriptor>()))
    }
}
