// LowLab vendor patch: suppress rustc 1.95+ lint on transitive libc
// declarations (memcpy/memmove/memset/memcmp/strlen/bcmp) emitted by bindgen.
#![allow(
    unknown_lints,
    suspicious_runtime_symbol_definitions,
    non_camel_case_types,
    non_upper_case_globals,
    clippy::approx_constant,
    clippy::redundant_static_lifetimes,
    non_snake_case
)]
#![no_std]

mod c_api {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

pub use c_api::*;
