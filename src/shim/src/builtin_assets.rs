//! Boot assets embedded into the `boxlite-shim` binary at build time.
//!
//! `build.rs` emits `BUILTIN_KERNEL` and `BUILTIN_INITRAMFS` as `pub static`
//! items (not `const`) so each `include_bytes!` payload exists once in
//! `.rodata` and the native VMM drops the exact virtual address range loaded
//! into guest RAM.

include!(concat!(env!("OUT_DIR"), "/builtin_boot_assets.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    fn kernel_bytes_ptr_a() -> Option<*const u8> {
        BUILTIN_KERNEL.map(<[u8]>::as_ptr)
    }

    #[inline(never)]
    fn kernel_bytes_ptr_b() -> Option<*const u8> {
        BUILTIN_KERNEL.map(<[u8]>::as_ptr)
    }

    #[inline(never)]
    fn initramfs_bytes_ptr_a() -> Option<*const u8> {
        BUILTIN_INITRAMFS.map(<[u8]>::as_ptr)
    }

    #[inline(never)]
    fn initramfs_bytes_ptr_b() -> Option<*const u8> {
        BUILTIN_INITRAMFS.map(<[u8]>::as_ptr)
    }

    #[test]
    fn builtin_assets_share_single_static_storage() {
        let kernel_ref: &'static Option<&'static [u8]> = &BUILTIN_KERNEL;
        let initramfs_ref: &'static Option<&'static [u8]> = &BUILTIN_INITRAMFS;
        assert_eq!(kernel_ref as *const _, std::ptr::addr_of!(BUILTIN_KERNEL));
        assert_eq!(
            initramfs_ref as *const _,
            std::ptr::addr_of!(BUILTIN_INITRAMFS)
        );
        assert_eq!(kernel_bytes_ptr_a(), kernel_bytes_ptr_b());
        assert_eq!(initramfs_bytes_ptr_a(), initramfs_bytes_ptr_b());
    }
}
