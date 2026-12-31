ENTRY(start)
SECTIONS {
  . = 0x30000;
  .text : { KEEP(*(.entry)) *(.text .text.*) }
  .rodata : { *(.rodata .rodata.*) }
  .data : { *(.data .data.* .got .got.*) }
  .bss : { *(.bss .bss.* COMMON) }
  image_size = . - 0x30000;
  ASSERT(SIZEOF(.bss) == 0, "monitor requires zero-initialized storage")
  ASSERT(. <= 0x34000, "monitor exceeds reserved pages")
  /DISCARD/ : { *(.eh_frame*) *(.comment*) *(.note*) }
}
