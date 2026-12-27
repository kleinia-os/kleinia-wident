// SPDX-License-Identifier: Apache-2.0
//! A helper of the integration tests: skipping with a reason.
//!
//! A live test that has nothing to do on this machine ends instead of
//! verifying nothing quietly. Every skip is said in the one spelling
//! `just test-live` collects: `SKIP: <reason>` on the error stream.

/// Ends the test with a skip when `condition` holds, saying `reason`.
macro_rules! skip_if {
    ($condition:expr, $reason:expr $(,)?) => {
        if $condition {
            eprintln!("SKIP: {}", $reason);
            return;
        }
    };
}
pub(crate) use skip_if;
