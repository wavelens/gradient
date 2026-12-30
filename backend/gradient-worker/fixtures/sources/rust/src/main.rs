#![no_std]
#![no_main]

use core::arch::asm;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut digits = itoa::Buffer::new();
    let text = digits.format(42u32);
    unsafe {
        asm!("syscall", inlateout("rax") 1usize => _, in("rdi") 1, in("rsi") text.as_ptr(), in("rdx") text.len(), out("rcx") _, out("r11") _);
        asm!("syscall", in("rax") 60, in("rdi") 0, options(noreturn));
    }
}
