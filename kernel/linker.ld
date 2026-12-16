/* Linker script for the Linows OS kernel image.
 *
 * The kernel is linked to run at a fixed physical=virtual address, 1 MiB
 * (0x100000). This is the traditional, well-established "kernel at 1 MiB"
 * convention (same address the Multiboot spec has used for decades) precisely
 * because it reliably falls in conventional/free RAM on essentially every
 * x86_64 UEFI firmware, sitting above the low-memory region firmware/BIOS
 * structures often occupy. `boot` (the loader) asks the firmware for pages at
 * exactly this physical address via `AllocatePages(AllocateAddress, ...)`, so
 * loader and kernel must agree on it — this script is the kernel-side half of
 * that agreement.
 *
 * No paging is set up by this kernel yet (see Cargo.toml non-goals): it keeps
 * running under whatever page tables the UEFI firmware already had active at
 * entry, which identity-map (or near enough) all RAM the loader was able to
 * allocate from in the first place, so physical == virtual holds here.
 */

ENTRY(kernel_main)

KERNEL_LOAD_ADDR = 0x100000;

SECTIONS
{
    . = KERNEL_LOAD_ADDR;

    .text : {
        *(.text .text.*)
    }

    .rodata : {
        *(.rodata .rodata.*)
    }

    .data : {
        *(.data .data.*)
    }

    .bss : {
        *(COMMON)
        *(.bss .bss.*)
    }

    /* Discard sections we don't need in a freestanding kernel image and that
     * would otherwise just add unused bytes (or confuse naive ELF loaders) to
     * the file. */
    /DISCARD/ : {
        *(.comment)
        *(.eh_frame)
        *(.note.*)
    }
}
