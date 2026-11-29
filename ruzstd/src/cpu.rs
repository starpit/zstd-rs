// Parts of this file follow libzstd's DYNAMIC_BMI2 (lib/common/portability_macros.h).
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

//! Code compiled for BMI2 where the CPU has it, like libzstd's `DYNAMIC_BMI2`.
//!
//! The bit readers shift by variable amounts all the time. Without BMI2, x86-64 does that with
//! shifts by `cl`, which take more micro-ops and tie up `rcx`; BMI2's `shlx` and `shrx` don't.
//! The hot decoding loops are compiled a second time for BMI2 (in functions with
//! `#[target_feature(enable = "bmi1,bmi2,lzcnt")]`) and chosen with [`has_bmi2`]. Only x86-64
//! builds with std that don't enable BMI2 already choose at run time, under
//! `cfg(all(feature = "std", target_arch = "x86_64", not(target_feature = "bmi2")))`.

/// Whether the CPU has BMI1, BMI2 and LZCNT (std caches the answer)
#[cfg(all(feature = "std", target_arch = "x86_64", not(target_feature = "bmi2")))]
#[inline(always)]
pub(crate) fn has_bmi2() -> bool {
    std::is_x86_feature_detected!("bmi2")
        && std::is_x86_feature_detected!("bmi1")
        && std::is_x86_feature_detected!("lzcnt")
}
