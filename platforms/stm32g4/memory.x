MEMORY
{
  /* Bootloader slot: 16 KiB at the flash base (0x0800_0000 .. 0x0800_4000).
     The commit journal (one 2 KiB page) and app slot follow; this file is
     only the fallback for a build with no BAREBOOT_CONFIG (build.rs emits the
     real memory.x from the .cfg). */
  FLASH : ORIGIN = 0x08000000, LENGTH = 16K
  /* Reserve the top 48 bytes (0x2000_7FD0..0x2000_8000) for BootLoopGuard +
     SoftResetMailbox. */
  RAM   : ORIGIN = 0x20000000, LENGTH = 32720
}
_stack_start = 0x20007FD0;
