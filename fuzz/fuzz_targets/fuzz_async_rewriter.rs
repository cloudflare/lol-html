#![no_main]
#[macro_use]
extern crate libfuzzer_sys;
extern crate test_case;

use test_case::run_async_rewriter;

fuzz_target!(|data: &[u8]| {
    run_async_rewriter(data);
});
