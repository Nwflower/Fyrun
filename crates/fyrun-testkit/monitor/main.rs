//! Freestanding single-vCPU monitor for the translated-memory differential.
//! Only this guest image runs privileged instructions. No OS or allocator.
#![no_std]
#![no_main]
mod abi;
use abi::*;
use core::arch::{asm, global_asm};

// Exception stacks grow from TSS.RSP0 (16-byte aligned). Save the volatile
// part of the translated register ABI before calling SysV Rust functions.
global_asm!(r#"
.section .entry,"ax"
.global start
.quad {magic}, {version}, image_size
start:
    push rdi
    push rsi
    push r11
    push rax
    call boot
    pop rax
    pop r11
    pop rsi
    pop rdi
    push 0x1b
    push 0xd000
    push 2
    push 0x23
    push {user}
    iretq
.org start - 24 + 0x40
    mov rdx, [rsp + 16]
    push r11
    push rdi
    push rsi
    push rax
    mov rdi, [rsp + 32]
    mov rsi, [rsp + 40]
    call fault
    test eax, eax
    pop rax
    pop rsi
    pop rdi
    pop r11
    jnz terminal
    add rsp, 8
    iretq
terminal:
    add rsp, 8
    jmp complete
.org start - 24 + 0x80
    push r11
    push rdi
    push rsi
    mov rdi, [rsp + 24]
    call remap
    pop rsi
    pop rdi
    pop r11
    iretq
.org start - 24 + 0xc0
complete:
    push r11
    push rdi
    push rsi
    call finish
    pop rsi
    pop rdi
    pop r11
    mov al, 0x5a
    out 0xe9, al
    ud2
.text
"#, user = const USER, magic = const MAGIC, version = const VERSION);

fn read(p: usize) -> u64 {
    // SAFETY: callers use aligned supervisor words in identity-mapped RAM.
    unsafe { (p as *const u64).read_volatile() }
}

fn put(p: usize, v: u64) {
    // SAFETY: fixed monitor-owned slots, with the only vCPU in ring 0.
    unsafe { (p as *mut u64).write_volatile(v) }
}

fn header() -> &'static [u64; WORDS] {
    // SAFETY: initialized and made read-only before entry, never remapped.
    unsafe { &*(BOOT as *const [u64; WORDS]) }
}

fn fail() -> ! {
    put(STATUS, FAILED);
    // SAFETY: reserved error exit, with no continuation.
    unsafe { asm!("out 0xef, al", "ud2", options(noreturn)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    fail()
}

#[unsafe(no_mangle)]
extern "C" fn boot(x1: u64, x2: u64) {
    if header()[12] != x1
        || header()[13] != x2
        || read(IMAGE + 16) != header()[3]
        || read(IMAGE) != MAGIC
        || read(IMAGE + 8) != VERSION
        || !valid(header())
        || read(STATUS) != 0
    {
        fail();
    }
    put(STATUS, READY);
}

fn leaf(va: usize, size: usize) -> usize {
    let shift = size.trailing_zeros();
    let index = |level: u32| ((va >> (shift + level * (shift - 3))) & (size / 8 - 1)) * 8;
    let mut table = ROOT;
    for (level, next) in [(2, 0x24000), (1, 0x28000)] {
        let d = read(table + index(level));
        if d != next | 3 {
            fail();
        }
        table = (d & !3) as usize;
    }
    table + index(0)
}

fn update(size: usize, frame: Option<u64>) {
    for offset in (0..size).step_by(4096) {
        put(
            SHADOW + offset / 512,
            frame.map_or(0, |p| p + offset as u64),
        );
        // SAFETY: in ring 0, invalidate only the designated shadow window.
        unsafe { asm!("invlpg [{}]", in(reg) WINDOW + offset, options(nostack)) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn remap(ip: u64) {
    let h = header();
    if ip != h[9] || read(RESULT) != 1 {
        fail();
    }
    let size = h[5] as usize;
    put(leaf(WINDOW, size), h[7] | 0x443 | (h[8] << 7));
    update(size, None);
}

#[unsafe(no_mangle)]
extern "C" fn fault(error: u64, ip: u64, cs: u64) -> u32 {
    let va: u64;
    // SAFETY: the exception gate has entered ring 0 with interrupts masked.
    unsafe { asm!("mov {}, cr2", out(reg) va, options(nostack, nomem)) }
    let h = header();
    let n = read(RESULT);
    let (expected, disp, pc, flags) = match n {
        0 => (USER as u64, 8, 0, 4),
        1 => (h[9], 8, 12, 4),
        2 if h[8] == 1 => (h[10], 24, 16, 7),
        _ => fail(),
    };
    if (cs & 0xffff, ip, error, va) != (0x23, expected, flags, h[12] + disp) {
        fail();
    }
    let size = h[5] as usize;
    let d = read(leaf(va as usize, size));
    let expected_frame = if n == 0 { h[6] } else { h[7] };
    if d != expected_frame | 0x443 | (if n == 0 { 0 } else { h[8] << 7 }) {
        fail();
    }
    put(RESULT, n + 1);
    put(RESULT + 16, h[11] + pc);
    put(RESULT + 32, va);
    if n == 2 {
        put(RESULT + 24, 1);
        put(RESULT + 40, (0x24 << 26) | (1 << 25) | (1 << 6) | 15);
        return 1;
    }
    let access = if d & 0x80 == 0 { 7 } else { 5 };
    update(size, Some((d & !(size as u64 - 1)) | (1 << 63) | access));
    0
}

#[unsafe(no_mangle)]
extern "C" fn finish() {
    if read(RESULT) != 2 + header()[8] || read(STATUS) != READY {
        fail();
    }
    put(STATUS, COMPLETE);
}
