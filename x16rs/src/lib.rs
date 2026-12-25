pub const H32S: usize = 32;

#[cfg(all(
    feature = "cx16rs",
    not(all(target_endian = "little", target_pointer_width = "64"))
))]
compile_error!("cx16rs requires a little-endian 64-bit target");

#[cfg(all(
    feature = "cx16rs",
    target_endian = "little",
    target_pointer_width = "64"
))]
pub use x16rs_sys::x16rs_hash;

#[cfg(not(all(
    feature = "cx16rs",
    target_endian = "little",
    target_pointer_width = "64"
)))]
pub use hacash_x16rs::x16rs_hash;
