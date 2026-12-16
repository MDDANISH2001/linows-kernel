//! Minimal ELF64 parsing — just enough to load a freestanding kernel image: the
//! file header (to find the entry point and the program header table) and
//! `PT_LOAD` program headers (to find which bytes go where in memory).
//!
//! Deliberately hand-rolled rather than depending on an `elf`/`goblin`/`xmas-elf`
//! crate: the same "avoid an unreviewed new dependency, keep the mechanism
//! visible" reasoning as `efi.rs`, and the subset of ELF64 this loader actually
//! needs is small and fixed-size enough that manual parsing is simpler, not
//! harder, than wiring up a general-purpose crate.
//!
//! Reads fields with `u64::from_le_bytes`/`u32::from_le_bytes` on byte slices
//! rather than casting the buffer to a `#[repr(C)]` struct pointer — the file
//! buffer the loader reads into has no particular alignment guarantee, and
//! byte-wise reads sidestep that question entirely rather than requiring the
//! caller to prove 8-byte alignment.

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;
pub const PT_LOAD: u32 = 1;

pub struct ElfHeader<'a> {
    data: &'a [u8],
}

#[derive(Debug)]
pub enum ElfError {
    TooShort,
    BadMagic,
    NotClass64,
    NotLittleEndian,
    NotX86_64,
}

impl<'a> ElfHeader<'a> {
    /// Validates the 64-byte ELF64 file header and returns a view over it.
    /// Does not yet touch the program header table.
    pub fn parse(data: &'a [u8]) -> Result<Self, ElfError> {
        if data.len() < 64 {
            return Err(ElfError::TooShort);
        }
        if data[0..4] != ELF_MAGIC {
            return Err(ElfError::BadMagic);
        }
        if data[4] != ELFCLASS64 {
            return Err(ElfError::NotClass64);
        }
        if data[5] != ELFDATA2LSB {
            return Err(ElfError::NotLittleEndian);
        }
        let e_machine = u16::from_le_bytes([data[18], data[19]]);
        if e_machine != EM_X86_64 {
            return Err(ElfError::NotX86_64);
        }
        Ok(ElfHeader { data })
    }

    pub fn entry_point(&self) -> u64 {
        u64::from_le_bytes(self.data[24..32].try_into().unwrap())
    }

    fn phoff(&self) -> u64 {
        u64::from_le_bytes(self.data[32..40].try_into().unwrap())
    }

    fn phentsize(&self) -> u16 {
        u16::from_le_bytes(self.data[54..56].try_into().unwrap())
    }

    fn phnum(&self) -> u16 {
        u16::from_le_bytes(self.data[56..58].try_into().unwrap())
    }

    /// Iterates the file's program headers, yielding only `PT_LOAD` entries
    /// (the only segment type this loader's acceptance criteria require it to
    /// handle — a freestanding kernel image built by our own linker script has
    /// no dynamic-linking, note, or other segment types to worry about).
    pub fn load_segments(&self) -> impl Iterator<Item = ProgramHeader> + 'a {
        let data = self.data;
        let phoff = self.phoff() as usize;
        let phentsize = self.phentsize() as usize;
        let phnum = self.phnum() as usize;
        (0..phnum).filter_map(move |i| {
            let start = phoff + i * phentsize;
            let entry = &data[start..start + 56];
            let p_type = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            if p_type != PT_LOAD {
                return None;
            }
            Some(ProgramHeader {
                p_offset: u64::from_le_bytes(entry[8..16].try_into().unwrap()),
                p_vaddr: u64::from_le_bytes(entry[16..24].try_into().unwrap()),
                p_paddr: u64::from_le_bytes(entry[24..32].try_into().unwrap()),
                p_filesz: u64::from_le_bytes(entry[32..40].try_into().unwrap()),
                p_memsz: u64::from_le_bytes(entry[40..48].try_into().unwrap()),
            })
        })
    }
}

#[derive(Clone, Copy)]
pub struct ProgramHeader {
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
}
