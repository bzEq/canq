use core::panic::PanicInfo;

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::cpu::disable_irqs();
    crate::console::_panic_print(format_args!("\nPANIC: {}\n", info));
    crate::exit_qemu(1)
}
