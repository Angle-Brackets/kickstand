.section .rodata, "a", %progbits
.align 2

.global __module_header
__module_header:
	.ascii "MOD0"
	.word __dynamic_start - __module_header
	.word __bss_start - __module_header
	.word __bss_end - __module_header
	.word __eh_frame_hdr_start - __module_header
	.word __eh_frame_hdr_end - __module_header
	.word 0 // Runtime-generated module object offset, unused

	// libnx's MOD0 extensions. LNY0 (GOT) and LNY1 (RELRO) are left blank: the target's linker script has no
	// symbols for them. hbmenu reads LNY2 at MOD0+0x34 and warns about the ABI if it is missing.
	.space 24
	.ascii "LNY2"
	.word 1 // ABI revision: 1 = the TLS layout for 21.0.0+ (our thread vars are only at TLS+0x1E0..0x200)
	.word 0 // Reserved
