/* CH32V203 bootloader linker map: FLASH is the boot slot only (28 KiB,
 * BOOT_SIZE in src/lib.rs) so a growing bootloader fails to link instead
 * of silently overlapping the commit journal; RAM excludes the top
 * 48 bytes standardized for [guard 16 B][mailbox 32 B] at RAM_END-48/-32. */
MEMORY
{
  FLASH (rx) : ORIGIN = 0x08000000, LENGTH = 28K
  RAM (rwx) : ORIGIN = 0x20000000, LENGTH = 20K - 48
}
REGION_ALIAS("REGION_TEXT", FLASH);
REGION_ALIAS("REGION_RODATA", FLASH);
REGION_ALIAS("REGION_DATA", RAM);
REGION_ALIAS("REGION_BSS", RAM);
REGION_ALIAS("REGION_HEAP", RAM);
REGION_ALIAS("REGION_STACK", RAM);
