#![cfg(feature = "temporal")]

mod ffi;
mod runtime;

pub use runtime::init;

unsafe extern "C" {
    pub fn rapira_temporal_register_classes();
}
