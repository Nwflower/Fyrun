//! Freestanding monitor. The only vCPU runs trusted, generated code in ring 3.
#![no_std]
#![no_main]
mod abi;
mod walk;
use abi::*;
use core::arch::{asm, global_asm};
use walk::{Access, Fault, Mapping, Regime};

// Preserve every SysV volatile GPR, including the JIT's R10 context.
// A ring change pushes five words, #PF pushes one more. Align for CALL.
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
.org start - {entry} + 0x40
    jmp page_fault
.org start - {entry} + 0x80
    jmp invalidate
.org start - {entry} + 0xc0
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
.org start - {entry} + 0x100
    push rax
    call slow
    ud2
.text
.macro save
    push rax
    push rcx
    push rdx
    push rdi
    push rsi
    push r8
    push r9
    push r10
    push r11
.endm
.macro restore
    pop r11
    pop r10
    pop r9
    pop r8
    pop rsi
    pop rdi
    pop rdx
    pop rcx
    pop rax
.endm
page_fault:
    save
    push rax
    mov rdi, [rsp+80]
    mov rsi, [rsp+88]
    mov rdx, [rsp+96]
    call fault
    test rax, rax
    jz 1f
    mov [rsp+88], rax
1:
    pop rax
    restore
    add rsp, 8
    iretq
invalidate:
    save
    mov rdi, [rsp+72]
    call remap
    restore
    iretq
.purgem save
.purgem restore
"#, entry = const ENTRY, user = const USER, magic = const MAGIC, version = const VERSION);

fn read(p: usize) -> u64 {
    // SAFETY: callers use aligned supervisor words in identity-mapped RAM.
    unsafe { (p as *const u64).read_volatile() }
}

fn put(p: usize, v: u64) {
    // SAFETY: checked supervisor slots, with the only vCPU in ring 0.
    unsafe { (p as *mut u64).write_volatile(v) }
}

fn header() -> &'static [u64; WORDS] {
    // SAFETY: initialized and made read-only before entry, never remapped.
    unsafe { &*(BOOT as *const [u64; WORDS]) }
}

fn sites() -> &'static [[u64; SITE]] {
    // SAFETY: valid(header) bounds count to 64 records within the RO boot page.
    unsafe {
        core::slice::from_raw_parts(
            (BOOT + WORDS * 8) as *const [u64; SITE],
            header()[13] as usize,
        )
    }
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
extern "C" fn boot(x1: u64) {
    let h = header();
    if !valid(h)
        || h[12] != x1
        || read(IMAGE + 16) != h[3]
        || read(IMAGE) != MAGIC
        || read(IMAGE + 8) != VERSION
        || !valid_sites(h, sites())
        || read(STATUS) != 0
    {
        fail();
    }
    put(STATUS, READY);
}

fn translate(va: u64, access: Access) -> Result<Mapping, Fault> {
    let h = header();
    let regime = Regime {
        root: h[10],
        bits: h[11] as u32,
        size: h[5] as usize,
        mair: 0xff,
        el: 0,
        pan: false,
        uao: false,
        wxn: false,
    };
    let map = regime.walk(va, access, false, |addr| {
        table_word(addr).then(|| read(addr))
    })?;
    let base = map.pa & !(h[5] - 1);
    if base < 0x100000 || base > h[2] - h[5] {
        return Err(Fault::OutsideRam);
    }
    Ok(map)
}

fn update(va: usize, frame: Option<u64>) {
    let size = header()[5] as usize;
    let start = va & !(size - 1);
    if !(WINDOW..WINDOW * 2).contains(&start) {
        fail();
    }
    for offset in (0..size).step_by(4096) {
        put(
            SHADOW + (start - WINDOW + offset) / 512,
            frame.map_or(0, |p| p + offset as u64),
        );
        // SAFETY: invalidate only a checked shadow aperture subpage.
        unsafe { asm!("invlpg [{}]", in(reg) start+offset, options(nostack)) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn remap(ip: u64) {
    let h = header();
    if ip != h[9] || read(RESULT + 8) != 0 {
        fail();
    }
    let map = translate(h[12], Access::Read).unwrap_or_else(|_| fail());
    if map.level != 3 || map.pa & !(h[5] - 1) != h[6] {
        fail();
    }
    let attrs = read(map.slot) & !((0xffff_ffff_ffff & !(h[5] - 1)) | 0x80);
    put(map.slot, h[7] | attrs | (h[8] << 7));
    update(h[12] as usize, None);
    put(RESULT + 8, 1);
}

#[unsafe(no_mangle)]
extern "C" fn slow() -> ! {
    put(SLOW, read(SLOW) + 1);
    fail()
}

// Zero retries the original RIP. For a terminal fault return the exact
// generated spill stub. No instruction after the fault may retire.
#[unsafe(no_mangle)]
extern "C" fn fault(error: u64, ip: u64, cs: u64) -> u64 {
    let va: u64;
    // SAFETY: the exception gate entered ring 0 with interrupts masked.
    unsafe { asm!("mov {}, cr2", out(reg) va, options(nostack, nomem)) }
    let [_, pc, write, abort] = lookup(sites(), ip).unwrap_or_else(|| fail());
    if cs & 0xffff != 0x23
        || error & !1 != 4 | (write << 1)
        || !(WINDOW as u64..(WINDOW * 2) as u64).contains(&va)
        || va & 7 != 0
    {
        fail();
    }
    put(RESULT, read(RESULT) + 1);
    put(RESULT + 16, pc);
    put(RESULT + 32, va);
    let access = if write != 0 {
        Access::Write
    } else {
        Access::Read
    };
    match translate(va, access) {
        Ok(m) if error & 1 == 0 => {
            let base = m.pa & !(header()[5] - 1);
            update(
                va as usize,
                Some(base | (1 << 63) | if m.writable { 7 } else { 5 }),
            );
            0
        }
        Err(Fault::Abort(fsc)) => {
            put(RESULT + 24, 1);
            put(
                RESULT + 40,
                (0x24 << 26) | (1 << 25) | (write << 6) | u64::from(fsc),
            );
            USER as u64 + abort
        }
        Err(Fault::Device | Fault::OutsideRam) => slow(),
        _ => fail(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn finish() {
    if read(STATUS) != READY {
        fail();
    }
    put(STATUS, COMPLETE);
}
