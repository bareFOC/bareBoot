/* bootloader_ram: this linker RAM region sizes the *bootloader image only*
   (conservative subset). Physical RAM end for app SP validation and
   top-of-RAM mailbox/guard placement is physical_ram (see src/boot.rs
   RAM_BASE/RAM_END) — never derive it from this region's LENGTH. */
MEMORY
{
  BOOT2 (rx)  : ORIGIN = 0x10000000, LENGTH = 0x100
  FLASH (rx)  : ORIGIN = 0x10000100, LENGTH = 28K - 0x100
  STATE (rw)  : ORIGIN = 0x10007000, LENGTH = 4K
  RAM   (rwx) : ORIGIN = 0x20000000, LENGTH = 16K
}

REGION_ALIAS("REGION_TEXT", FLASH);
REGION_ALIAS("REGION_RODATA", FLASH);
REGION_ALIAS("REGION_DATA", RAM);
REGION_ALIAS("REGION_BSS", RAM);
REGION_ALIAS("REGION_HEAP", RAM);
REGION_ALIAS("REGION_STACK", RAM);

/* RP2040 second-stage bootloader (embassy-rp emits the 256 B boot2 blob
 * into .boot2): the bootrom executes it from flash origin, so it must be
 * placed in the BOOT2 region before the vector table — cortex-m-rt's
 * link.x has no .boot2 handling and would otherwise orphan it. */
SECTIONS
{
    .boot2 :
    {
        KEEP(*(.boot2));
    } > BOOT2
}
ASSERT(SIZEOF(.boot2) == 0x100, "RP2040 boot2 must be exactly 256 bytes at flash origin")
